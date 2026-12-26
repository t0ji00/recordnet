"""Cortes por falta de pago, sin facturas: Pago, Prórroga, Suspender/Reactivar y corte automático.

Cómo funciona en la RB: un cliente suspendido tiene sus IP en la lista `morosos`; las reglas
«RecordNet Morosos - sin internet» le cortan la salida a internet sin tocar su PPPoE (la sesión sigue arriba y
el equipo no se queda reintentando). Su tráfico web (puerto 80) se redirige a la página de aviso.
Las entradas que crea RecordNet llevan el comentario «RecordNet corte: <usuario>». Si el cliente tiene IP
dinámica y reconecta con otra IP, el sincronizador mueve la entrada a la IP nueva en menos de 1 minuto.

Ciclo de cada cliente (según su día de pago D, que sale de su zona): vence el día D; si no ha pagado,
se suspende el día D+6 a las 6:00 a. m. (zona 15 → día 21; zona 30 → día 6 del mes siguiente). Una prórroga añade los días elegidos
(por defecto 5: zona 15 → 26; zona 30 → 11). El corte es a las 6:00 a. m. Los ciclos que vencieron antes de activar el corte automático no cuentan.
"""
import calendar
import json
import threading
import time
from datetime import date, datetime, time as dtime, timedelta
from zoneinfo import ZoneInfo

import line_assign
import plan_catalog as store

LIST = 'morosos'
COMMENT = 'RecordNet corte: '
TZ = ZoneInfo('America/Santo_Domingo')
SYNC_SECONDS = 60
MAX_CLIENTS = 300
DEFAULT_ACCOUNTS = [{'bank': 'BHD', 'number': '0000000001'}, {'bank': 'BANRESERVAS', 'number': '0000000002'},
                    {'bank': 'POPULAR', 'number': '0000000003'}]
MAX_EXTENSION_DAYS = 60
DEFAULTS = {'auto_enabled': False, 'start_date': None, 'cut_days': 6, 'cut_hour': 6, 'extension_days': 5, 'imported': False, 'schema': 3,
            'notice_accounts': DEFAULT_ACCOUNTS,
            'notice_title': 'Servicio suspendido',
            'notice_text': 'Tu servicio de internet está suspendido por falta de pago. Realiza tu pago y comunícate con nosotros para reactivarlo de inmediato.',
            'notice_phone': '', 'company_name': 'RecordNet'}
REASONS = {'manual': 'Suspendido a mano', 'auto': 'Corte automático por falta de pago', 'importado': 'Ya estaba en morosos'}


class CutError(Exception):
    def __init__(self, message, status=400):
        super().__init__(message); self.status = status


def today():
    return datetime.now(TZ).date()


def setup(con):
    con.executescript('''CREATE TABLE IF NOT EXISTS cut_settings(id INTEGER PRIMARY KEY CHECK(id=1), payload TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS cut_payments(username TEXT NOT NULL, cycle TEXT NOT NULL, paid_at REAL NOT NULL, PRIMARY KEY(username, cycle));
    CREATE TABLE IF NOT EXISTS cut_extensions(username TEXT NOT NULL, cycle TEXT NOT NULL, until TEXT NOT NULL, created REAL NOT NULL, PRIMARY KEY(username, cycle));
    CREATE TABLE IF NOT EXISTS cut_suspensions(username TEXT PRIMARY KEY, since REAL NOT NULL, reason TEXT NOT NULL, cycle TEXT);
    CREATE TABLE IF NOT EXISTS cut_log(id INTEGER PRIMARY KEY AUTOINCREMENT, at REAL NOT NULL, username TEXT NOT NULL, action TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '');''')
    con.execute('INSERT OR IGNORE INTO cut_settings VALUES(1, ?)', (json.dumps(DEFAULTS),))


def settings():
    with store.db() as con:
        setup(con)
        stored = json.loads(con.execute('SELECT payload FROM cut_settings WHERE id=1').fetchone()[0])
        cfg = {**DEFAULTS, **stored}
        if stored.get('schema', 1) < 3:
            # Diciembre 2026: se corta 6 días después del día de pago (15 -> 21, 30 -> 6) a las 6:00 a. m.
            cfg.update(cut_days=6, cut_hour=6, schema=3)
            if not stored.get('notice_accounts'):
                cfg['notice_accounts'] = DEFAULT_ACCOUNTS
            con.execute('UPDATE cut_settings SET payload=? WHERE id=1', (json.dumps(cfg),))
        return cfg


def _now():
    """Ahora en Santo Domingo; si la fecha está fijada (pruebas), el mediodía de ese día."""
    now = datetime.now(TZ)
    return now if now.date() == today() else datetime.combine(today(), dtime(12), TZ)


def cut_moment(day, cfg):
    """Momento exacto del corte para una fecha de corte (a la hora configurada, hora de Santo Domingo)."""
    return datetime.combine(day, dtime(int(cfg.get('cut_hour', 0))), TZ)


def _store_settings(cfg):
    with store.db() as con:
        setup(con)
        con.execute('UPDATE cut_settings SET payload=? WHERE id=1', (json.dumps(cfg),))


def save_settings(body):
    cfg = settings()
    if 'auto_enabled' in body:
        if type(body['auto_enabled']) is not bool:
            raise CutError('Valor no válido para el corte automático.')
        if body['auto_enabled'] and not cfg['auto_enabled']:
            # Solo cuentan los ciclos que venzan desde hoy: nadie se corta por meses anteriores sin registrar.
            cfg['start_date'] = today().isoformat()
        cfg['auto_enabled'] = body['auto_enabled']
    if 'extension_days' in body:
        cfg['extension_days'] = clean_days(body['extension_days'])
    if 'notice_accounts' in body:
        cfg['notice_accounts'] = clean_accounts(body['notice_accounts'])
    for key, limit in (('notice_title', 80), ('notice_text', 600), ('notice_phone', 40), ('company_name', 60)):
        if key in body:
            value = body[key]
            if not isinstance(value, str) or len(value.strip()) > limit or any(ord(ch) < 32 and ch != '\n' for ch in value):
                raise CutError('Revisa el texto de la página de aviso.')
            cfg[key] = value.strip()
    _store_settings(cfg)
    return cfg


def clean_days(value):
    if type(value) is not int or not 1 <= value <= MAX_EXTENSION_DAYS:
        raise CutError(f'Los días de prórroga van de 1 a {MAX_EXTENSION_DAYS}.')
    return value


def clean_accounts(value):
    """Cuentas para la página de aviso: [{'bank': 'BHD', 'number': '123'}], máximo 6."""
    if not isinstance(value, list) or len(value) > 6:
        raise CutError('Máximo 6 cuentas de banco.')
    out = []
    for item in value:
        if not isinstance(item, dict):
            raise CutError('Revisa las cuentas de banco.')
        bank, number = str(item.get('bank', '')).strip(), str(item.get('number', '')).strip()
        if not bank and not number:
            continue
        if not bank or not number or len(bank) > 40 or len(number) > 40 or any(ord(ch) < 32 for ch in bank + number):
            raise CutError('Cada cuenta necesita el banco y el número.')
        out.append({'bank': bank, 'number': number})
    return out


def log(con, username, action, detail=''):
    con.execute('INSERT INTO cut_log(at, username, action, detail) VALUES(?,?,?,?)', (time.time(), username, action, detail))


# ---------------------------------------------------------------- fechas del ciclo
def due_in(year, month, day):
    return date(year, month, min(day, calendar.monthrange(year, month)[1]))


def shift(year, month, delta):
    m = year * 12 + month - 1 + delta
    return m // 12, m % 12 + 1


def current_cycle(day, ref):
    d = due_in(ref.year, ref.month, day)
    if d > ref:
        y, m = shift(ref.year, ref.month, -1)
        d = due_in(y, m, day)
    return d


def next_cycle(cycle, day):
    y, m = shift(cycle.year, cycle.month, 1)
    return due_in(y, m, day)


def enrollments(host):
    """usuario -> (día de pago, zona). Día 0 = sin día de cobro (nunca se corta automáticamente)."""
    with store.db() as con:
        rows = con.execute('SELECT username, due_day, zone FROM billing_enrollments WHERE host=?', (host,)).fetchall() \
            if con.execute("SELECT 1 FROM sqlite_master WHERE name='billing_enrollments'").fetchone() else []
    return {r['username']: (int(r['due_day'] or 0), r['zone']) for r in rows}


def status_for(username, day, cfg, paid, extensions, suspension, ref, now=None):
    out = {'due_day': day, 'suspended': bool(suspension), 'reason': suspension['reason'] if suspension else None,
           'reason_label': REASONS.get(suspension['reason']) if suspension else None,
           'since': suspension['since'] if suspension else None}
    if not day:
        return {**out, 'state': 'sin_dia'}
    cycle = current_cycle(day, ref)
    start = date.fromisoformat(cfg['start_date']) if cfg.get('start_date') else None
    counts = start is not None and cycle >= start
    is_paid = (username, cycle.isoformat()) in paid
    cut_on = cycle + timedelta(days=cfg['cut_days'])
    ext = extensions.get((username, cycle.isoformat()))
    suspend_on = date.fromisoformat(ext) if ext else cut_on
    nxt = next_cycle(cycle, day)
    out.update(cycle=cycle.isoformat(), next_cycle=nxt.isoformat(), suspend_on=suspend_on.isoformat(), extended=bool(ext),
               paid=is_paid, paid_next=(username, nxt.isoformat()) in paid,
               extension_until=(cut_on + timedelta(days=cfg['extension_days'])).isoformat())
    # Ciclo al que se aplica una prórroga nueva: el actual si está por cobrar; si ya está saldado, el siguiente.
    settled = is_paid or not counts
    target = nxt if settled else cycle
    t_ext = extensions.get((username, target.isoformat()))
    out.update(ext_cycle=target.isoformat(), ext_until=t_ext or (target + timedelta(days=cfg['cut_days'] + cfg['extension_days'])).isoformat(),
               ext_set=bool(t_ext), next_suspend_on=extensions.get((username, nxt.isoformat())) or (nxt + timedelta(days=cfg['cut_days'])).isoformat())
    if is_paid:
        state = 'pagado'
    elif not counts:
        state = 'sin_registro'   # ciclo anterior a la activación del corte automático
    elif (now or datetime.combine(ref, dtime(23, 59), TZ)) >= cut_moment(suspend_on, cfg):
        state = 'vencido'
    else:
        state = 'pendiente'
    return {**out, 'state': state}


def _tables():
    with store.db() as con:
        setup(con)
        paid = {(r['username'], r['cycle']) for r in con.execute('SELECT username, cycle FROM cut_payments')}
        ext = {(r['username'], r['cycle']): r['until'] for r in con.execute('SELECT username, cycle, until FROM cut_extensions')}
        susp = {r['username']: dict(r) for r in con.execute('SELECT * FROM cut_suspensions')}
    return paid, ext, susp


def statuses(snapshot, ref=None):
    now = None
    if not ref:
        ref, now = today(), datetime.now(TZ)
        if now.date() != ref:      # fecha fijada (pruebas): se evalúa al final de ese día
            now = None
    cfg = settings()
    paid, ext, susp = _tables()
    enr = enrollments((snapshot or {}).get('host', ''))
    out = {}
    for c in (snapshot or {}).get('clients', []):
        if c.get('source') != 'PPP Secrets':
            continue
        u = c['username']
        day, zone = enr.get(u, (0, ''))
        out[u] = {**status_for(u, day, cfg, paid, ext, susp.get(u), ref, now), 'zone': zone}
    return out


def view(snapshot):
    cfg = settings()
    with store.db() as con:
        setup(con)
        entries = [dict(r) for r in con.execute('SELECT * FROM cut_log ORDER BY id DESC LIMIT 200')]
    st = statuses(snapshot)
    count = lambda s: sum(1 for v in st.values() if v['state'] == s)
    return {'settings': cfg, 'today': today().isoformat(), 'clients': st, 'log': entries,
            'summary': {'suspended': sum(v['suspended'] for v in st.values()), 'overdue': count('vencido'),
                        'pending': count('pendiente'), 'paid': count('pagado'), 'no_day': count('sin_dia')}}


# ---------------------------------------------------------------- RB: lista morosos
def plan(username, ips, suspended, entries):
    """Operaciones en `morosos` para dejar al cliente suspendido (sus IP en la lista) o libre."""
    tag, ops, keep = COMMENT + username, [], set()
    for e in entries:
        if e.get('list') != LIST or str(e.get('dynamic')).lower() == 'true':
            continue
        addr, mine = line_assign.valid_ip(e.get('address')), e.get('comment') == tag
        if addr not in ips and not mine:
            continue
        if suspended and addr in ips and str(e.get('disabled')).lower() != 'true':
            keep.add(addr)
            continue
        ops.append(('delete', e['.id']))
    if suspended:
        for ip in ips:
            if ip not in keep:
                ops.append(('add', {'list': LIST, 'address': ip, 'comment': tag}))
    return ops


def _entries(ctx):
    return ctx['get']('ip/firewall/address-list', ['.id', 'list', 'address', 'comment', 'dynamic', 'disabled'])


def _run(ctx, ops):
    for kind, arg in ops:
        if kind == 'delete':
            ctx['mutate']('DELETE', 'ip/firewall/address-list/' + arg, None)
        else:
            ctx['mutate']('PUT', 'ip/firewall/address-list', arg)


def _clients(ctx, usernames):
    if not isinstance(usernames, list) or not usernames or len(usernames) > MAX_CLIENTS or any(not isinstance(u, str) for u in usernames):
        raise CutError(f'Elige entre 1 y {MAX_CLIENTS} clientes.')
    clients = {c['username']: c for c in (ctx['snapshot']() or {}).get('clients', []) if c.get('source') == 'PPP Secrets'}
    missing = [u for u in usernames if u not in clients]
    if missing:
        raise CutError('No encontré estos clientes: ' + ', '.join(missing[:5]), 404)
    return clients


def set_suspended(usernames, suspended, ctx, reason='manual', cycle=None):
    clients = _clients(ctx, usernames)
    entries = _entries(ctx) if ctx.get('connected', lambda: True)() else None
    results = []
    with store.db() as con:
        setup(con)
        for u in dict.fromkeys(usernames):
            ips, _ = line_assign.client_ips(clients[u])
            if suspended:
                con.execute('INSERT INTO cut_suspensions(username, since, reason, cycle) VALUES(?,?,?,?) ON CONFLICT(username) DO UPDATE SET reason=excluded.reason, cycle=excluded.cycle',
                            (u, time.time(), reason, cycle))
            else:
                con.execute('DELETE FROM cut_suspensions WHERE username=?', (u,))
            log(con, u, 'suspender' if suspended else 'reactivar', REASONS.get(reason, reason) if suspended else reason)
            changes = 0
            if entries is not None:
                ops = plan(u, ips, suspended, entries)
                _run(ctx, ops)
                changes = len(ops)
            results.append({'username': u, 'ips': ips, 'changes': changes, 'pending': suspended and not ips})
    return results


def pay(username, ctx, undo=False):
    st = statuses(ctx['snapshot']()).get(username)
    if not st:
        raise CutError('No encontré ese cliente.', 404)
    if st['state'] == 'sin_dia':
        raise CutError('Este cliente no tiene día de pago. Asígnale una zona con día de pago primero.')
    with store.db() as con:
        setup(con)
        if undo:
            paid = sorted(r['cycle'] for r in con.execute('SELECT cycle FROM cut_payments WHERE username=?', (username,)))
            if not paid:
                raise CutError('Este cliente no tiene pagos registrados.')
            cycle = paid[-1]
            con.execute('DELETE FROM cut_payments WHERE username=? AND cycle=?', (username, cycle))
            log(con, username, 'pago deshecho', cycle)
        else:
            # Si el ciclo actual ya está pagado (o es anterior a la activación), el pago adelanta el siguiente.
            cycle = st['next_cycle'] if st['state'] in ('pagado', 'sin_registro') else st['cycle']
            paid = {r['cycle'] for r in con.execute('SELECT cycle FROM cut_payments WHERE username=?', (username,))}
            for _ in range(24):
                if cycle not in paid:
                    break
                cycle = next_cycle(date.fromisoformat(cycle), st['due_day']).isoformat()
            con.execute('INSERT OR IGNORE INTO cut_payments(username, cycle, paid_at) VALUES(?,?,?)', (username, cycle, time.time()))
            log(con, username, 'pago', cycle)
    reactivated = False
    if not undo and st['suspended']:
        set_suspended([username], False, ctx, reason='pago registrado')
        reactivated = True
    return {'cycle': cycle, 'reactivated': reactivated, 'status': statuses(ctx['snapshot']()).get(username)}


def extend(username, ctx, undo=False, days=None):
    st = statuses(ctx['snapshot']()).get(username)
    if not st:
        raise CutError('No encontré ese cliente.', 404)
    if st['state'] == 'sin_dia':
        raise CutError('Este cliente no tiene día de pago.')
    until, cfg = None, settings()
    if not undo:
        days = cfg['extension_days'] if days is None else clean_days(days)
        until = (date.fromisoformat(st['ext_cycle']) + timedelta(days=cfg['cut_days'] + days)).isoformat()
    with store.db() as con:
        setup(con)
        if undo:
            con.execute('DELETE FROM cut_extensions WHERE username=? AND cycle=?', (username, st['ext_cycle']))
            log(con, username, 'prórroga quitada', st['ext_cycle'])
        else:
            con.execute('INSERT INTO cut_extensions(username, cycle, until, created) VALUES(?,?,?,?) ON CONFLICT(username, cycle) DO UPDATE SET until=excluded.until',
                        (username, st['ext_cycle'], until, time.time()))
            log(con, username, 'prórroga', f'{days} día{"" if days == 1 else "s"} · hasta {until}')
    reactivated = False
    if not undo and st['suspended'] and st['reason'] == 'auto' and _now() < cut_moment(date.fromisoformat(until), cfg):
        set_suspended([username], False, ctx, reason='prórroga')
        reactivated = True
    return {'until': until or st['ext_until'], 'reactivated': reactivated, 'status': statuses(ctx['snapshot']()).get(username)}


def import_existing(ctx, entries):
    """Una vez: los clientes cuya IP ya estaba en `morosos` quedan registrados como suspendidos."""
    snap = ctx['snapshot']() or {}
    by_ip = {}
    for c in snap.get('clients', []):
        if c.get('source') == 'PPP Secrets':
            for ip in line_assign.client_ips(c)[0]:
                by_ip[ip] = c['username']
    found = set()
    for e in entries:
        if e.get('list') == LIST and str(e.get('disabled')).lower() != 'true':
            u = by_ip.get(line_assign.valid_ip(e.get('address')))
            if u:
                found.add(u)
    with store.db() as con:
        setup(con)
        for u in found:
            if not con.execute('SELECT 1 FROM cut_suspensions WHERE username=?', (u,)).fetchone():
                con.execute('INSERT INTO cut_suspensions(username, since, reason, cycle) VALUES(?,?,?,NULL)', (u, time.time(), 'importado'))
                log(con, u, 'suspender', REASONS['importado'])
    return found


def sync(ctx, ref=None):
    """Corte automático (si está activo) y mantener la lista morosos al día con las IP actuales."""
    snap = ctx['snapshot']()
    if not snap or not snap.get('clients'):
        return {'cut': [], 'restored': [], 'fixed': 0}
    cfg = settings()
    entries = _entries(ctx)
    if not cfg.get('imported'):
        import_existing(ctx, entries)
        cfg['imported'] = True
        _store_settings(cfg)
    st = statuses(snap, ref)
    cut, restored = [], []
    if cfg['auto_enabled']:
        cut = [u for u, s in st.items() if s['state'] == 'vencido' and not s['suspended']]
        restored = [u for u, s in st.items() if s['suspended'] and s['reason'] == 'auto' and s['state'] in ('pagado', 'pendiente', 'sin_dia')]
        if cut:
            for u in cut:
                set_suspended([u], True, ctx, reason='auto', cycle=st[u]['cycle'])
        if restored:
            set_suspended(restored, False, ctx, reason='al día')
        if cut or restored:
            entries = _entries(ctx)
    _, _, susp = _tables()
    clients = {c['username']: c for c in snap['clients'] if c.get('source') == 'PPP Secrets'}
    fixed = 0
    for u in susp:
        c = clients.get(u)
        if not c:
            continue
        ips, _ = line_assign.client_ips(c)
        if not ips:
            continue
        ops = plan(u, ips, True, entries)
        _run(ctx, ops)
        fixed += bool(ops)
    return {'cut': cut, 'restored': restored, 'fixed': fixed}


def start(ctx):
    def loop():
        time.sleep(120)
        while True:
            try:
                if ctx.get('connected', lambda: True)():
                    sync(ctx)
            except Exception:
                pass
            time.sleep(SYNC_SECONDS)
    threading.Thread(target=loop, daemon=True, name='recordnet-cortes').start()


def client_by_ip(snapshot, ip):
    for c in (snapshot or {}).get('clients', []):
        if ip in line_assign.client_ips(c)[0]:
            return c
    return None
