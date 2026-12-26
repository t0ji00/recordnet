import tempfile
import time
import threading
import unittest
from datetime import date,datetime
from pathlib import Path
from unittest.mock import patch,Mock
import billing as b
import billing_worker as worker
import message_templates as mt
import plan_catalog as store
import whatsapp_sender as wa

class TemplateTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        p=patch.object(store,'DB_PATH',Path(self.tmp.name)/'t.db');p.start();self.addCleanup(p.stop)
        d=patch.object(b,'today',return_value=date(2026,11,15));d.start();self.addCleanup(d.stop)
        self.client={'id':'*1','username':'ana','comment':'Ana Gómez','source':'PPP Secrets','contact':{'phone':'+1 809 555 0123'},'commercial_plan':{'plan_id':'queue-1','name':'30 Mbps','price_cents':150000,'currency':'DOP','binding_kind':'queue','price_pending':False}}
        self.snap={'host':'router.example','clients':[self.client]}
        b.enroll({'due_day':15,'enabled':True,'zone':'PAGO DIA 15'},self.client,'router.example')
    def tpl(self,**changes):
        t=b.settings()['templates']
        for kind,fields in changes.items():t[kind].update(fields)
        return t
    def test_five_templates_with_agreed_timing(self):
        cfg=b.settings();self.assertEqual(list(cfg['templates']),mt.KINDS)
        self.assertEqual((cfg['notice_days'],cfg['cut_days']),(2,6))
        self.assertTrue(all(t['enabled'] for t in cfg['templates'].values()))
    def test_old_settings_are_migrated(self):
        import json
        with store.db() as con:
            b.setup(con);con.execute('UPDATE billing_settings SET payload=?',(json.dumps({'notice_days':3,'cut_days':2,'templates':{'upcoming':'mi_aviso','reminder':'x','receipt':'y'}}),))
        cfg=b.settings();self.assertEqual((cfg['notice_days'],cfg['cut_days']),(2,6))
        self.assertEqual(cfg['templates']['upcoming']['meta_name'],'mi_aviso');self.assertIn('cut_notice',cfg['templates'])
    def test_meta_conversion_and_validation(self):
        text,keys=mt.to_meta('Hola {cliente}, pagaste {monto}. Gracias {cliente}.')
        self.assertEqual(text,'Hola {{1}}, pagaste {{2}}. Gracias {{3}}.');self.assertEqual(keys,['cliente','monto','cliente'])
        with self.assertRaises(b.BillingError):b.save_settings({'templates':self.tpl(reminder={'body':'Hola {nombre_raro}.'})})
        with self.assertRaises(b.BillingError):b.save_settings({'templates':self.tpl(reminder={'meta_name':'Con Espacios'})})
        with self.assertRaises(b.BillingError):b.save_settings({'templates':self.tpl(reminder={'body':'   '})})
        self.assertTrue(mt.warnings('{cliente} hola'));self.assertTrue(mt.warnings('Hola {cliente}.'));self.assertFalse(mt.warnings('Hola {cliente}, gracias.'))
    def test_edited_text_drives_parameters(self):
        b.save_settings({'company_name':'Record Net SRL','templates':self.tpl(upcoming={'body':'Hola {cliente}, {empresa} te recuerda pagar {monto} antes del {fecha_vencimiento}. Gracias.','meta_name':'aviso_nuevo'})})
        b.generate(self.snap,at=date(2026,11,13));b.plan_notifications(date(2026,11,13))
        with patch.object(b,'today',return_value=date(2026,11,13)):job=b.next_message()
        payload=wa.template_payload(job,b.settings())
        self.assertEqual(payload['template']['name'],'aviso_nuevo')
        self.assertEqual([p['text'] for p in payload['template']['components'][0]['parameters']],['Ana Gómez','Record Net SRL','DOP 1,500.00','15/11/2026'])
    def test_payment_sends_confirmation_then_receipt_with_details(self):
        b.generate(self.snap,at=date(2026,11,13));inv=b.view()['invoices'][0]
        b.record_payment({'invoice_id':inv['id'],'method':'transfer','reference':'TRX-9','paid_date':'2026-11-14'})
        first=b.next_message();b.finish_message(first,'sent','w1');second=b.next_message()
        self.assertEqual((first['kind'],second['kind']),('receipt','payment_receipt'))
        params=[p['text'] for p in wa.template_payload(second,b.settings())['template']['components'][0]['parameters']]
        self.assertIn('Transferencia',params);self.assertIn('TRX-9',params);self.assertIn('noviembre 2026',params);self.assertIn('14/11/2026',params)
    def test_disabled_templates_are_not_queued(self):
        b.save_settings({'templates':self.tpl(upcoming={'enabled':False},payment_receipt={'enabled':False})})
        b.generate(self.snap,at=date(2026,11,13));b.plan_notifications(date(2026,11,13));self.assertEqual(b.view()['messages'],[])
        inv=b.view()['invoices'][0];b.record_payment({'invoice_id':inv['id'],'method':'cash','paid_date':'2026-11-14'})
        self.assertEqual([m['kind'] for m in b.view()['messages']],['receipt'])
    def test_cut_notice_after_cut_and_cancelled_when_paid(self):
        b.generate(self.snap,at=date(2026,11,13));inv=b.view()['invoices'][0]
        with store.db() as con:
            b.setup(con);con.execute("INSERT INTO billing_actions(invoice_id,kind,original_plan_id,status,updated) VALUES(?,'cut','queue-1','done',?)",(inv['id'],datetime(2026,11,21,8,tzinfo=b.TZ).timestamp()))
        b.queue_cut_notice(inv['id']);job=b.next_message()
        self.assertEqual(job['kind'],'cut_notice');self.assertEqual(mt.values(job,'X')['fecha_corte'],'21/11/2026')
        b.finish_message(job,'failed',error='x')
        b.record_payment({'invoice_id':inv['id'],'method':'cash','paid_date':'2026-11-15'})
        self.assertEqual(next(m for m in b.view()['messages'] if m['kind']=='cut_notice')['status'],'cancelled')
    def test_cut_without_reminder_template_uses_cut_date(self):
        b.save_settings({'templates':self.tpl(reminder={'enabled':False})})
        b.generate(self.snap,at=date(2026,11,13))
        b.plan_cuts(date(2026,11,20));self.assertEqual(b.view()['actions'],[])
        b.plan_cuts(date(2026,11,21));self.assertEqual(len(b.view()['actions']),1)
    def test_view_exposes_editor_catalog(self):
        cat=b.view()['template_catalog'];self.assertEqual(cat['kinds'],mt.KINDS)
        self.assertIn('{{1}}',cat['meta']['receipt']['text']);self.assertIn('María Pérez',cat['meta']['receipt']['preview'])

class DailyLimitTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        p=patch.object(store,'DB_PATH',Path(self.tmp.name)/'t.db');p.start();self.addCleanup(p.stop)
        d=patch.object(b,'today',return_value=date(2026,11,13));d.start();self.addCleanup(d.stop)
        self.clients=[{'id':f'*{n}','username':f'u{n}','comment':f'Cliente {n}','source':'PPP Secrets','contact':{'phone':f'+1 809 555 {1000+n}'},'commercial_plan':{'plan_id':'q','name':'P','price_cents':100000,'currency':'DOP','binding_kind':'queue','price_pending':False}} for n in range(5)]
        for c in self.clients:b.enroll({'due_day':15,'enabled':True,'zone':'Z'},c,'r')
        b.generate({'host':'r','clients':self.clients},at=date(2026,11,13));b.plan_notifications(date(2026,11,13))
    def drain(self):
        sent=[]
        while (job:=b.next_message()):b.finish_message(job,'sent','w');sent.append(job)
        return sent
    def test_cap_holds_new_customers_until_window_frees(self):
        b.save_settings({'daily_limit':3});sent=self.drain()
        self.assertEqual(len(sent),3);u=b.usage();self.assertEqual((u['used'],u['queued'],u['blocked']),(3,2,True))
        later=time.time()+b.WINDOW+60
        with patch.object(b.time,'time',return_value=later):
            self.assertEqual(b.usage()['used'],0);job=b.next_message();self.assertIsNotNone(job)
    def test_already_contacted_customer_does_not_count_again(self):
        b.save_settings({'daily_limit':1});first=self.drain()[0]
        inv=next(i for i in b.view()['invoices'] if i['id']==first['invoice_id'])
        b.record_payment({'invoice_id':inv['id'],'method':'cash','paid_date':'2026-11-13'})
        kinds=[j['kind'] for j in self.drain()]
        self.assertEqual(kinds,['receipt','payment_receipt']);self.assertEqual(b.usage()['used'],1)
    def test_priority_receipts_before_reminders(self):
        b.save_settings({'daily_limit':100})
        inv=b.view()['invoices'][-1];b.record_payment({'invoice_id':inv['id'],'method':'cash','paid_date':'2026-11-13'})
        self.assertEqual(b.next_message()['kind'],'receipt')
    def test_late_upcoming_notice_is_dropped(self):
        with patch.object(b,'today',return_value=date(2026,11,15)):self.assertIsNone(b.next_message())
        self.assertTrue(all(m['status']=='cancelled' for m in b.view()['messages']))

if __name__=='__main__':unittest.main()
