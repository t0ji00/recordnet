"""Alertas de la red.

Cada problema tiene una clave única (p. ej. «line_down:192.0.2.11»):
- Las alertas de estado se abren tras varias lecturas seguidas con el problema (anti-ruido) y se marcan
  resueltas solas cuando vuelve la normalidad, con su duración.
- Los eventos (reinicio de la RB, cambio de línea, caída masiva en un PON, tarea con error…) se registran
  una vez; si se repiten en poco tiempo se suman al mismo aviso.
- «Limpiar» oculta la alerta de la lista (pasa al historial); nunca se borra al momento.
"""
import json
import shutil
import threading
import time
from pathlib import Path

import plan_catalog as store

ROOT = Path(__file__).resolve().parent
CHECK_SECONDS = 30
EVENT_MERGE = 600          # s: un evento repetido dentro de este plazo suma al anterior
KEEP_CLEARED = 90 * 86400  # s: las limpiadas se guardan 90 días
SEVERITIES = ('critical', 'warning', 'info')
CATEGORIES = {
    'lines': 'Líneas de internet',
    'rb': 'RB principal',
    'olt': 'OLT y PON',
    'signal': 'Señal de ONUs',
    'clients': 'Clientes PPPoE',
    'system': 'Tareas, facturación y servidor',
}

PENDING = {}   # clave -> lecturas seguidas con el problema
MEMORY = {}    # valores anteriores para detectar cambios (uptime, línea activa, ONUs por PON…)


class AlertError(Exception):
    def __init__(self, message, status=400):
        super().__init__(message); self.status = status


def setup(con):
    con.executescript('''CREATE TABLE IF NOT EXISTS alerts(id INTEGER PRIMARY KEY AUTOINCREMENT,key TEXT NOT NULL,category TEXT NOT NULL,severity TEXT NOT NULL,title TEXT NOT NULL,detail TEXT NOT NULL DEFAULT '',event INTEGER NOT NULL DEFAULT 0,opened REAL NOT NULL,last_seen REAL NOT NULL,resolved REAL,cleared REAL,count INTEGER NOT NULL DEFAULT 1);
    CREATE INDEX IF NOT EXISTS alerts_key ON alerts(key,resolved);
    CREATE TABLE IF NOT EXISTS alert_settings(id INTEGER PRIMARY KEY CHECK(id=1),disabled TEXT NOT NULL DEFAULT '[]');''')


def settings():
    with store.db() as con:
        setup(con)
        r = con.execute('SELECT disabled FROM alert_settings WHERE id=1').fetchone()
    return {'disabled': json.loads(r['disabled']) if r else []}


def save_settings(body):
    disabled = body.get('disabled')
    if not isinstance(disabled, list) or any(x not in CATEGORIES for x in disabled):
        raise AlertError('Categorías no válidas.')
    with store.db() as con:
        setup(con)
        con.execute('INSERT INTO alert_settings(id,disabled) VALUES(1,?) ON CONFLICT(id) DO UPDATE SET disabled=excluded.disabled', (json.dumps(sorted(set(disabled))),))


# ---------------------------------------------------------------- registrar
def open_keys():
    with store.db() as con:
        setup(con)
        return {r['key'] for r in con.execute('SELECT key FROM alerts WHERE event=0 AND resolved IS NULL')}


def observe(key, active, category, severity, title, detail='', confirm=2, now=None, disabled=()):
    """Alerta de estado: `active` dice si el problema está presente en esta lectura."""
    now = now or time.time()
    with store.db() as con:
        setup(con)
        row = con.execute('SELECT id FROM alerts WHERE key=? AND event=0 AND resolved IS NULL', (key,)).fetchone()
        if not active:
            PENDING.pop(key, None)
            if row:
                con.execute('UPDATE alerts SET resolved=? WHERE id=?', (now, row['id']))
            return
        if row:
            con.execute('UPDATE alerts SET last_seen=?,detail=?,title=?,severity=? WHERE id=?', (now, detail, title, severity, row['id']))
            return
        PENDING[key] = PENDING.get(key, 0) + 1
        if PENDING[key] < confirm or category in disabled:
            return
        PENDING.pop(key, None)
        con.execute('INSERT INTO alerts(key,category,severity,title,detail,opened,last_seen) VALUES(?,?,?,?,?,?,?)', (key, category, severity, title, detail, now, now))


def event(key, category, severity, title, detail='', now=None, disabled=()):
    """Aviso puntual. Si el mismo se repite dentro de EVENT_MERGE y no se ha limpiado, suma al anterior."""
    if category in disabled:
        return
    now = now or time.time()
    with store.db() as con:
        setup(con)
        row = con.execute('SELECT id FROM alerts WHERE key=? AND event=1 AND cleared IS NULL AND last_seen>=? ORDER BY id DESC LIMIT 1', (key, now - EVENT_MERGE)).fetchone()
        if row:
            con.execute('UPDATE alerts SET last_seen=?,detail=?,count=count+1 WHERE id=?', (now, detail, row['id']))
        else:
            con.execute('INSERT INTO alerts(key,category,severity,title,detail,event,opened,last_seen,resolved) VALUES(?,?,?,?,?,1,?,?,?)', (key, category, severity, title, detail, now, now, now))


def clear(body, now=None):
    now = now or time.time()
    ids = body.get('ids')
    with store.db() as con:
        setup(con)
        if body.get('all') is True:
            n = con.execute('UPDATE alerts SET cleared=? WHERE cleared IS NULL', (now,)).rowcount
        elif body.get('resolved') is True:
            n = con.execute('UPDATE alerts SET cleared=? WHERE cleared IS NULL AND resolved IS NOT NULL', (now,)).rowcount
        elif isinstance(ids, list) and ids and len(ids) <= 1000 and all(type(i) is int for i in ids):
            n = con.execute(f'UPDATE alerts SET cleared=? WHERE cleared IS NULL AND id IN ({",".join("?" * len(ids))})', (now, *ids)).rowcount
        else:
            raise AlertError('Elige qué alertas limpiar.')
        con.execute('DELETE FROM alerts WHERE cleared IS NOT NULL AND cleared<?', (now - KEEP_CLEARED,))
    return n


def view(now=None):
    now = now or time.time()
    with store.db() as con:
        setup(con)
        current = [dict(r) for r in con.execute('SELECT * FROM alerts WHERE cleared IS NULL ORDER BY (resolved IS NULL) DESC, last_seen DESC LIMIT 500')]
        history = [dict(r) for r in con.execute('SELECT * FROM alerts WHERE cleared IS NOT NULL ORDER BY cleared DESC, last_seen DESC LIMIT 200')]
    active = [a for a in current if a['resolved'] is None]
    return {'alerts': current, 'history': history, 'now': now, 'settings': settings(), 'categories': CATEGORIES,
            'counts': {'active': len(active), 'critical': sum(a['severity'] == 'critical' for a in active),
                       'uncleared': len(current), 'resolved': len(current) - len(active)}}


# ---------------------------------------------------------------- detectores
def onu_clients(snapshot, devices=None):
    """ID de ONU -> [(nombre, usuario PPPoE)] a partir del snapshot (y del último enlace conocido)."""
    out = {}
    for c in (snapshot or {}).get('clients') or []:
        oid = (c.get('onu') or {}).get('id')
        if oid:
            out.setdefault(oid, []).append(((c.get('comment') or '').strip() or c['username'], c['username']))
    try:
        links = devices.load_links() if devices and hasattr(devices, 'load_links') else {}
    except Exception:
        links = {}
    for user, link in (links or {}).items():
        oid = (link or {}).get('onu')
        if oid and not any(u == user for _, u in out.get(oid, [])) and oid not in out:
            out.setdefault(oid, []).append((user, user))
    return out


def who(clients):
    """Texto corto con los clientes de una ONU: «Juan Pérez (jperez)»."""
    if not clients:
        return ''
    names = [n if n == u else f'{n} ({u})' for n, u in clients]
    return ', '.join(names[:3]) + (f' y {len(names) - 3} más' if len(names) > 3 else '')


def names_list(ids, by_onu, limit=12):
    items = [(who(by_onu.get(i)) or 'sin cliente') + f' [{i}]' for i in ids]
    return '; '.join(items[:limit]) + (f'; y {len(items) - limit} más' if len(items) > limit else '')


def check_lines(devices, now, off, snapshot=None):
    main = (devices.STATE.get('main') or {}).get('data') or {}
    lines = main.get('wan') or []
    users = {}
    for c in (snapshot or {}).get('clients') or []:
        lid = ((c.get('path') or {}).get('line') or {}).get('id')
        if lid and c.get('online'):
            users[lid] = users.get(lid, 0) + 1
    for line in lines:
        name, ping = line.get('name') or line['id'], (devices.LINE_PING.get(line['id']) or {}).get('internet') or {}
        fresh = ping and now - (ping.get('at') or 0) < 150
        reasons = []
        if not line.get('running', True):
            reasons.append(f"el puerto {line.get('interface') or line.get('port')} no tiene enlace")
        if not line.get('active', True):
            reasons.append(f"la ruta testigo {line['id']} está inactiva")
        if fresh and ping.get('loss') == 100:
            reasons.append(f"{line['id']} no responde (100 % de pérdida)")
        where = f"Puerto {line.get('port') or line.get('interface')} · testigo {line['id']}" + (f" · {users[line['id']]} clientes salían por esta línea" if users.get(line['id']) else '')
        observe(f"line_down:{line['id']}", bool(reasons), 'lines', 'critical', f'Línea caída: {name}',
                ('Se detectó: ' + '; '.join(reasons) + '. ' + where + '.') if reasons else '', confirm=2, now=now, disabled=off)
        loss, avg = ping.get('loss'), ping.get('avg')
        bad = bool(fresh and not reasons and ((loss is not None and 20 <= loss < 100) or (avg is not None and avg > 150)))
        observe(f"line_bad:{line['id']}", bad, 'lines', 'warning', f'Línea inestable: {name}',
                f'Pérdida {loss} %, latencia media {avg} ms hacia {line["id"]}. {where}.' if bad else '', confirm=3, now=now, disabled=off)
    names = {l['id']: l.get('name') or l['id'] for l in lines}
    for table, line_id in (main.get('table_line') or {}).items():
        prev = MEMORY.get(('table_line', table))
        MEMORY[('table_line', table)] = line_id
        if prev and prev != line_id:
            event(f'line_switch:{table}', 'lines', 'warning', f'Cambio de línea en la tabla {table}',
                  f'El tráfico pasó de {names.get(prev, prev)} a {names.get(line_id, line_id)}.', now=now, disabled=off)


def check_rb(devices, connected, now, off):
    entry = devices.STATE.get('main') or {}
    data = entry.get('data') or {}
    stale = not connected or bool(entry.get('error')) or now - (entry.get('updated_at') or 0) > 300
    observe('rb_unreachable', stale, 'rb', 'critical', 'RecordNet no puede leer la RB principal',
            entry.get('error') or ('RecordNet no está conectado a la RB.' if not connected else 'Los datos de la RB tienen más de 5 minutos.'),
            confirm=2, now=now, disabled=off)
    if stale or not data:
        return
    res = data.get('resource') or {}
    up = devices.duration_seconds(res.get('uptime') or '')
    prev = MEMORY.get('rb_uptime')
    MEMORY['rb_uptime'] = up
    if prev and up is not None and up + 120 < prev:
        event('rb_reboot', 'rb', 'critical', 'La RB principal se reinició', f'Lleva encendida {res.get("uptime")}.', now=now, disabled=off)
    try:
        cpu = int(res.get('cpu-load'))
    except (TypeError, ValueError):
        cpu = None
    observe('rb_cpu', cpu is not None and cpu >= 90, 'rb', 'warning', 'CPU de la RB muy alta', f'Uso de CPU: {cpu} %.', confirm=6, now=now, disabled=off)
    temps = [float(h['value']) for h in data.get('health') or [] if 'temperature' in str(h.get('name')) and str(h.get('value', '')).replace('.', '', 1).isdigit()]
    hot = max(temps) if temps else None
    observe('rb_temp', hot is not None and hot >= 70, 'rb', 'warning', 'Temperatura alta en la RB', f'{hot} °C.', confirm=3, now=now, disabled=off)
    role = {l.get('port'): 'línea ' + (l.get('name') or l['id']) for l in data.get('wan') or []}
    if (data.get('olt_uplink') or {}).get('rb_port'):
        role[data['olt_uplink']['rb_port']] = 'enlace con la OLT'
    watched = set(role)
    for i in data.get('interfaces') or []:
        if i.get('name') not in watched or i.get('link_downs') is None:
            continue
        prev = MEMORY.get(('link_downs', i['name']))
        MEMORY[('link_downs', i['name'])] = i['link_downs']
        if prev is not None and i['link_downs'] > prev:
            event(f"port_flap:{i['name']}", 'rb', 'warning', f"El puerto {i['name']} ({role.get(i['name'])}) perdió el enlace",
                  f"{i['link_downs'] - prev} caída(s) de enlace desde la lectura anterior{(' · ' + i['comment']) if i.get('comment') else ''}.", now=now, disabled=off)


def check_olt(devices, now, off, snapshot=None):
    entry = devices.STATE.get('olt') or {}
    if not entry.get('config') and not entry.get('data'):
        return
    stale = bool(entry.get('error')) or now - (entry.get('updated_at') or 0) > 300
    observe('olt_unreachable', stale, 'olt', 'critical', 'La OLT no responde', entry.get('error') or 'Los datos de la OLT tienen más de 5 minutos.', confirm=2, now=now, disabled=off)
    data = entry.get('data') or {}
    if stale or not data:
        return
    by_onu = onu_clients(snapshot, devices)
    onus = data.get('onus') or []
    for pon in data.get('pons') or []:
        key = ('pon_online', pon['pon'])
        prev = MEMORY.get(key)
        now_on = {o['id'] for o in onus if o.get('pon') == pon['pon'] and o.get('online')}
        MEMORY[key] = now_on
        drop = len(prev - now_on) if prev is not None else 0
        if prev and drop >= max(5, round(0.3 * pon['total'])):
            gone = sorted(prev - now_on, key=lambda x: int(x.rsplit(':', 1)[-1]) if x.rsplit(':', 1)[-1].isdigit() else 0)
            event(f"pon_drop:{pon['pon']}", 'olt', 'critical', f"Caída masiva en el PON 0/{pon['pon']}: {drop} ONUs",
                  f"Se apagaron {drop} ONUs a la vez (de {len(prev)} a {len(now_on)} en línea). Posible corte de fibra o de energía. Afectados: {names_list(gone, by_onu)}.", now=now, disabled=off)
        affected = sum(1 for o in onus if o.get('pon') == pon['pon'] and by_onu.get(o['id']))
        observe(f"pon_down:{pon['pon']}", pon['total'] >= 3 and pon['online'] == 0, 'olt', 'critical', f"PON 0/{pon['pon']} sin ONUs en línea",
                f"Las {pon['total']} ONUs del PON están apagadas ({affected} con cliente enlazado).", confirm=2, now=now, disabled=off)
    opened = open_keys()
    for onu in data.get('onus') or []:
        key, rx = f"onu_signal:{onu['id']}", onu.get('rx_power')
        limit = -26.5 if key in opened else -27.0   # histéresis: no abrir y cerrar por una décima
        bad = bool(onu.get('online') and rx is not None and rx < limit)
        if bad or key in PENDING or key in opened:
            cl = by_onu.get(onu['id'])
            title = f"Señal mala: {who(cl)} · ONU {onu['id']}" if cl else f"Señal mala: ONU {onu['id']} (sin cliente enlazado)"
            detail = (f"Cliente: {who(cl)}. " if cl else '') + f"ONU {onu['id']} en el PON 0/{onu.get('pon', '?')} · MAC {onu.get('mac') or '—'} · recibe {rx} dBm (mínimo recomendado −27 dBm)."
            observe(key, bad, 'signal', 'warning', title, detail, confirm=3, now=now, disabled=off)


def check_clients(snapshot, now, off):
    clients = (snapshot or {}).get('clients')
    if not clients:
        return
    online = sum(1 for c in clients if c.get('online'))
    hist = [(t, n) for t, n in MEMORY.get('pppoe', []) if now - t <= 300] + [(now, online)]
    MEMORY['pppoe'] = hist
    peak = max(n for _, n in hist)
    if peak >= 20 and peak - online >= 10 and online <= 0.8 * peak:
        event('pppoe_drop', 'clients', 'critical', 'Bajaron de golpe las sesiones PPPoE',
              f'De {peak} a {online} clientes conectados en menos de 5 minutos.', now=now, disabled=off)
        MEMORY['pppoe'] = [(now, online)]


def check_system(billing_error, now, off):
    with store.db() as con:
        try:
            runs = con.execute("SELECT r.id,r.status,r.summary,t.name FROM scheduled_runs r LEFT JOIN scheduled_tasks t ON t.id=r.task_id WHERE r.id>? AND r.finished IS NOT NULL ORDER BY r.id", (MEMORY.get('last_run', -1),)).fetchall()
        except Exception:
            runs = []
    if MEMORY.get('last_run') is None:   # al arrancar no se avisa de lo ya ocurrido
        MEMORY['last_run'] = max((r['id'] for r in runs), default=0)
        runs = []
    for r in runs:
        MEMORY['last_run'] = r['id']
        if r['status'] in ('error', 'partial'):
            event(f"task_error:{r['id']}", 'system', 'warning', f"Tarea con {'error' if r['status'] == 'error' else 'resultado parcial'}: {r['name'] or 'tarea eliminada'}",
                  r['summary'] or '', now=now, disabled=off)
    observe('billing_error', bool(billing_error), 'system', 'warning', 'Error en la facturación automática', str(billing_error or '')[:300], confirm=2, now=now, disabled=off)
    try:
        du = shutil.disk_usage(ROOT)
        low = du.free < 2 * 1024**3 or du.free / du.total < 0.08
        observe('disk_low', low, 'system', 'warning', 'Poco espacio en el disco del servidor',
                f'Quedan {du.free / 1024**3:.1f} GB libres ({du.free / du.total:.0%}).', confirm=1, now=now, disabled=off)
    except OSError:
        pass


def check_all(ctx, now=None):
    now = now or time.time()
    off = set(settings()['disabled'])
    devices = ctx['devices']
    snap = ctx['snapshot']()
    for step in (lambda: check_lines(devices, now, off, snap),
                 lambda: check_rb(devices, ctx['connected'](), now, off),
                 lambda: check_olt(devices, now, off, snap),
                 lambda: check_clients(snap, now, off),
                 lambda: check_system(ctx['billing_error'](), now, off)):
        try:
            step()
        except Exception:
            pass   # un detector con fallo no detiene a los demás


def start(ctx):
    def loop():
        time.sleep(45)   # deja que los equipos hagan su primera lectura
        while True:
            check_all(ctx)
            time.sleep(CHECK_SECONDS)
    threading.Thread(target=loop, daemon=True, name='recordnet-alerts').start()
