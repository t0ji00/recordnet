import json
import unittest
from unittest.mock import patch
from client_management import ClientError, perform, validate_fields, version
import test_local as fixtures
nexo=fixtures.nexo

class ManagementValidationTests(unittest.TestCase):
    def setUp(self):
        self.account={'.id':'*1','name':'ana','profile':'25M','service':'pppoe','disabled':'false'}
        self.calls=[]
        self.config={'write_enabled':True}
    def read(self, config, path, fields):
        if path=='ppp/secret':return [self.account]
        if path=='ppp/profile':return [{'name':'25M'},{'name':'50M'}]
        if path=='ppp/active':return [{'.id':'*A','name':'ana','service':'pppoe'},{'.id':'*B','name':'otro','service':'pppoe'}]
    def mutate(self,*args):self.calls.append(args[1:])
    def body(self,**extra):return {'id':'*1','version':version(self.account),**extra}
    def test_write_gate_and_external_ids(self):
        with self.assertRaises(ClientError):perform({},'update',self.body(fields={'profile':'50M'}),self.read,self.mutate)
        with self.assertRaises(ClientError):perform(self.config,'delete',{'id':'active:ana'},self.read,self.mutate)
        self.assertEqual(self.calls,[])
    def test_stale_change_and_profile_rejected_before_write(self):
        for body in (self.body(version='stale',fields={'profile':'50M'}),self.body(fields={'profile':'missing'})):
            with self.assertRaises(ClientError):perform(self.config,'update',body,self.read,self.mutate)
        self.assertEqual(self.calls,[])
    def test_update_and_create_allowlist(self):
        perform(self.config,'update',self.body(fields={'profile':'50M'}),self.read,self.mutate)
        self.assertEqual(self.calls,[('PATCH','ppp/secret/*1',{'profile':'50M'})])
        for fields in ({'policy':'write'},{'remote-address':'not-ip'},{'service':'l2tp'},{'disabled':'yes'},{'limit-bytes-in':'-1'},{'routes':'garbage'}):
            with self.assertRaises(ClientError):validate_fields(fields)
        with self.assertRaises(ClientError):perform(self.config,'create',{'fields':{'name':'ana','profile':'25M','service':'pppoe','password':'test'}},self.read,self.mutate)
        perform(self.config,'create',{'fields':{'name':'nueva','profile':'25M','service':'pppoe','password':'fixture'}},self.read,self.mutate)
        self.assertEqual(self.calls[-1][0:2],('PUT','ppp/secret'))
    def test_confirmation_and_session_scope(self):
        with self.assertRaises(ClientError):perform(self.config,'delete',self.body(confirm='otra'),self.read,self.mutate)
        perform(self.config,'disconnect',self.body(confirm='ana'),self.read,self.mutate)
        self.assertEqual(self.calls,[('DELETE','ppp/active/*A')])
        perform(self.config,'delete',self.body(confirm='ana'),self.read,self.mutate)
        self.assertEqual(self.calls[-1],('DELETE','ppp/secret/*1'))
    def test_snapshot_never_includes_password(self):
        rows=nexo.build_clients([{**self.account,'password':'NEVER_RETURN'}],[],[] ,[])
        self.assertNotIn('NEVER_RETURN',json.dumps(rows))
        self.assertEqual(rows[0]['edit_version'],version(self.account))

class ManagementHTTPTests(fixtures.LocalAccessTests):
    def test_management_route_origin_and_access(self):
        nexo.LOCAL['router']={'write_enabled':False}
        self.assertEqual(self.call('clients/update',{}, {'Origin':'https://bad.invalid'})[0],403)
        self.assertEqual(self.call('clients/update',{})[0],403)
        self.assertEqual(self.call('clients/run-arbitrary-command',{})[0],404)
    def test_applied_but_refresh_failed_not_reported_as_write_failure(self):
        nexo.LOCAL['router']={'write_enabled':True}
        with patch.object(nexo,'perform',return_value='Guardado.'),patch.object(nexo,'snapshot',side_effect=nexo.AppError('offline',502)):
            code,result,_=self.call('clients/update',{})
        self.assertEqual(code,200)
        self.assertTrue(result['ok'])
        self.assertIsNone(result['snapshot'])
        self.assertIn('refresh_error',result)
