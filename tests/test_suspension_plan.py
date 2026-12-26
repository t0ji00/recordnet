import tempfile
from pathlib import Path
from unittest.mock import patch
import unittest
import plan_catalog as store
import suspension_plan as sp

class SuspensionTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup);self.p=patch.object(store,'DB_PATH',Path(self.tmp.name)/'plans.db');self.p.start();self.addCleanup(self.p.stop)
        self.filters=[{'chain':'forward','action':'drop','src-address-list':sp.LIST,'comment':'RecordNet No Internet SRC'},{'chain':'forward','action':'drop','dst-address-list':sp.LIST,'comment':'RecordNet No Internet DST'}]
        self.client={'id':'*1','username':'ana','profile':'default','enabled':True,'source':'PPP Secrets'}
        self.profiles=[{'name':'default'},{'name':sp.variant_name('default'),'address-list':sp.LIST,'use-ipv6':'no'}];self.writes=[]
    def read(self,config,path,fields):
        if path=='ip/firewall/filter':return self.filters
        if path=='ppp/profile':return self.profiles
        if path=='ppp/active':return [{'.id':'*A','name':'ana','service':'pppoe','address':'192.168.50.2'},{'.id':'*B','name':'bea','service':'pppoe','address':'192.168.50.3'}]
        if path=='ip/firewall/connection':return [{'.id':'*D','src-address':'192.168.50.2:5000'},{'.id':'*E','dst-address':'192.168.50.3:5000'}]
    def mutate(self,*args):self.writes.append(args[1:])
    def test_prepared_profile_preserves_base_and_requires_real_firewall(self):
        base,name=sp.prepare({'host':'rb'},self.client,self.read,self.mutate)
        self.assertEqual(base,'default');self.assertEqual(name,sp.variant_name('default'));self.assertEqual(self.writes,[])
        self.filters.insert(0,{'chain':'forward','action':'accept'})
        with self.assertRaises(store.PlanError):sp.prepare({'host':'rb'},self.client,self.read,self.mutate)
    def test_fasttrack_and_ipv6_misconfiguration_rejected(self):
        self.filters.append({'chain':'forward','action':'fasttrack-connection'})
        with self.assertRaises(store.PlanError):sp.prepare({'host':'rb'},self.client,self.read,self.mutate)
        self.filters.pop();self.profiles[1]['use-ipv6']='yes'
        with self.assertRaises(store.PlanError):sp.prepare({'host':'rb'},self.client,self.read,self.mutate)
    def test_disconnect_and_connection_cleanup_only_selected_customer(self):
        sp.reconnect({},'ana',self.read,self.mutate,purge=True)
        self.assertEqual(self.writes,[('DELETE','ppp/active/*A'),('DELETE','ip/firewall/connection/*D')])
        self.assertFalse(any('disabled' in str(w) or '0/0' in str(w) for w in self.writes))
    def test_assignment_retains_original_and_overrides_queue_display(self):
        snap={'host':'rb','clients':[self.client]};sp.enrich(snap)
        sp.mark('rb',self.client,'default',sp.variant_name('default'))
        self.client['profile']=sp.variant_name('default');sp.enrich(snap)
        self.assertTrue(self.client['suspended']);self.assertEqual(self.client['commercial_plan']['name'],'No Internet')
        self.assertEqual(sp.original('rb',self.client),'default')
        self.assertTrue(self.client['enabled'])
        sp.clear('rb','*1');self.assertEqual(sp.catalog()['subscriptions'],[])
