import tempfile
from pathlib import Path
import unittest
from unittest.mock import patch
import plan_catalog as plans

class PlanCatalogTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        self.override=patch.object(plans,'DB_PATH',Path(self.tmp.name)/'catalog.sqlite3');self.override.start();self.addCleanup(self.override.stop)
        self.values={'name':'Hogar 25','profile':'25 MEGAS','price_cents':100000,'currency':'DOP','active':True}
    def create(self,**changes):
        return plans.save({'plan':{**self.values,**changes}},'router.example',['25 MEGAS','18 MEGAS'])['plans'][-1]
    def test_price_validation_and_persistence(self):
        for price in (-1,1.2,True,'100',100000001):
            with self.assertRaises(plans.PlanError):self.create(price_cents=price)
        row=self.create(price_cents=0)
        self.assertEqual(plans.catalog()['plans'][0]['price_cents'],0)
        self.assertEqual(plans.selected_plan(row['id'],row['revision'],'router.example')['profile'],'25 MEGAS')
        with self.assertRaises(plans.PlanError):plans.selected_plan(row['id'],row['revision'],'another.example')
    def test_existing_profile_and_duplicate_names(self):
        with self.assertRaises(plans.PlanError):self.create(profile='150 MEGAS')
        self.create()
        with self.assertRaises(plans.PlanError):self.create()
    def test_contract_price_preserved_and_link_immutable(self):
        row=self.create();plans.assign('router.example','*1','ana',row)
        updated=plans.save({'plan':{**row,'active':True,'price_cents':120000}},'router.example',['25 MEGAS'])['plans'][0]
        self.assertEqual(updated['price_cents'],120000)
        self.assertEqual(plans.catalog()['subscriptions'][0]['price_cents'],100000)
        with self.assertRaises(plans.PlanError):plans.save({'plan':{**updated,'active':True,'profile':'18 MEGAS'}},'router.example',['25 MEGAS','18 MEGAS'])
        with self.assertRaises(plans.PlanError):plans.selected_plan(row['id'],row['revision'],'router.example')
    def test_reconcile_rename_profile_change_and_host(self):
        row=self.create();plans.assign('router.example','*1','ana',row)
        snap={'host':'router.example','clients':[{'id':'*1','username':'ana-nueva','profile':'25 MEGAS'}]}
        self.assertEqual(plans.enrich(snap)['clients'][0]['commercial_plan']['name'],'Hogar 25')
        self.assertEqual(plans.catalog()['subscriptions'][0]['username'],'ana-nueva')
        plans.reconcile('another.example',[])
        self.assertEqual(len(plans.catalog()['subscriptions']),1)
        snap['clients'][0]['profile']='18 MEGAS';plans.enrich(snap)
        self.assertIsNone(snap['clients'][0]['commercial_plan'])
        self.assertEqual(len(plans.catalog()['subscriptions']),0)
    def test_inactive_plan_unavailable_and_history_retained(self):
        row=self.create();plans.assign('router.example','*1','ana',row)
        plans.save({'plan':{**row,'active':False}},'router.example',['25 MEGAS'])
        with self.assertRaises(plans.PlanError):plans.selected_plan(row['id'],2,'router.example')
        self.assertEqual(len(plans.catalog()['subscriptions']),1)
        plans.unassign('router.example','*1')
        with plans.db() as con:self.assertEqual(con.execute('SELECT COUNT(*) FROM subscription_events').fetchone()[0],2)
