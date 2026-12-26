import tempfile
from pathlib import Path
import unittest
from unittest.mock import patch
import plan_catalog as store
import queue_plans as qp

class QueuePlanTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        self.patch=patch.object(store,'DB_PATH',Path(self.tmp.name)/'plans.db');self.patch.start();self.addCleanup(self.patch.stop)
        self.clients=[{'id':'*1','username':'ana','source':'PPP Secrets','profile':'default','address':'192.168.50.2','account':{'remote-address':'192.168.50.2'}},{'id':'*2','username':'bea','source':'PPP Secrets','profile':'default','address':'','account':{'remote-address':'192.168.50.3'}}]
        self.queues=[{'.id':'*A','name':'ana','target':'192.168.50.2/32','max-limit':'30M/30M','dynamic':'false'},{'.id':'*B','name':'bea','target':'192.168.50.3/32','max-limit':'30000000/30000000','dynamic':'false'}]
        self.config={'host':'router.example','write_enabled':True};self.writes=[]
    def read(self,*args):return [dict(q) for q in self.queues]
    def mutate(self,config,method,path,body):
        self.writes.append((method,path,body))
        next(q for q in self.queues if q['.id']==path.split('/')[-1]).update(body)
    def import_plans(self):return qp.discover('router.example',self.clients,self.queues)['plans'][0]
    def test_import_groups_equivalent_rates_and_no_writes(self):
        plan=self.import_plans()
        self.assertEqual(plan['name'],'30 Mbps');self.assertIsNone(plan['price_cents'])
        self.assertEqual(len(qp.catalog()['subscriptions']),2)
        self.assertEqual(len(qp.discover('router.example',self.clients,self.queues)['plans']),1)
        snapshot={'host':'router.example','clients':self.clients,'simple_queues':self.queues}
        qp.enrich(snapshot)
        self.assertEqual(snapshot['clients'][0]['commercial_plan']['plan_id'],plan['id'])
        self.assertEqual(self.writes,[])
    def test_ignore_shared_dynamic_and_wrong_target(self):
        self.queues[0]['dynamic']='true';self.queues[1]['target']='192.168.50.0/24'
        self.assertEqual(qp.discover('router.example',self.clients,self.queues)['plans'],[])
    def test_rate_update_requires_confirmation_and_updates_only_bound_queues(self):
        p=self.import_plans();body={**p,'price_cents':100000,'active':True,'rate_limit':'40M/40M'}
        with self.assertRaises(store.PlanError):qp.save(self.config,body,self.read,self.mutate)
        self.assertEqual(self.writes,[])
        qp.save(self.config,{**body,'confirm':p['name']},self.read,self.mutate)
        self.assertEqual(len(self.writes),2)
        self.assertTrue(all(w[0]=='PATCH' and w[2]=={'max-limit':'40000000/40000000'} for w in self.writes))
        qp.discover('router.example',self.clients,self.queues)
        self.assertEqual(qp.catalog()['plans'][0]['id'],p['id'])
    def test_external_change_blocks_bulk_write(self):
        p=self.import_plans();self.queues[1]['max-limit']='50M/50M'
        with self.assertRaises(store.PlanError):qp.save(self.config,{**p,'active':True,'confirm':p['name'],'rate_limit':'40M/40M'},self.read,self.mutate)
        self.assertEqual(self.writes,[])
    def test_price_only_does_not_mutate_router(self):
        p=self.import_plans();qp.save(self.config,{**p,'active':True,'price_cents':80000},self.read,self.mutate)
        self.assertEqual(qp.catalog()['plans'][0]['price_cents'],80000);self.assertEqual(self.writes,[])
    def test_partial_failure_is_recorded(self):
        p=self.import_plans()
        def fail(config,method,path,body):
            if self.writes:raise OSError('timeout')
            self.mutate(config,method,path,body)
        with self.assertRaisesRegex(store.PlanError,'Algunas colas'):qp.save(self.config,{**p,'active':True,'confirm':p['name'],'rate_limit':'40M/40M'},self.read,fail)
        with store.db() as con:self.assertEqual(con.execute("SELECT COUNT(*) FROM queue_plan_events WHERE event='partial_or_unknown'").fetchone()[0],1)
