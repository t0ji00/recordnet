import base64
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import subprocess
import sys
import time
from urllib import request
import threading
import unittest
from unittest.mock import patch
import connection_vault as vault
import test_local as fixtures

class VaultTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        self.root=Path(self.tmp.name)
        for name,path in [('KEY_PATH',self.root/'keys'/'master.key'),('RECORD_PATH',self.root/'data'/'router.enc')]:
            p=patch.object(vault,name,path);p.start();self.addCleanup(p.stop)
        p=patch.dict(os.environ,{},clear=False);p.start();self.addCleanup(p.stop)
        os.environ.pop('RECORDNET_MASTER_KEY_FILE',None)
        self.config={'host':'router.example','port':443,'auth':base64.b64encode(b'recordnet-api:FixtureSecret:with-colon').decode(),'write_enabled':True,'ca':'PUBLIC_CA'}
    def test_encrypted_roundtrip_and_private_files(self):
        vault.save(self.config)
        self.assertNotIn(b'FixtureSecret',vault.RECORD_PATH.read_bytes())
        self.assertNotIn(self.config['auth'].encode(),vault.RECORD_PATH.read_bytes())
        self.assertEqual(vault.load()['password'],'FixtureSecret:with-colon')
        self.assertTrue(vault.load()['write_enabled']);self.assertEqual(vault.load()['ca'],'PUBLIC_CA')
        for file in (vault.KEY_PATH,vault.RECORD_PATH):self.assertEqual(file.stat().st_mode&0o777,0o600)
    def test_corrupt_record_and_wrong_key_fail_closed(self):
        vault.save(self.config);token=vault.RECORD_PATH.read_bytes()
        vault.RECORD_PATH.write_bytes(token[:-2]+b'xx')
        with self.assertRaises(vault.VaultError):vault.load()
        vault.RECORD_PATH.write_bytes(token);vault.KEY_PATH.write_bytes(vault.Fernet.generate_key())
        with self.assertRaises(vault.VaultError):vault.load()
    def test_missing_key_never_replaces_existing_key_or_record(self):
        vault.save(self.config);token=vault.RECORD_PATH.read_bytes();vault.KEY_PATH.unlink()
        with self.assertRaises(vault.VaultError):vault.save(self.config)
        self.assertEqual(vault.RECORD_PATH.read_bytes(),token);self.assertFalse(vault.KEY_PATH.exists())
    def test_forget_and_insecure_permissions(self):
        vault.save(self.config);vault.KEY_PATH.chmod(0o644)
        with self.assertRaises(vault.VaultError):vault.load()
        vault.forget();self.assertFalse(vault.exists());self.assertIsNone(vault.load())
    def test_fresh_server_restores_without_browser_and_failure_keeps_record(self):
        vault.save({**self.config,'ca':''})
        spec=importlib.util.spec_from_file_location('restart_fixture',Path(__file__).parents[1]/'server.py')
        fresh=importlib.util.module_from_spec(spec);spec.loader.exec_module(fresh)
        with patch.object(fresh,'snapshot',return_value={'clients':[],'host':'router.example'}) as read:
            self.assertTrue(fresh.restore_connection())
            self.assertEqual(fresh.LOCAL['router']['auth'],self.config['auth'])
            self.assertTrue(fresh.LOCAL['router']['write_enabled']);read.assert_called_once()
        fresh.LOCAL={'lock':threading.Lock()}
        with patch.object(fresh,'snapshot',side_effect=RuntimeError('FixtureSecret')):
            self.assertFalse(fresh.restore_connection())
        self.assertTrue(vault.exists());self.assertNotIn('FixtureSecret',fresh.LOCAL['last_error'])
        vault.forget()
        with patch.object(fresh,'snapshot') as read:
            self.assertFalse(fresh.restore_connection());read.assert_not_called()

    def test_actual_process_restart_recovers_saved_connection(self):
        code="""
import sys
from pathlib import Path
from http.server import ThreadingHTTPServer
import server, connection_vault as v
v.KEY_PATH=Path(sys.argv[1]);v.RECORD_PATH=Path(sys.argv[2])
server.snapshot=lambda config,*args: {'host':config['host'],'clients':[],'router':{'version':'fixture'},'updated_at':0}
http=ThreadingHTTPServer(('127.0.0.1',0),server.Handler)
server.ORIGIN='http://127.0.0.1:'+str(http.server_port)
server.start_reconnection()
print(server.ORIGIN,flush=True)
http.serve_forever()
"""
        def stop(process):
            if process.poll() is None:process.terminate()
            process.wait(timeout=5)
            if not process.stdout.closed:process.stdout.close()
            if not process.stderr.closed:process.stderr.close()
        def start():
            process=subprocess.Popen([sys.executable,'-u','-c',code,str(vault.KEY_PATH),str(vault.RECORD_PATH)],cwd=Path(__file__).parents[1],stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
            self.addCleanup(stop,process)
            return process,process.stdout.readline().strip()
        def call(origin,path,body=None):
            req=request.Request(origin+'/api/'+path,data=json.dumps(body).encode() if body is not None else None,headers={'Origin':origin,'X-Nexo-Request':'1','Content-Type':'application/json'})
            with request.build_opener(request.ProxyHandler({})).open(req,timeout=5) as result:return json.load(result)
        first,origin=start()
        call(origin,'router/connect',{'host':'router.example','username':'recordnet-api','password':'ProcessFixtureSecret','remember_connection':True,'write_enabled':True})
        stop(first)
        second,origin=start()
        for _ in range(50):
            state=call(origin,'status')
            if state['connected']:break
            time.sleep(.02)
        self.assertTrue(state['connected']);self.assertTrue(state['connection_saved'])
        self.assertEqual(call(origin,'snapshot')['snapshot']['router']['version'],'fixture')
        self.assertNotIn('ProcessFixtureSecret',json.dumps(state))
        call(origin,'router/disconnect',{})
        self.assertFalse(vault.exists());stop(second)

class VaultHTTPTests(fixtures.LocalAccessTests):
    def test_connect_save_only_after_validation_and_forget(self):
        sample={'clients':[],'profiles':[],'router':{},'host':'router.example','updated_at':0}
        body={'host':'router.example','username':'recordnet-api','password':'PrivateFixturePassword','remember_connection':True,'write_enabled':True}
        with patch.object(fixtures.nexo,'snapshot',return_value=sample):
            code,result,_=self.call('router/connect',body)
        self.assertEqual(code,200);self.assertTrue(vault.exists())
        self.assertNotIn('PrivateFixturePassword',json.dumps(result));self.assertTrue(self.call('status')[1]['connection_saved'])
        before=vault.RECORD_PATH.read_bytes()
        with patch.object(fixtures.nexo,'snapshot',side_effect=fixtures.nexo.AppError('No se pudo autenticar',502)):
            self.assertEqual(self.call('router/connect',{**body,'password':'wrong'})[0],502)
        self.assertEqual(vault.RECORD_PATH.read_bytes(),before)
        self.assertEqual(self.call('router/disconnect',{})[0],200);self.assertFalse(vault.exists())
        self.assertFalse(self.call('status')[1]['connection_saved'])
