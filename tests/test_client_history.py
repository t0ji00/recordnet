import tempfile
from pathlib import Path
import unittest
from unittest.mock import patch
import client_history as history
import plan_catalog as store

class HistoryTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        p=patch.object(store,'DB_PATH',Path(self.tmp.name)/'history.db');p.start();self.addCleanup(p.stop)
        self.client={'id':'*1','username':'ana','source':'PPP Secrets','online':True,'address':'192.168.50.2','caller_id':'AA:BB','uptime':'1h','rx_bytes':100,'tx_bytes':200,'password':'NEVER_SAVE','download_bps':123}
    def snap(self,c,host='router.example',at=100):return history.enrich({'host':host,'updated_at':at,'clients':[c]})['clients'][0]
    def test_offline_keeps_history_without_fabricating_live_session(self):
        self.snap(self.client)
        result=self.snap({**self.client,'online':False,'address':'','uptime':'','rx_bytes':None,'tx_bytes':None,'download_bps':None},at=200)
        self.assertEqual(result['address'],'');self.assertFalse(result['online']);self.assertIsNone(result['download_bps'])
        self.assertEqual(result['last_connection']['address'],'192.168.50.2');self.assertEqual(result['last_connection']['observed_at'],100)
        self.assertEqual(result['last_connection']['tx_bytes'],200)
        with store.db() as con:payload=con.execute('SELECT payload FROM client_session_history').fetchone()[0]
        self.assertNotIn('NEVER_SAVE',payload);self.assertNotIn('download_bps',payload)
    def test_history_scoped_to_router_and_identity(self):
        self.snap(self.client);offline={**self.client,'online':False,'address':''}
        self.assertIsNone(self.snap(offline,host='other.example')['last_connection'])
        self.assertIsNone(self.snap({**offline,'username':'different'})['last_connection'])
    def test_new_observation_persists_without_previous_snapshot(self):
        self.snap(self.client)
        updated=self.snap({**self.client,'address':'192.168.50.5','uptime':'2h'},at=300)
        self.assertEqual(updated['last_connection']['observed_at'],300)
        result=self.snap({'id':'*1','username':'ana','source':'PPP Secrets','online':False},at=400)
        self.assertEqual(result['last_connection']['address'],'192.168.50.5')
