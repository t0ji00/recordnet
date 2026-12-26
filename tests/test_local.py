import base64
from contextlib import contextmanager
import importlib.util
import json
import os
from pathlib import Path
import ssl
import subprocess
import tempfile
import threading
import time
import unittest
from unittest.mock import patch
from http.cookiejar import CookieJar
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib import error, request

SPEC = importlib.util.spec_from_file_location('nexo_server', Path(__file__).parents[1]/'server.py')
nexo = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(nexo)

@contextmanager
def serving(handler):
    server = ThreadingHTTPServer(('127.0.0.1', 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()
        thread.join()

class LocalAccessTests(unittest.TestCase):
    def setUp(self):
        # HTTP tests must never touch the real saved router credentials.
        import connection_vault
        self.vault_tmp=tempfile.TemporaryDirectory();self.addCleanup(self.vault_tmp.cleanup)
        for name,path in [('KEY_PATH',Path(self.vault_tmp.name)/'key'),('RECORD_PATH',Path(self.vault_tmp.name)/'router.enc')]:
            patcher=patch.object(connection_vault,name,path);patcher.start();self.addCleanup(patcher.stop)
        nexo.LOCAL.clear()
        nexo.LOCAL['lock']=threading.Lock()
        self.server=ThreadingHTTPServer(('127.0.0.1',0),nexo.Handler)
        self.thread=threading.Thread(target=self.server.serve_forever,daemon=True)
        self.thread.start()
        self.origin=f'http://127.0.0.1:{self.server.server_port}'
        nexo.ORIGIN=self.origin
        self.client=request.build_opener(request.ProxyHandler({}))

    def tearDown(self):
        self.server.shutdown();self.server.server_close();self.thread.join()

    def call(self,path,body=None,headers=None):
        h={'Content-Type':'application/json','Origin':self.origin,'X-Nexo-Request':'1'}
        h.update(headers or {})
        req=request.Request(self.origin+'/api/'+path,data=None if body is None else json.dumps(body).encode(),headers=h)
        try:
            with self.client.open(req) as res:return res.status,json.load(res),res.headers
        except error.HTTPError as res:
            with res:return res.code,json.load(res),res.headers

    def test_direct_access_without_login_cookie_or_mfa(self):
        status,result,headers=self.call('status')
        self.assertEqual(status,200)
        self.assertEqual(result['connected'],False)
        self.assertEqual(result['access'],'local-only')
        self.assertIn('router_ca_ready',result)
        self.assertNotIn('Set-Cookie',headers)
        self.assertEqual(self.call('snapshot')[0],200)
        for path in ('login','logout','mfa','enroll/start','enroll/complete'):
            self.assertEqual(self.call(path,{})[0],404)

    def test_connection_and_disconnect_without_account(self):
        sample={'clients':[],'profiles':[],'router':{'version':'7.16'},'updated_at':time.time(),'warnings':[],'host':'10.10.10.1','port':443}
        with patch.object(nexo,'snapshot',return_value=sample):
            status,result,_=self.call('router/connect',{'host':'10.10.10.1','username':'nexo-read','password':'RouterFixturePassword'})
        self.assertEqual(status,200)
        self.assertNotIn('RouterFixturePassword',json.dumps(result))
        self.assertTrue(self.call('status')[1]['connected'])
        self.assertEqual(self.call('snapshot')[1]['snapshot']['router']['version'],'7.16')
        self.assertEqual(self.call('router/disconnect',{})[0],200)
        self.assertFalse(self.call('status')[1]['connected'])
        self.assertIsNone(self.call('snapshot')[1]['snapshot'])

    def test_origin_host_and_cross_site_restrictions_remain(self):
        self.assertEqual(self.call('router/connect',{}, {'Origin':'https://other.invalid'})[0],403)
        self.assertEqual(self.call('router/connect',{}, {'X-Nexo-Request':''})[0],403)
        self.assertEqual(self.call('status',headers={'Host':'attacker.invalid'})[0],403)
        self.assertEqual(self.call('../server.py')[0],404)

    def test_invalid_router_config_and_no_write_proxy(self):
        for host in ('127.0.0.1','169.254.169.254','https://203.0.113.10','localhost','224.0.0.1'):
            self.assertEqual(self.call('router/connect',{'host':host,'username':'test','password':'test'})[0],400)
        self.assertEqual(self.call('router/write',{})[0],404)
        self.assertEqual(self.call('router/refresh',{})[0],409)

class DataTests(unittest.TestCase):
    def test_routeros_utf8_bom_and_legacy_windows_text(self):
        records=[{'name':'José', 'comment':'Peña – conexión'}]
        text=json.dumps(records,ensure_ascii=False)
        self.assertEqual(nexo.decode_router_json(text.encode('utf-8')),(records,False))
        self.assertEqual(nexo.decode_router_json(text.encode('utf-8-sig')),(records,False))
        self.assertEqual(nexo.decode_router_json(text.encode('cp1252')),(records,True))
        with self.assertRaises(json.JSONDecodeError):nexo.decode_router_json(b'<html>not json</html>')

    def test_map_offline_disabled_radius_and_speeds(self):
        accounts=[{'.id':'*1','name':'ana','service':'pppoe','profile':'100M','comment':'Ana','disabled':'false'},{'name':'offline','service':'any','disabled':'false'},{'name':'disabled','service':'pppoe','disabled':'true'},{'name':'vpn','service':'l2tp'}]
        active=[{'.id':'*a','name':'ana','service':'pppoe','address':'10.0.0.2','uptime':'1h'},{'.id':'*b','name':'radius','service':'pppoe','address':'10.0.0.3'},{'name':'vpn','service':'l2tp'}]
        profiles=[{'name':'100M','rate-limit':'20M/100M'}]
        interface=[{'.id':'*z','name':'<pppoe-ana>','type':'pppoe-in','rx-byte':'1000','tx-byte':'2000'}]
        first=nexo.build_clients(accounts,active,profiles,interface,now=100)
        byname={c['username']:c for c in first}
        self.assertEqual(len(first),4)
        self.assertTrue(byname['offline']['enabled'])
        self.assertFalse(byname['offline']['online'])
        self.assertFalse(byname['disabled']['enabled'])
        self.assertIsNone(byname['radius']['enabled'])
        self.assertEqual(byname['ana']['rate_limit'],'20M/100M')
        self.assertIsNone(byname['ana']['download_bps'])
        interface[0]['rx-byte']='2000';interface[0]['tx-byte']='5000'
        second=nexo.build_clients(accounts,active,profiles,interface,byname,now=110)
        ana=next(c for c in second if c['username']=='ana')
        self.assertEqual(ana['upload_bps'],800)
        self.assertEqual(ana['download_bps'],2400)
        active[0]['.id']='*new-session'
        after=nexo.build_clients(accounts,active,profiles,interface,byname,now=120)
        self.assertIsNone(next(c for c in after if c['username']=='ana')['download_bps'])

class EndpointTests(unittest.TestCase):
    def test_domain_normalization_and_invalid_urls(self):
        self.assertEqual(nexo.normalize_router_host('TU-ROUTER.SN.MYNETNAME.NET.'),'tu-router.sn.mynetname.net')
        for host in ('https://router.example','router.example:443','user@router.example','router.example/path','999.999.999.999','localhost'):
            with self.assertRaises(nexo.AppError):nexo.normalize_router_host(host)

    def test_dns_resolution_and_rebinding_targets(self):
        with patch.object(nexo.socket,'getaddrinfo',return_value=[(2,1,6,'',('203.0.113.10',0))]):
            self.assertEqual(nexo.resolve_router_host('router.example'),'203.0.113.10')
        for address in ('127.0.0.1','169.254.169.254','224.0.0.1','0.0.0.0'):
            with patch.object(nexo.socket,'getaddrinfo',return_value=[(2,1,6,'',(address,0))]):
                with self.assertRaises(nexo.AppError):nexo.resolve_router_host('router.example')

class TLSTests(unittest.TestCase):
    @patch.object(nexo, 'resolve_router_host', return_value='127.0.0.1')
    def test_certificate_verification_allowlist_and_read_only(self, _resolve):
        seen=[]
        class FakeRouter(BaseHTTPRequestHandler):
            def log_message(self,*args): pass
            def do_GET(self):
                seen.append((self.command,self.path,self.headers.get('Authorization')))
                if '/redirect?' in self.path:
                    self.send_response(302);self.send_header('Location','https://example.invalid/');self.end_headers();return
                data=[{'name':'ana','password':'MUST_NOT_LEAVE_BACKEND','unexpected':'omit'}]
                self.send_response(200);self.send_header('Content-Type','application/json');self.end_headers();self.wfile.write(json.dumps(data).encode())
        with tempfile.TemporaryDirectory() as tmp:
            crt,key=Path(tmp)/'test.crt',Path(tmp)/'test.key'
            subprocess.run(['openssl','req','-x509','-newkey','rsa:2048','-nodes','-days','1','-keyout',str(key),'-out',str(crt),'-subj','/CN=router.test','-addext','subjectAltName=DNS:router.test'],check=True,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            server=ThreadingHTTPServer(('127.0.0.1',0),FakeRouter)
            ctx=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER);ctx.load_cert_chain(crt,key)
            server.socket=ctx.wrap_socket(server.socket,server_side=True)
            th=threading.Thread(target=server.serve_forever,daemon=True);th.start()
            config={'host':'router.test','port':server.server_port,'auth':'test-token','context':ssl.create_default_context(cafile=str(crt))}
            try:
                rows=nexo.router_get(config,'ppp/secret',['name'])
                self.assertEqual(rows,[{'name':'ana'}])
                self.assertTrue(all(method=='GET' for method,_,_ in seen))
                self.assertIn('.proplist=name',seen[0][1])
                self.assertEqual(seen[0][2],'Basic test-token')
                config['context']=ssl.create_default_context()
                with self.assertRaisesRegex(nexo.AppError,'certificado'):
                    nexo.router_get(config,'ppp/secret',['name'])
                config['context']=ssl.create_default_context(cafile=str(crt))
                config['host']='wrong.test'
                with self.assertRaisesRegex(nexo.AppError,'certificado'):
                    nexo.router_get(config,'ppp/secret',['name'])
                config['host']='router.test'
                with self.assertRaises(nexo.AppError):
                    nexo.router_get(config,'redirect',['name'])
                self.assertEqual(len(seen),2, 'Redirect must never be followed')
            finally:
                server.shutdown();server.server_close();th.join()

if __name__=='__main__': unittest.main(verbosity=2)
