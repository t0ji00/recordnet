"""Consumo de cada cliente: historial corto en memoria para las gráficas en vivo y total diario guardado.

Se alimenta de la misma lectura de interfaces PPPoE que ya hace devices.live_clients cada 2 s,
así que no agrega consultas a la RB. El total del día se acumula en memoria y se guarda una vez por minuto.
"""
import threading
import time
from bisect import bisect_left, bisect_right
from collections import deque

import plan_catalog as store

HIST = 90             # 90 muestras de 2 s = 3 minutos de gráfica
SPARK = 30            # en la lista se envían los últimos 60 s
FLUSH_SECONDS = 60
KEEP_DAYS = 400
LOCK = threading.Lock()
STATE = {'hist': {}, 'day': None, 'today': {}, 'pending': {}, 'flushed': 0.0, 'pruned': None}


def _day(t=None):
    return time.strftime('%Y-%m-%d', time.localtime(t))


def setup(con):
    con.execute('CREATE TABLE IF NOT EXISTS client_usage(username TEXT NOT NULL,day TEXT NOT NULL,'
                'down_bytes INTEGER NOT NULL DEFAULT 0,up_bytes INTEGER NOT NULL DEFAULT 0,'
                'peak_down INTEGER NOT NULL DEFAULT 0,peak_up INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(username,day))')
    # Caídas: 'pppoe' = se cerró la sesión del cliente; 'onu' = la ONU se apagó o perdió la fibra.
    con.execute('CREATE TABLE IF NOT EXISTS client_drops(id INTEGER PRIMARY KEY,username TEXT NOT NULL,kind TEXT NOT NULL,at REAL NOT NULL,back_at REAL)')
    if 'reason' not in {r[1] for r in con.execute('PRAGMA table_info(client_drops)')}:
        con.execute('ALTER TABLE client_drops ADD COLUMN reason TEXT')   # motivo que dio la OLT
    # Sesiones que cerró el propio panel y ONUs que reinició: target = usuario o id de ONU.
    con.execute('CREATE TABLE IF NOT EXISTS client_actions(target TEXT NOT NULL,action TEXT NOT NULL,at REAL NOT NULL)')
    con.execute('CREATE INDEX IF NOT EXISTS client_actions_at ON client_actions(at)')
    con.execute('CREATE INDEX IF NOT EXISTS client_drops_at ON client_drops(at)')
    con.execute('CREATE INDEX IF NOT EXISTS client_drops_user ON client_drops(username,kind,at)')


def _load_day(day):
    try:
        with store.db() as con:
            setup(con)
            rows = con.execute('SELECT username,down_bytes,up_bytes,peak_down,peak_up FROM client_usage WHERE day=?', (day,)).fetchall()
        return {r[0]: [r[1], r[2], r[3], r[4]] for r in rows}
    except Exception:
        return {}


def _flush_locked():
    pending, STATE['pending'] = STATE['pending'], {}
    STATE['flushed'] = time.time()
    if not pending:
        return
    try:
        with store.db() as con:
            setup(con)
            con.executemany('INSERT INTO client_usage(username,day,down_bytes,up_bytes,peak_down,peak_up) VALUES(?,?,?,?,?,?) '
                            'ON CONFLICT(username,day) DO UPDATE SET down_bytes=down_bytes+excluded.down_bytes,'
                            'up_bytes=up_bytes+excluded.up_bytes,peak_down=max(peak_down,excluded.peak_down),'
                            'peak_up=max(peak_up,excluded.peak_up)',
                            [(u, d, v[0], v[1], v[2], v[3]) for (u, d), v in pending.items()])
            today = _day()
            if STATE['pruned'] != today:
                cutoff = _day(time.time() - KEEP_DAYS * 86400)
                con.execute('DELETE FROM client_usage WHERE day<?', (cutoff,))
                con.execute('DELETE FROM client_drops WHERE at<?', (time.time() - KEEP_DAYS * 86400,))
                con.execute('DELETE FROM client_actions WHERE at<?', (time.time() - KEEP_DAYS * 86400,))
                STATE['pruned'] = today
    except Exception:
        # Si la base está ocupada, se reintenta en el próximo minuto sin perder lo acumulado.
        for k, v in pending.items():
            p = STATE['pending'].setdefault(k, [0, 0, 0, 0])
            p[0] += v[0]; p[1] += v[1]; p[2] = max(p[2], v[2]); p[3] = max(p[3], v[3])


def record(user, now, down_bytes, up_bytes, down_bps, up_bps):
    """Una muestra de un cliente: bytes bajados/subidos desde la anterior y velocidad en bit/s."""
    if down_bytes < 0 or up_bytes < 0:
        return
    with LOCK:
        day = _day(now)
        if STATE['day'] != day:
            _flush_locked()
            STATE['day'] = day
            STATE['today'] = _load_day(day)
        h = STATE['hist'].get(user)
        if h is None:
            h = STATE['hist'][user] = deque(maxlen=HIST)
        h.append((int(now), int(down_bps), int(up_bps)))
        for bucket in (STATE['today'].setdefault(user, [0, 0, 0, 0]), STATE['pending'].setdefault((user, day), [0, 0, 0, 0])):
            bucket[0] += int(down_bytes)
            bucket[1] += int(up_bytes)
            bucket[2] = max(bucket[2], int(down_bps))
            bucket[3] = max(bucket[3], int(up_bps))


def maybe_flush(now=None):
    now = time.time() if now is None else now
    with LOCK:
        if now - STATE['flushed'] >= FLUSH_SECONDS:
            _flush_locked()
        # Quita gráficas de clientes que llevan más de 10 minutos sin datos (se desconectaron).
        for user in [u for u, h in STATE['hist'].items() if not h or now - h[-1][0] > 600]:
            STATE['hist'].pop(user, None)


def live_extra(now=None):
    """Para la lista en vivo: velocidad de los últimos 60 s y consumo de hoy de cada cliente."""
    now = time.time() if now is None else now
    with LOCK:
        spark = {u: [[x[1], x[2]] for x in list(h)[-SPARK:]] for u, h in STATE['hist'].items() if h and now - h[-1][0] < 30}
        today = {u: [v[0], v[1]] for u, v in STATE['today'].items()} if STATE['day'] == _day(now) else {}
    return {'spark': spark, 'today': today, 'day': _day(now)}


def usage_view(user, days=30, now=None, onu_users=None):
    """Detalle de un cliente: gráfica de 3 minutos, consumo de hoy y de los últimos días."""
    now = time.time() if now is None else now
    with LOCK:
        hist = [list(x) for x in STATE['hist'].get(user, [])]
        today_key = _day(now)
        today = list(STATE['today'].get(user, [0, 0, 0, 0])) if STATE['day'] == today_key else [0, 0, 0, 0]
        pending = {d: list(v) for (u, d), v in STATE['pending'].items() if u == user}
    since = _day(now - (days - 1) * 86400)
    rows = {}
    try:
        with store.db() as con:
            setup(con)
            for r in con.execute('SELECT day,down_bytes,up_bytes,peak_down,peak_up FROM client_usage WHERE username=? AND day>=? ORDER BY day', (user, since)):
                rows[r[0]] = [r[1], r[2], r[3], r[4]]
    except Exception:
        pass
    for d, v in pending.items():
        if d >= since and d != today_key:
            cur = rows.setdefault(d, [0, 0, 0, 0])
            cur[0] += v[0]; cur[1] += v[1]; cur[2] = max(cur[2], v[2]); cur[3] = max(cur[3], v[3])
    rows[today_key] = today
    out = []
    for i in range(days - 1, -1, -1):
        d = _day(now - i * 86400)
        v = rows.get(d, [0, 0, 0, 0])
        out.append({'day': d, 'down': v[0], 'up': v[1], 'peak_down': v[2], 'peak_up': v[3]})
    downs = [x[1] for x in hist]
    return {'user': user, 'hist': hist, 'seconds': 2,
            'today': {'down': today[0], 'up': today[1], 'peak_down': today[2], 'peak_up': today[3]},
            'avg_down': round(sum(downs) / len(downs)) if downs else None, 'max_down': max(downs) if downs else None,
            'days': out,
            'drops': {str(n): drop_counts(n, now, user).get(user, {'pppoe': 0, 'onu': 0, 'down_seconds': 0}) for n in (1, 7, 30)},
            'recent_drops': recent_drops(user, now=now, onu_users=onu_users)}


def flush_now():
    with LOCK:
        _flush_locked()


# ---------------------------------------------------------------- Caídas
def went_down(user, kind, at, back_at=None):
    """Registra una caída. Con back_at (reconexión en el mismo intervalo) queda cerrada de una vez."""
    try:
        with store.db() as con:
            setup(con)
            open_row = con.execute('SELECT id FROM client_drops WHERE username=? AND kind=? AND back_at IS NULL', (user, kind)).fetchone()
            if open_row and back_at is None:
                return  # ya estaba caído
            con.execute('INSERT INTO client_drops(username,kind,at,back_at) VALUES(?,?,?,?)', (user, kind, at, back_at))
    except Exception:
        pass


def came_back(user, kind, at):
    try:
        with store.db() as con:
            setup(con)
            con.execute('UPDATE client_drops SET back_at=? WHERE id=(SELECT id FROM client_drops WHERE username=? AND kind=? AND back_at IS NULL ORDER BY at DESC LIMIT 1)', (at, user, kind))
    except Exception:
        pass


def came_back_many(users, kind, at):
    if not users:
        return
    try:
        with store.db() as con:
            setup(con)
            con.executemany('UPDATE client_drops SET back_at=? WHERE username=? AND kind=? AND back_at IS NULL', [(at, u, kind) for u in users])
    except Exception:
        pass


def _day_start(days_back, now):
    lt = time.localtime(now)
    midnight = time.mktime((lt.tm_year, lt.tm_mon, lt.tm_mday, 0, 0, 0, 0, 0, -1))
    return midnight - days_back * 86400


def drop_counts(days, now=None, user=None):
    """Caídas desde el inicio del día hace (days-1) días: {usuario: {'pppoe': n, 'onu': n, 'down_seconds': s}}."""
    now = time.time() if now is None else now
    since = _day_start(days - 1, now)
    out = {}
    try:
        with store.db() as con:
            setup(con)
            q = 'SELECT username,kind,COUNT(*),SUM(COALESCE(back_at,?)-at) FROM client_drops WHERE at>=?' + (' AND username=?' if user else '') + ' GROUP BY username,kind'
            for u, kind, n, secs in con.execute(q, (now, since) + ((user,) if user else ())):
                d = out.setdefault(u, {'pppoe': 0, 'onu': 0, 'down_seconds': 0})
                d[kind] = n
                if kind == 'pppoe':
                    d['down_seconds'] = round(secs or 0)
    except Exception:
        pass
    return out


def note_action(target, action, at=None):
    """Anota que la desconexión la provocó el panel ('disconnect', 'service' o 'reboot')."""
    try:
        with store.db() as con:
            setup(con)
            con.execute('INSERT INTO client_actions(target,action,at) VALUES(?,?,?)', (target, action, time.time() if at is None else at))
    except Exception:
        pass


def set_onu_reasons(items):
    """Guarda el motivo de la OLT en la última caída de fibra de cada cliente: [(usuario, motivo, volvió_a_las | None)].

    La OLT solo recuerda la última caída, así que se comprueba que la hora de regreso coincida."""
    try:
        with store.db() as con:
            setup(con)
            waiting = {}
            for i, u, back in con.execute("SELECT id,username,back_at FROM client_drops WHERE kind='onu' AND reason IS NULL ORDER BY at"):
                waiting[u] = (i, back)
            last = dict(con.execute("SELECT username,MAX(id) FROM client_drops WHERE kind='onu' GROUP BY username"))
            for user, reason, back in items:
                row = waiting.get(user)
                if not reason or not row or last.get(user) != row[0]:
                    continue
                if (row[1] is None and back is None) or (row[1] is not None and back is not None and abs(row[1] - back) <= 120):
                    con.execute('UPDATE client_drops SET reason=? WHERE id=?', (reason, row[0]))
    except Exception:
        pass


MASS_CLIENTS = 10      # tantos clientes caídos a la vez se consideran un corte general
MASS_SECONDS = 90
CAUSES = {
    'panel': 'Hecho desde RecordNet', 'power': 'Sin corriente', 'fiber': 'Fibra o ONU sin respuesta',
    'router': 'Router del cliente', 'network': 'Corte general de red', 'unknown': 'Motivo no registrado', 'session': 'Sesión cerrada'}


def _olt_cause(reason):
    return None if not reason else 'power' if reason == 'Dying_gasp' else 'fiber' if reason == 'TIMEOUT' else 'network' if reason == 'OLT-init' else 'unknown'


def explain_drops(since, user=None, onu_users=None):
    """Caídas desde `since` con su causa, de la más reciente a la más vieja. La caída de la ONU y la de la sesión
    que provoca se muestran como una sola. onu_users: clientes con ONU conocida en la OLT."""
    with store.db() as con:
        setup(con)
        rows = [dict(zip(('user', 'kind', 'at', 'back_at', 'reason'), r)) for r in
                con.execute('SELECT username,kind,at,back_at,reason FROM client_drops WHERE at>=? ORDER BY at', (since - 600,))]
        actions = {}
        for target, action, at in con.execute('SELECT target,action,at FROM client_actions WHERE at>=? ORDER BY at', (since - 600,)):
            actions.setdefault(target, []).append((action, at))
    onus = {}
    for r in rows:
        if r['kind'] == 'onu':
            onus.setdefault(r['user'], []).append(r)
    sessions = [r for r in rows if r['kind'] == 'pppoe']
    s_at, o_at, o_rows = [r['at'] for r in sessions], [r['at'] for r in rows if r['kind'] == 'onu'], [r for r in rows if r['kind'] == 'onu']
    used, out = set(), []

    def describe(r, onu):
        at = r['at']
        for action, when in actions.get(r['user'], []):
            if -15 <= at - when <= 60:
                return 'panel', 1, {'disconnect': 'La sesión se desconectó desde RecordNet.', 'reboot': 'La ONU se reinició desde RecordNet.'}.get(
                    action, 'RecordNet cerró la sesión para aplicar un corte, una reactivación o un cambio de servicio.')
        near = sessions[bisect_left(s_at, at - MASS_SECONDS):bisect_right(s_at, at + MASS_SECONDS)]
        together = len({x['user'] for x in near})
        mass = together >= MASS_CLIENTS
        cause = _olt_cause(onu['reason']) if onu else None
        if mass:
            near_onu = o_rows[bisect_left(o_at, at - MASS_SECONDS):bisect_right(o_at, at + MASS_SECONDS)]
            known = [c for c in (_olt_cause(x['reason']) for x in near_onu) if c]
            head = f'Corte general: {together} clientes cayeron a la vez. '
            if cause == 'power' or (cause is None and known and known.count('power') * 2 > len(known)):
                return 'power', together, head + 'Los equipos se quedaron sin corriente: apagón en la zona.'
            if cause == 'fiber':
                return 'fiber', together, head + 'La OLT dejó de ver las ONUs sin aviso de apagado: revisar fibra troncal o PON.'
            if len(near_onu) * 2 < together:
                return 'network', together, head + 'Las ONUs siguieron encendidas: revisar RB, OLT o el enlace entre ellas.'
            return 'unknown', together, head + 'Las ONUs también se apagaron; el motivo exacto no quedó registrado.'
        if onu:
            return {'power': ('power', 1, 'Su ONU se quedó sin corriente: se fue la luz, la desenchufaron o la reiniciaron.'),
                    'fiber': ('fiber', 1, 'La OLT dejó de ver la ONU sin aviso de apagado: posible fibra doblada, conector sucio o ONU trabada.'),
                    'network': ('network', 1, 'La OLT reinició el enlace con la ONU.')}.get(
                        cause, ('unknown', 1, 'La ONU se apagó o perdió la fibra; la OLT no dejó un motivo claro.'))
        if onu_users is not None and r['user'] not in onu_users:
            return 'session', 1, 'Se cerró la sesión. Este cliente no tiene ONU en la OLT, así que no se puede saber si fue luz, enlace o router.'
        return 'router', 1, 'La fibra siguió encendida: el router se reinició, se trabó o perdió la sesión.'

    for r in sessions:
        onu = next((o for o in reversed(onus.get(r['user'], [])) if id(o) not in used and
                    (-60 <= r['at'] - o['at'] <= 180 or (o['at'] <= r['at'] and (o['back_at'] is None or r['at'] <= o['back_at'] + 30)))), None)
        if onu:
            used.add(id(onu))
        if r['at'] < since or (user and r['user'] != user):
            continue
        cause, together, text = describe(r, onu)
        out.append({'user': r['user'], 'kind': 'pppoe', 'at': r['at'], 'back_at': r['back_at'], 'cause': cause, 'label': CAUSES[cause], 'together': together, 'text': text})
    for o in o_rows:
        if id(o) in used or o['at'] < since or (user and o['user'] != user):
            continue
        cause, together, text = describe(o, o)
        out.append({'user': o['user'], 'kind': 'onu', 'at': o['at'], 'back_at': o['back_at'], 'cause': cause, 'label': CAUSES[cause], 'together': together, 'text': text})
    out.sort(key=lambda x: -x['at'])
    return out


def last_causes(days, now=None, onu_users=None):
    """Causa de la última caída de cada cliente y cuántas hubo de cada causa, para la lista."""
    now = time.time() if now is None else now
    out = {}
    try:
        for d in explain_drops(_day_start(days - 1, now), onu_users=onu_users):
            c = out.setdefault(d['user'], {'last': {k: d[k] for k in ('at', 'back_at', 'cause', 'label', 'together', 'text')}, 'causes': {}})
            c['causes'][d['label']] = c['causes'].get(d['label'], 0) + 1
    except Exception:
        pass
    return out


def recent_drops(user, limit=20, now=None, onu_users=None):
    now = time.time() if now is None else now
    try:
        return explain_drops(now - 30 * 86400, user, onu_users)[:limit]
    except Exception:
        return []


def usage_totals(days, now=None):
    """Consumo de cada cliente en los últimos `days` días (hoy incluido): {usuario: [bajada, subida]} en bytes."""
    now = time.time() if now is None else now
    today = _day(now)
    since = _day(_day_start(days - 1, now) + 3600)
    out = {}
    try:
        with store.db() as con:
            setup(con)
            for u, d, up in con.execute('SELECT username,SUM(down_bytes),SUM(up_bytes) FROM client_usage WHERE day>=? AND day<? GROUP BY username', (since, today)):
                out[u] = [d or 0, up or 0]
    except Exception:
        pass
    with LOCK:
        if STATE['day'] == today:
            for u, v in STATE['today'].items():
                cur = out.setdefault(u, [0, 0])
                cur[0] += v[0]; cur[1] += v[1]
        for (u, d), v in STATE['pending'].items():
            if since <= d < today:
                cur = out.setdefault(u, [0, 0])
                cur[0] += v[0]; cur[1] += v[1]
    return out


def summary(usage_days, drop_days, now=None, onu_users=None):
    return {'usage_days': usage_days, 'drop_days': drop_days, 'usage': usage_totals(usage_days, now), 'drops': drop_counts(drop_days, now), 'causes': last_causes(drop_days, now, onu_users)}
