import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

import client_usage as usage
import devices
import plan_catalog as store


class UsageTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(); self.addCleanup(self.tmp.cleanup)
        p = patch.object(store, 'DB_PATH', Path(self.tmp.name) / 'usage.db'); p.start(); self.addCleanup(p.stop)
        usage.STATE.update({'hist': {}, 'day': None, 'today': {}, 'pending': {}, 'flushed': 0.0, 'pruned': None})
        devices.CLIENT_LIVE.update({'at': 0, 'prev': {}, 'clients': {}, 'rb': {'cpu-load': 1}, 'rb_at': 1e18})

    def run_samples(self, start, n, down_bps=10_000_000, up_bps=1_000_000):
        rx = tx = 0
        for i in range(n):
            now = start + i * 2
            rows = [{'name': '<pppoe-ana>', 'type': 'pppoe-in', 'rx-byte': rx, 'tx-byte': tx},
                    {'name': 'ether1', 'type': 'ether', 'rx-byte': 5, 'tx-byte': 5}]
            devices.live_clients(lambda *a, **k: [{}], now=now, rows=rows)
            rx += up_bps // 4; tx += down_bps // 4
        return start + (n - 1) * 2

    def test_live_speed_history_and_daily_split_at_midnight(self):
        start = time.mktime((2026, 12, 21, 23, 58, 0, 0, 0, -1))
        last = self.run_samples(start, 100)
        self.assertEqual(devices.CLIENT_LIVE['clients']['ana']['down'], 10_000_000)
        extra = usage.live_extra(now=last)
        self.assertEqual(len(extra['spark']['ana']), usage.SPARK)
        usage.flush_now()
        view = usage.usage_view('ana', days=3, now=last)
        self.assertEqual(len(view['hist']), usage.HIST)
        days = {d['day']: d['down'] for d in view['days']}
        self.assertEqual(sum(days.values()), 99 * 2_500_000)
        self.assertGreater(days['2026-12-21'], 0); self.assertGreater(days['2026-12-22'], 0)
        self.assertEqual(view['today']['peak_down'], 10_000_000)

    def test_counter_reset_is_ignored(self):
        now = time.time()
        devices.live_clients(lambda *a, **k: [{}], now=now, rows=[{'name': '<pppoe-ana>', 'type': 'pppoe-in', 'rx-byte': 1000, 'tx-byte': 9000}])
        devices.live_clients(lambda *a, **k: [{}], now=now + 2, rows=[{'name': '<pppoe-ana>', 'type': 'pppoe-in', 'rx-byte': 10, 'tx-byte': 20}])
        self.assertEqual(usage.usage_view('ana', days=1, now=now + 2)['today']['down'], 0)


if __name__ == '__main__':
    unittest.main()


class DropTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(); self.addCleanup(self.tmp.cleanup)
        p = patch.object(store, 'DB_PATH', Path(self.tmp.name) / 'drops.db'); p.start(); self.addCleanup(p.stop)
        usage.STATE.update({'hist': {}, 'day': None, 'today': {}, 'pending': {}, 'flushed': 0.0, 'pruned': None})
        devices.CLIENT_LIVE.update({'at': 0, 'prev': {}, 'clients': {}, 'rb': {'cpu-load': 1}, 'rb_at': 1e18, 'primed': False})
        self.t = time.mktime((2026, 12, 21, 10, 0, 0, 0, 0, -1)); self.bytes = {}

    def poll(self, users, reset=()):
        rows = []
        for u in users:
            b = 0 if u in reset else self.bytes.get(u, 0) + 1000
            self.bytes[u] = b
            rows.append({'name': f'<pppoe-{u}>', 'type': 'pppoe-in', 'rx-byte': b, 'tx-byte': b})
        devices.live_clients(lambda *a, **k: [{}], now=self.t, rows=rows); self.t += 2

    def test_session_drops_reconnects_and_failed_reads(self):
        everyone = [f'c{i}' for i in range(8)]
        self.poll(everyone)                       # arranque: no cuenta caídas
        self.poll(everyone)
        self.poll([u for u in everyone if u != 'c1'])   # c1 se cae
        self.poll([u for u in everyone if u != 'c1'])
        self.poll(everyone)                       # c1 vuelve
        self.poll(everyone, reset={'c2'})         # c2 se reconectó entre dos lecturas
        self.poll([])                             # lectura vacía: no es caída masiva
        self.poll(everyone)
        d = usage.drop_counts(1, now=self.t)
        self.assertEqual(d['c1']['pppoe'], 1); self.assertEqual(d['c1']['down_seconds'], 4)
        self.assertEqual(d['c2']['pppoe'], 1)
        self.assertEqual(set(d), {'c1', 'c2'})
        self.assertEqual(usage.drop_counts(7, now=self.t + 3 * 86400)['c1']['pppoe'], 1)
        self.assertEqual(usage.drop_counts(1, now=self.t + 3 * 86400), {})

    def test_onu_drops_follow_links(self):
        with patch.object(devices, 'load_links', return_value={'ana': {'onu': '0/1:3'}}):
            devices.ONU_SEEN.clear()
            devices.track_onu_drops([{'id': '0/1:3', 'online': True}], now=self.t)
            devices.track_onu_drops([{'id': '0/1:3', 'online': False}], now=self.t + 10)
            devices.track_onu_drops([{'id': '0/1:3', 'online': True}], now=self.t + 70)
        d = usage.drop_counts(1, now=self.t + 80)['ana']
        self.assertEqual((d['onu'], d['pppoe']), (1, 0))
        self.assertEqual(usage.recent_drops('ana')[0]['back_at'], self.t + 70)

    def test_summary_periods(self):
        day = time.mktime((2026, 12, 21, 12, 0, 0, 0, 0, -1))
        with store.db() as con:
            usage.setup(con)
            con.executemany('INSERT INTO client_usage VALUES(?,?,?,?,0,0)', [('ana', '2026-12-21', 100, 1), ('ana', '2026-12-18', 200, 2), ('ana', '2026-12-01', 400, 4)])
        usage.STATE.update({'day': '2026-12-21', 'today': {'ana': [100, 1, 0, 0]}})
        self.assertEqual(usage.usage_totals(1, now=day)['ana'], [100, 1])
        self.assertEqual(usage.usage_totals(7, now=day)['ana'], [300, 3])
        self.assertEqual(usage.usage_totals(30, now=day)['ana'], [700, 7])


class CauseTests(DropTests):
    def causes(self, user, **k):
        return [(d['cause'], d['kind']) for d in usage.recent_drops(user, now=self.t + 3000, **k)]

    def test_power_and_fiber_from_olt(self):
        for u, reason in (('ana', 'Dying_gasp'), ('leo', 'TIMEOUT')):
            usage.went_down(u, 'onu', self.t); usage.went_down(u, 'pppoe', self.t + 25)
            usage.came_back(u, 'onu', self.t + 60); usage.came_back(u, 'pppoe', self.t + 70)
            usage.set_onu_reasons([(u, reason, self.t + 65)])
        self.assertEqual(self.causes('ana'), [('power', 'pppoe')])
        self.assertEqual(self.causes('leo'), [('fiber', 'pppoe')])

    def test_reason_of_another_drop_is_not_used(self):
        usage.went_down('ana', 'onu', self.t); usage.came_back('ana', 'onu', self.t + 60)
        usage.set_onu_reasons([('ana', 'Dying_gasp', self.t - 5000)])
        self.assertEqual(self.causes('ana'), [('unknown', 'onu')])

    def test_router_session_and_panel(self):
        for u in ('ana', 'banca', 'leo'):
            usage.went_down(u, 'pppoe', self.t, back_at=self.t + 20)
        usage.note_action('leo', 'disconnect', at=self.t - 2)
        self.assertEqual(self.causes('ana', onu_users={'ana', 'leo'}), [('router', 'pppoe')])
        self.assertEqual(self.causes('banca', onu_users={'ana', 'leo'}), [('session', 'pppoe')])
        self.assertEqual(self.causes('leo', onu_users={'ana', 'leo'}), [('panel', 'pppoe')])

    def test_general_outage(self):
        for i in range(12):
            usage.went_down(f'c{i}', 'onu', self.t); usage.went_down(f'c{i}', 'pppoe', self.t + 20)
        usage.set_onu_reasons([(f'c{i}', 'Dying_gasp', None) for i in range(1, 12)])
        d = usage.recent_drops('c0', now=self.t + 100)[0]   # su motivo se deduce del resto
        self.assertEqual((d['cause'], d['together']), ('power', 12)); self.assertIn('12 clientes', d['text'])
        self.assertEqual(usage.last_causes(1, now=self.t + 100)['c5']['last']['cause'], 'power')

    def test_general_outage_with_onus_on(self):
        for i in range(12):
            usage.went_down(f'c{i}', 'pppoe', self.t)
        self.assertEqual(self.causes('c3'), [('network', 'pppoe')])
