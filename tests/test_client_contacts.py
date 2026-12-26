import tempfile
from pathlib import Path
from unittest.mock import patch
import unittest
import client_contacts as contacts
import plan_catalog as store

class ContactTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        self.p=patch.object(store,'DB_PATH',Path(self.tmp.name)/'contacts.db');self.p.start();self.addCleanup(self.p.stop)
    def test_round_trip_and_separate_routers(self):
        values={'phone':'+1 809 555 0123','address':'Calle Uno\nSector Centro','revision':0}
        contacts.save('router.example','*1',values)
        snapshot={'host':'router.example','clients':[{'id':'*1'}]}
        contacts.enrich(snapshot)
        self.assertEqual(snapshot['clients'][0]['contact']['phone'],values['phone'])
        self.assertEqual(snapshot['clients'][0]['contact']['address'],values['address'])
        other={'host':'other.example','clients':[{'id':'*1'}]};contacts.enrich(other)
        self.assertEqual(other['clients'][0]['contact']['revision'],0)
    def test_stale_edits_and_invalid_data(self):
        values={'phone':'123','address':'Mi casa','revision':0}
        contacts.save('router.example','*1',values)
        with self.assertRaises(contacts.ContactError):contacts.save('router.example','*1',values)
        for change in ({'phone':'a'*41},{'phone':'line\nbreak'},{'address':'a'*601},{'address':None}):
            with self.assertRaises(contacts.ContactError):contacts.save('router.example','*2',{**values,**change})
    def test_clear_contact_fields(self):
        contacts.save('router.example','*1',{'phone':'123','address':'Mi casa','revision':0})
        result=contacts.save('router.example','*1',{'phone':'','address':'','revision':1})
        self.assertEqual(result,{'phone':'','address':'','revision':2})

class LocationTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        self.p=patch.object(store,'DB_PATH',Path(self.tmp.name)/'contacts.db');self.p.start();self.addCleanup(self.p.stop)
    def snap(self):
        s={'host':'router.example','clients':[{'id':'*1'},{'id':'*2'}]};contacts.enrich(s);return s['clients']
    def test_location_keeps_contact_and_revision(self):
        contacts.save('router.example','*1',{'phone':'123','address':'Mi casa','revision':0})
        self.assertEqual(contacts.set_location('router.example','*1',{'lat':'18.4861234','lng':-69.9312}),{'lat':18.486123,'lng':-69.9312})
        c=self.snap()[0];self.assertEqual((c['contact']['phone'],c['contact']['revision']),('123',1));self.assertEqual(c['location'],{'lat':18.486123,'lng':-69.9312})
        contacts.save('router.example','*1',{'phone':'456','address':'Otra','revision':1})
        self.assertEqual(self.snap()[0]['location'],{'lat':18.486123,'lng':-69.9312})
    def test_location_without_contact_and_clear(self):
        contacts.set_location('router.example','*2',{'lat':18.5,'lng':-70})
        c=self.snap()[1];self.assertEqual((c['contact']['phone'],c['location']),('',{'lat':18.5,'lng':-70.0}))
        self.assertIsNone(contacts.set_location('router.example','*2',{'clear':True}));self.assertIsNone(self.snap()[1]['location'])
    def test_invalid_location(self):
        for bad in ({'lat':'a','lng':1},{'lat':95,'lng':1},{'lat':1,'lng':181},{'lat':float('nan'),'lng':1},{}):
            with self.assertRaises(contacts.ContactError):contacts.set_location('router.example','*1',bad)
