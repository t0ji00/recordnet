import tempfile
from pathlib import Path
from datetime import date,datetime
import threading
from unittest.mock import patch,Mock
import unittest
import billing as b
import billing_worker as worker
import plan_catalog as store
import whatsapp_sender as wa

class BillingTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        self.p=patch.object(store,'DB_PATH',Path(self.tmp.name)/'billing.db');self.p.start();self.addCleanup(self.p.stop)
        self.day=patch.object(b,'today',return_value=date(2026,11,15));self.day.start();self.addCleanup(self.day.stop)
        self.client={'id':'*1','username':'ana','comment':'Ana','source':'PPP Secrets','contact':{'phone':'+1 809 555 0123'},'commercial_plan':{'plan_id':'queue-1','name':'30 Mbps','price_cents':100000,'currency':'DOP','binding_kind':'queue','price_pending':False}}
        self.snap={'host':'router.example','clients':[self.client]}
        b.enroll({'due_day':15,'enabled':True,'zone':'PAGO DIA 15'},self.client,'router.example')
    def invoice(self):
        b.generate(self.snap,at=date(2026,11,13));return b.view()['invoices'][0]
    def test_monthly_invoice_and_notice_are_not_duplicated(self):
        inv=self.invoice();b.generate(self.snap,at=date(2026,11,13));b.plan_notifications(date(2026,11,13));b.plan_notifications(date(2026,11,13))
        v=b.view();self.assertEqual(len(v['invoices']),1);self.assertEqual(len(v['messages']),1)
        self.assertEqual(v['messages'][0]['kind'],'upcoming');self.assertEqual(inv['cut_date'],'2026-11-21');self.assertEqual(inv['notice_date'],'2026-11-13')
        self.client['commercial_plan']['price_cents']=120000;b.generate(self.snap,at=date(2026,11,14))
        self.assertEqual(b.view()['invoices'][0]['amount_cents'],100000)
    def test_payment_cancels_reminders_and_receipt_is_unique(self):
        inv=self.invoice();b.plan_notifications(date(2026,11,15))
        args={'invoice_id':inv['id'],'method':'cash','reference':'Caja','paid_date':'2026-11-15'}
        self.assertTrue(b.record_payment(args));self.assertFalse(b.record_payment(args))
        v=b.view();self.assertEqual(v['invoices'][0]['status'],'paid');self.assertEqual(sum(m['kind']=='receipt' for m in v['messages']),1)
        self.assertEqual(next(m for m in v['messages'] if m['kind']=='reminder')['status'],'cancelled')
        b.plan_cuts(date(2026,11,30));self.assertEqual(b.view()['actions'],[])
    def test_no_cut_until_reminder_sent_and_grace_elapsed(self):
        self.invoice();b.plan_notifications(date(2026,11,15));b.plan_cuts(date(2026,11,30));self.assertEqual(b.view()['actions'],[])
        job=b.next_message();stamp=datetime(2026,11,20,10,tzinfo=b.TZ).timestamp()
        with patch.object(b.time,'time',return_value=stamp):b.finish_message(job,'sent','wamid.fixture')
        b.plan_cuts(date(2026,11,21));self.assertEqual(b.view()['actions'],[])
        b.plan_cuts(datetime(2026,11,26,9,tzinfo=b.TZ));self.assertEqual(b.view()['actions'],[])
        b.plan_cuts(datetime(2026,11,26,11,tzinfo=b.TZ));b.plan_cuts(datetime(2026,11,26,11,tzinfo=b.TZ));self.assertEqual(len(b.view()['actions']),1)
    def test_cut_is_cancelled_when_paid_and_restore_queued_after_cut(self):
        inv=self.invoice()
        with store.db() as con:
            b.setup(con);con.execute("INSERT INTO billing_actions(invoice_id,kind,original_plan_id,status,updated) VALUES(?,'cut','queue-1','done',0)",(inv['id'],))
        b.record_payment({'invoice_id':inv['id'],'method':'transfer','paid_date':'2026-11-15'})
        action=b.next_action('router.example',allow_cuts=False)
        self.assertEqual(action['kind'],'restore');self.assertEqual(action['original_plan_id'],'queue-1')
    def test_month_end_and_no_free_or_unknown_price_invoices(self):
        b.enroll({'due_day':30,'enabled':True,'zone':'30'},self.client,'router.example')
        b.generate(self.snap,at=date(2027,2,26));self.assertEqual(b.view()['invoices'][0]['due_date'],'2027-02-28')
        self.client['commercial_plan']['price_pending']=True;b.generate(self.snap,at=date(2027,3,30));self.assertEqual(len(b.view()['invoices']),1)
    def test_automation_requires_meta_setup_and_defaults_off(self):
        self.assertFalse(b.settings()['automation_enabled'])
        with self.assertRaises(b.BillingError):b.save_settings({'automation_enabled':True})
        self.invoice();send=Mock();worker.tick({'lock':threading.Lock()},Mock(),Mock(),Mock(),send)
        send.assert_not_called()
    def test_interrupted_send_never_retries_automatically(self):
        self.invoice();b.plan_notifications(date(2026,11,15));self.assertIsNotNone(b.next_message());b.recover_interrupted()
        self.assertEqual(b.view()['messages'][0]['status'],'unknown');self.assertIsNone(b.next_message())
    def test_template_payload_and_phone_validation(self):
        self.invoice();b.plan_notifications(date(2026,11,15));job=b.next_message();payload=wa.template_payload(job,b.settings())
        self.assertEqual(payload['to'],'18095550123');self.assertEqual(payload['type'],'template')
        self.assertEqual(len(payload['template']['components'][0]['parameters']),4)
        with self.assertRaises(wa.WhatsAppError):wa.phone('809123')
    def test_worker_sends_receipt_once_and_unknown_send_stays_for_review(self):
        inv=self.invoice();b.record_payment({'invoice_id':inv['id'],'method':'cash','paid_date':'2026-11-15'})
        with patch.object(wa,'TOKEN','fixture-token'):
            b.save_settings({'whatsapp_enabled':True,'phone_number_id':'1234567890'})
            send=Mock(return_value='wamid.accepted')
            local={'lock':threading.Lock()}
            worker.tick(local,Mock(),Mock(),Mock(),send);worker.tick(local,Mock(),Mock(),Mock(),send)
        self.assertEqual(send.call_count,2);self.assertEqual([c.args[0]['kind'] for c in send.call_args_list],['receipt','payment_receipt'])
        self.assertTrue(all(m['status']=='sent' for m in b.view()['messages']))
    def test_worker_never_cuts_a_paid_invoice(self):
        inv=self.invoice()
        with store.db() as con:
            b.setup(con);con.execute("INSERT INTO billing_actions(invoice_id,kind,original_plan_id,updated) VALUES(?,'cut','queue-1',0)",(inv['id'],))
        b.record_payment({'invoice_id':inv['id'],'method':'cash','paid_date':'2026-11-15'})
        local={'lock':threading.Lock(),'router':{'host':'router.example'},'snapshot':self.snap}
        with patch.object(wa,'TOKEN','fixture-token'),patch.object(worker.billing_service,'change_plan') as change:
            b.save_settings({'whatsapp_enabled':True,'phone_number_id':'1234567890','automation_enabled':True})
            worker.tick(local,Mock(return_value=self.snap),Mock(),Mock(),Mock(return_value='wamid.receipt'))
        change.assert_not_called();self.assertEqual(b.view()['actions'][0]['status'],'cancelled')
    def test_disabling_customer_cancels_unsent_notices(self):
        self.invoice();b.plan_notifications(date(2026,11,15))
        b.enroll({'due_day':15,'enabled':False,'zone':'15'},self.client,'router.example')
        b.plan_notifications(date(2026,11,16))
        self.assertEqual(b.view()['messages'][0]['status'],'cancelled')
    def test_zone_cycles_offline_and_manual_overrides(self):
        with store.db() as con:con.execute('DELETE FROM billing_enrollments')
        b.save_zone_rules([{'endpoint':'router.example','zone':'PAGO DIA 30','ranges':'192.168.50.1/24'},{'endpoint':'router.example','zone':'PAGO DIA 15','ranges':'192.168.60.1/24'}])
        self.client['account']={'remote-address':'192.168.50.20'}
        b.sync_zones(self.snap);e=b.view()['enrollments'][0]
        self.assertEqual((e['due_day'],e['source'],e['enabled']),(30,'auto',1))
        self.client['account']['remote-address']='192.168.60.20'
        b.sync_zones(self.snap);self.assertEqual(b.view()['enrollments'][0]['due_day'],15)
        b.enroll({'due_day':25,'zone':'Excepción','enabled':False},self.client,'router.example')
        b.sync_zones(self.snap);e=b.view()['enrollments'][0]
        self.assertEqual((e['due_day'],e['source'],e['enabled']),(25,'manual',0))
    def test_zone_pending_requirements_and_conflicting_networks(self):
        with store.db() as con:con.execute('DELETE FROM billing_enrollments')
        rule={'endpoint':'router.example','zone':'PAGO DIA 30','ranges':'192.168.50.1/24'}
        b.save_zone_rules([rule]);self.client['queue_binding']={'target':'192.168.50.22/32'}
        self.client['contact']['phone']='';b.sync_zones(self.snap)
        e=b.view()['enrollments'][0];self.assertEqual(e['due_day'],30);self.assertTrue(e['enabled'])  # el corte ya no exige teléfono
        self.client['contact']['phone']='+18095550123';b.sync_zones(self.snap)
        self.assertTrue(b.view()['enrollments'][0]['enabled'])
        b.generate(self.snap,at=date(2026,11,27));b.plan_notifications(date(2026,11,30))
        b.save_zone_rules([rule,{**rule,'zone':'PAGO DIA 15'}]);b.sync_zones(self.snap)
        self.assertFalse(b.view()['enrollments'][0]['enabled'])
        self.assertTrue(all(m['status']=='cancelled' for m in b.view()['messages']))
