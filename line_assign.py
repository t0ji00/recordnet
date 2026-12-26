"""Línea de salida de cada cliente (Dedicado, Claro blanca, Claro negra…).

Cómo lo decide la RB: en mangle (prerouting) cada regla `mark-routing src-address-list=<LISTA>` manda a la
tabla de ruteo <LISTA>; un cliente cuya IP no está en ninguna de esas listas sale por la tabla `main`.
Cambiar de línea = quitar la IP del cliente de las listas de línea y, si no es la principal, añadirla a otra.

RecordNet guarda la elección por usuario. Si el cliente tiene IP dinámica y se reconecta con otra IP, el
sincronizador vuelve a poner la IP nueva en la lista elegida (y quita la vieja). Las entradas que crea llevan
el comentario «RecordNet línea: <usuario>».
"""
import ipaddress
import threading
import time

import plan_catalog as store

COMMENT = 'RecordNet línea: '
SYNC_SECONDS = 60
MAX_CLIENTS = 200


class LineError(Exception):
    def __init__(self, message, status=400):
        super().__init__(message); self.status = status


def setup(con):
    con.execute('CREATE TABLE IF NOT EXISTS client_lines(username TEXT PRIMARY KEY, list TEXT NOT NULL, updated REAL NOT NULL)')


def assignments():
    with store.db() as con:
        setup(con)
        return {r['username']: r['list'] for r in con.execute('SELECT username,list FROM client_lines')}


def save_assignment(username, lst, now=None):
    with store.db() as con:
        setup(con)
        if lst:
            con.execute('INSERT INTO client_lines(username,list,updated) VALUES(?,?,?) ON CONFLICT(username) DO UPDATE SET list=excluded.list,updated=excluded.updated', (username, lst, now or time.time()))
        else:
            con.execute('DELETE FROM client_lines WHERE username=?', (username,))


# ---------------------------------------------------------------- opciones (qué líneas se pueden elegir)
def mark_lists(get):
    """Lista de direcciones -> tabla de ruteo, según las reglas mark-routing activas."""
    out = {}
    for m in get('ip/firewall/mangle', ['action', 'chain', 'src-address-list', 'new-routing-mark', 'disabled']):
        if m.get('action') == 'mark-routing' and m.get('src-address-list') and m.get('new-routing-mark') and str(m.get('disabled')).lower() != 'true':
            out.setdefault(m['src-address-list'], m['new-routing-mark'])
    return out


def table_order(get):
    """Tabla -> testigos de sus rutas por defecto, de menor a mayor distancia (la primera es la preferida)."""
    rows = [r for r in get('ip/route', ['dst-address', 'gateway', 'routing-table', 'distance', 'disabled'])
            if r.get('dst-address') == '0.0.0.0/0' and str(r.get('disabled')).lower() != 'true']
    out = {}
    for r in sorted(rows, key=lambda x: int(x.get('distance') or 1)):
        out.setdefault(r.get('routing-table') or 'main', [])
        if r.get('gateway') not in out[r.get('routing-table') or 'main']:
            out[r.get('routing-table') or 'main'].append(r.get('gateway'))
    return out


def options(lines, table_line, marks, order):
    """Opciones para el panel: la principal (sin lista) y una por cada lista de línea con tabla propia."""
    by_id = {l['id']: l for l in lines}
    name = lambda i: (by_id.get(i) or {}).get('name') or i
    raw = [('main', None, 'main')] + [(lst, lst, tbl) for lst, tbl in sorted(marks.items())]
    out = []
    for key, lst, tbl in raw:
        gws = [g for g in order.get(tbl, []) if g in by_id]
        if not gws:
            continue
        preferred, now = gws[0], table_line.get(tbl)
        out.append({'key': key, 'list': lst, 'table': tbl, 'line_id': preferred, 'name': name(preferred),
                    'line_active': bool((by_id.get(preferred) or {}).get('active')), 'current_line_id': now,
                    'current_name': name(now) if now else None, 'fallback': [name(g) for g in gws[1:]], 'default': key == 'main'})
    return out


# ---------------------------------------------------------------- qué hay que tocar en la RB
def valid_ip(value):
    try:
        return str(ipaddress.IPv4Address(str(value).strip().split('/')[0]))
    except ValueError:
        return None


def client_ips(client):
    """IP fija de la cuenta si la tiene; si no, las IP de las sesiones activas."""
    static = valid_ip((client.get('account') or {}).get('remote-address', ''))
    if static:
        return [static], True
    ips = [valid_ip(a) for a in str(client.get('address') or '').split(',')]
    return [i for i in ips if i], False


def plan(username, ips, target, lists, entries):
    """Operaciones para dejar al cliente solo en `target` (None = línea principal)."""
    tag, ops = COMMENT + username, []
    keep = set()
    for e in entries:
        if e.get('list') not in lists or str(e.get('dynamic')).lower() == 'true':
            continue
        addr, mine = valid_ip(e.get('address')), e.get('comment') == tag
        if addr not in ips and not mine:
            continue
        if e.get('list') == target and addr in ips and str(e.get('disabled')).lower() != 'true':
            keep.add(addr)
            continue
        ops.append(('delete', e['.id']))
    if target:
        for ip in ips:
            if ip not in keep:
                ops.append(('add', {'list': target, 'address': ip, 'comment': tag}))
    return ops


def apply(usernames, option, ctx):
    """ctx: devices, snapshot(), get(path, fields), mutate(method, path, body)."""
    if not isinstance(usernames, list) or not usernames or len(usernames) > MAX_CLIENTS or any(not isinstance(u, str) for u in usernames):
        raise LineError(f'Elige entre 1 y {MAX_CLIENTS} clientes.')
    main = (ctx['devices'].STATE.get('main') or {}).get('data') or {}
    opts = {o['key']: o for o in main.get('line_options') or []}
    if option not in opts:
        raise LineError('Esa línea no existe en la RB.')
    target = opts[option]['list']
    lists = {o['list'] for o in opts.values() if o['list']}
    clients = {c['username']: c for c in (ctx['snapshot']() or {}).get('clients', [])}
    missing = [u for u in usernames if u not in clients]
    if missing:
        raise LineError('No encontré estos clientes: ' + ', '.join(missing[:5]), 404)
    entries = ctx['get']('ip/firewall/address-list', ['.id', 'list', 'address', 'comment', 'dynamic', 'disabled'])
    ip_table = main.setdefault('_ip_table', {})
    results = []
    for u in dict.fromkeys(usernames):
        ips, static = client_ips(clients[u])
        ops = plan(u, ips, target, lists, entries)
        for kind, arg in ops:
            if kind == 'delete':
                ctx['mutate']('DELETE', 'ip/firewall/address-list/' + arg, None)
            else:
                ctx['mutate']('PUT', 'ip/firewall/address-list', arg)
        save_assignment(u, target)
        for ip in ips:
            if target:
                ip_table[ip] = opts[option]['table']
            else:
                ip_table.pop(ip, None)
        results.append({'username': u, 'ips': ips, 'static': static, 'changes': len(ops),
                        'pending': not ips})
    return {'option': option, 'name': opts[option]['name'], 'results': results}


def sync(ctx):
    """Vuelve a aplicar las elecciones guardadas (IP dinámica que cambió, entrada borrada a mano...)."""
    saved = assignments()
    if not saved:
        return 0
    main = (ctx['devices'].STATE.get('main') or {}).get('data') or {}
    opts = {o['list']: o for o in main.get('line_options') or [] if o['list']}
    clients = {c['username']: c for c in (ctx['snapshot']() or {}).get('clients', [])}
    if not opts or not clients:
        return 0
    entries = ctx['get']('ip/firewall/address-list', ['.id', 'list', 'address', 'comment', 'dynamic', 'disabled'])
    fixed = 0
    for u, lst in saved.items():
        c = clients.get(u)
        if lst not in opts or not c:
            continue
        ips, _ = client_ips(c)
        if not ips:
            continue
        ops = plan(u, ips, lst, set(opts), entries)
        for kind, arg in ops:
            if kind == 'delete':
                ctx['mutate']('DELETE', 'ip/firewall/address-list/' + arg, None)
            else:
                ctx['mutate']('PUT', 'ip/firewall/address-list', arg)
        fixed += bool(ops)
    return fixed


def start(ctx):
    def loop():
        time.sleep(90)
        while True:
            try:
                sync(ctx)
            except Exception:
                pass
            time.sleep(SYNC_SECONDS)
    threading.Thread(target=loop, daemon=True, name='recordnet-lines').start()
