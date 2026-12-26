"""Accesos a la RB desde RecordNet: usuarios de la RB (WinBox/API) y peers de la VPN WireGuard.

Las claves privadas de la VPN NUNCA pasan por aquí: el navegador genera el par de claves y solo envía la pública.
Contraseñas: se envían a la RB y no se guardan ni se devuelven.
"""
import base64
import ipaddress
import re

WG_INTERFACE = 'wg-recordnet'
VPN_NET = ipaddress.ip_network('10.8.0.0/24')
RB_VPN_IP = '10.8.0.1'
PROTECTED_USER = 'recordnet-api'          # la cuenta con la que RecordNet entra a la RB
PROTECTED_PEER = 'servidor-recordnet'        # la VPN del propio servidor de RecordNet
RDP_LIST = 'escritorio-remoto'
ENDPOINT = '203.0.113.10:13231'
CLIENT_ALLOWED = '10.8.0.1/32, 10.8.0.3/32, 10.20.0.2/32, 192.168.80.0/24, 192.168.50.0/24, 192.168.70.0/24, 192.168.60.0/24, 10.50.1.0/24, 10.50.2.0/24'
USER_FIELDS = ['.id', 'name', 'group', 'address', 'disabled', 'comment', 'last-logged-in']
PEER_FIELDS = ['.id', 'name', 'comment', 'interface', 'public-key', 'allowed-address', 'current-endpoint-address',
               'last-handshake', 'rx', 'tx', 'disabled']
NAME_RE = re.compile(r'[A-Za-z0-9._@-]{1,40}')


class AccessError(Exception):
    def __init__(self, message, status=400):
        super().__init__(message); self.status = status


def truthy(v):
    return str(v).lower() in ('true', 'yes')


def clean_text(v, limit=80):
    v = str(v or '').strip()
    if len(v) > limit or any(ord(c) < 32 for c in v):
        raise AccessError('Texto no válido.')
    return v


def clean_addresses(value):
    """Lista de IPs o redes desde donde puede entrar el usuario (vacío = desde cualquier lugar)."""
    items = [x.strip() for x in re.split(r'[,\s]+', str(value or '')) if x.strip()]
    if len(items) > 10:
        raise AccessError('Máximo 10 direcciones.')
    out = []
    for x in items:
        try:
            out.append(str(ipaddress.ip_network(x, strict=False)))
        except ValueError:
            raise AccessError(f'Dirección no válida: {x}')
    return ','.join(out)


def valid_pubkey(key):
    try:
        return len(base64.b64decode(str(key), validate=True)) == 32 and len(str(key)) == 44
    except Exception:
        return False


def peer_ip(peer):
    for part in str(peer.get('allowed-address', '')).split(','):
        try:
            net = ipaddress.ip_network(part.strip(), strict=False)
        except ValueError:
            continue
        if net.prefixlen == 32 and net.network_address in VPN_NET:
            return str(net.network_address)
    return ''


def read_all(ctx):
    get = ctx['get']
    users = get('user', USER_FIELDS) or []
    groups = [g.get('name') for g in get('user/group', ['name']) or []]
    peers = [p for p in get('interface/wireguard/peers', PEER_FIELDS) or [] if p.get('interface') == WG_INTERFACE]
    rdp = {e.get('address'): e.get('.id') for e in get('ip/firewall/address-list', ['.id', 'list', 'address']) or [] if e.get('list') == RDP_LIST}
    iface = next((w for w in get('interface/wireguard', ['name', 'public-key', 'listen-port']) or [] if w.get('name') == WG_INTERFACE), {})
    return users, groups, peers, rdp, iface


def next_ip(peers):
    used = {peer_ip(p) for p in peers} | {RB_VPN_IP}
    for host in VPN_NET.hosts():
        if str(host) not in used:
            return str(host)
    raise AccessError('No quedan direcciones libres en la VPN.')


def view(ctx):
    users, groups, peers, rdp, iface = read_all(ctx)
    return {
        'users': [{'id': u.get('.id'), 'name': u.get('name'), 'group': u.get('group'), 'address': u.get('address', ''),
                   'disabled': truthy(u.get('disabled')), 'comment': u.get('comment', ''), 'last': u.get('last-logged-in', ''),
                   'protected': u.get('name') == PROTECTED_USER} for u in users],
        'groups': [g for g in groups if g],
        'peers': [{'id': p.get('.id'), 'name': p.get('name', ''), 'comment': p.get('comment', ''), 'ip': peer_ip(p),
                   'public_key': p.get('public-key', ''), 'endpoint': p.get('current-endpoint-address', ''),
                   'last_handshake': p.get('last-handshake', ''), 'rx': p.get('rx', ''), 'tx': p.get('tx', ''),
                   'disabled': truthy(p.get('disabled')), 'rdp': peer_ip(p) in rdp, 'protected': p.get('name') == PROTECTED_PEER}
                  for p in peers],
        'next_ip': next_ip(peers),
        'server': {'public_key': iface.get('public-key', ''), 'endpoint': ENDPOINT, 'allowed_ips': CLIENT_ALLOWED},
    }


# ---------------------------------------------------------------- usuarios de la RB
def full_users_enabled(users, skip_id=None):
    return [u for u in users if u.get('group') == 'full' and not truthy(u.get('disabled')) and u.get('.id') != skip_id]


def user_save(body, ctx):
    users, groups, _, _, _ = read_all(ctx)
    uid = body.get('id')
    current = next((u for u in users if u.get('.id') == uid), None) if uid else None
    if uid and not current:
        raise AccessError('El usuario ya no existe. Actualiza.', 404)
    if current and current.get('name') == PROTECTED_USER:
        raise AccessError('La cuenta recordnet-api la usa RecordNet para conectarse a la RB; no se edita desde aquí.', 409)
    fields = {}
    if not current or 'name' in body:
        name = str(body.get('name', '')).strip()
        if not NAME_RE.fullmatch(name):
            raise AccessError('Usuario no válido: usa letras, números, punto, guion o arroba (máx. 40).')
        if any(u.get('name') == name and u.get('.id') != uid for u in users):
            raise AccessError('Ya existe un usuario con ese nombre.')
        if not current or name != current.get('name'):
            fields['name'] = name
    if not current or 'group' in body:
        group = str(body.get('group', ''))
        if group not in groups:
            raise AccessError('Grupo no válido.')
        if not current or group != current.get('group'):
            fields['group'] = group
    if 'address' in body:
        fields['address'] = clean_addresses(body.get('address'))
    if 'comment' in body:
        fields['comment'] = clean_text(body.get('comment'))
    if 'disabled' in body:
        if type(body['disabled']) is not bool:
            raise AccessError('Estado no válido.')
        fields['disabled'] = 'yes' if body['disabled'] else 'no'
    password = body.get('password')
    if password not in (None, ''):
        if not isinstance(password, str) or not 8 <= len(password) <= 64 or any(ord(c) < 32 for c in password):
            raise AccessError('La contraseña debe tener entre 8 y 64 caracteres.')
        fields['password'] = password
    elif not current:
        raise AccessError('Pon una contraseña para el usuario nuevo.')
    if current:
        losing_full = (fields.get('group', current.get('group')) != 'full' or fields.get('disabled') == 'yes')
        if current.get('group') == 'full' and losing_full and not full_users_enabled(users, skip_id=uid):
            raise AccessError('Debe quedar al menos un usuario activo con permisos completos (full).', 409)
        if fields:
            ctx['mutate']('PATCH', 'user/' + uid, fields)
    else:
        fields.setdefault('disabled', 'no')
        ctx['mutate']('PUT', 'user', fields)
    return {'ok': True}


def user_delete(body, ctx):
    users, _, _, _, _ = read_all(ctx)
    u = next((x for x in users if x.get('.id') == body.get('id')), None)
    if not u:
        raise AccessError('El usuario ya no existe.', 404)
    if u.get('name') == PROTECTED_USER:
        raise AccessError('La cuenta recordnet-api la usa RecordNet; no se puede borrar.', 409)
    if body.get('confirm') != u.get('name'):
        raise AccessError('Confirma el nombre del usuario.')
    if u.get('group') == 'full' and not full_users_enabled(users, skip_id=u.get('.id')):
        raise AccessError('Debe quedar al menos un usuario activo con permisos completos (full).', 409)
    ctx['mutate']('DELETE', 'user/' + u['.id'])
    return {'ok': True}


# ---------------------------------------------------------------- VPN
def set_rdp(ip, wanted, rdp, ctx, name=''):
    if wanted and ip not in rdp:
        ctx['mutate']('PUT', 'ip/firewall/address-list', {'list': RDP_LIST, 'address': ip, 'comment': 'vpn ' + name})
    if not wanted and ip in rdp:
        ctx['mutate']('DELETE', 'ip/firewall/address-list/' + rdp[ip])


def peer_add(body, ctx):
    _, _, peers, rdp, iface = read_all(ctx)
    name = str(body.get('name', '')).strip()
    if not NAME_RE.fullmatch(name):
        raise AccessError('Nombre no válido: usa letras, números, punto o guion (máx. 40).')
    if any(p.get('name') == name for p in peers):
        raise AccessError('Ya existe una VPN con ese nombre.')
    key = str(body.get('public_key', ''))
    if not valid_pubkey(key):
        raise AccessError('Clave pública no válida.')
    if any(p.get('public-key') == key for p in peers) or key == iface.get('public-key'):
        raise AccessError('Esa clave ya está en uso.')
    ip = next_ip(peers)
    ctx['mutate']('PUT', 'interface/wireguard/peers', {'interface': WG_INTERFACE, 'name': name, 'comment': clean_text(body.get('comment')) or 'vpn ' + name,
                                                       'public-key': key, 'allowed-address': ip + '/32'})
    if body.get('rdp') is True:
        set_rdp(ip, True, rdp, ctx, name)
    return {'ok': True, 'ip': ip, 'server': {'public_key': iface.get('public-key', ''), 'endpoint': ENDPOINT, 'allowed_ips': CLIENT_ALLOWED}}


def peer_update(body, ctx):
    _, _, peers, rdp, _ = read_all(ctx)
    p = next((x for x in peers if x.get('.id') == body.get('id')), None)
    if not p:
        raise AccessError('La VPN ya no existe.', 404)
    protected = p.get('name') == PROTECTED_PEER
    fields = {}
    if 'comment' in body:
        fields['comment'] = clean_text(body.get('comment'))
    if 'disabled' in body:
        if type(body['disabled']) is not bool:
            raise AccessError('Estado no válido.')
        if protected and body['disabled']:
            raise AccessError('La VPN del servidor la usa RecordNet; no se puede desactivar.', 409)
        fields['disabled'] = 'yes' if body['disabled'] else 'no'
    if fields:
        ctx['mutate']('PATCH', 'interface/wireguard/peers/' + p['.id'], fields)
    if 'rdp' in body and type(body['rdp']) is bool and peer_ip(p):
        set_rdp(peer_ip(p), body['rdp'], rdp, ctx, p.get('name', ''))
    return {'ok': True}


def peer_delete(body, ctx):
    _, _, peers, rdp, _ = read_all(ctx)
    p = next((x for x in peers if x.get('.id') == body.get('id')), None)
    if not p:
        raise AccessError('La VPN ya no existe.', 404)
    if p.get('name') == PROTECTED_PEER:
        raise AccessError('La VPN del servidor la usa RecordNet; no se puede borrar.', 409)
    if body.get('confirm') != p.get('name'):
        raise AccessError('Confirma el nombre de la VPN.')
    ctx['mutate']('DELETE', 'interface/wireguard/peers/' + p['.id'])
    if peer_ip(p):
        set_rdp(peer_ip(p), False, rdp, ctx)
    return {'ok': True}


def allowed_write(method, path, body):
    """Escrituras que este módulo puede pedir a la RB (lista blanca para router_mutate)."""
    if method == 'PUT' and path == 'user':
        return isinstance(body, dict) and {'name', 'group', 'password'} <= set(body) <= {'name', 'group', 'password', 'address', 'comment', 'disabled'} and body.get('name') != PROTECTED_USER
    if method == 'PATCH' and re.fullmatch(r'user/\*[0-9A-Fa-f]+', path):
        return isinstance(body, dict) and bool(body) and set(body) <= {'name', 'group', 'password', 'address', 'comment', 'disabled'} and body.get('name') != PROTECTED_USER
    if method == 'DELETE' and re.fullmatch(r'user/\*[0-9A-Fa-f]+', path):
        return body is None
    if method == 'PUT' and path == 'interface/wireguard/peers':
        return (isinstance(body, dict) and set(body) == {'interface', 'name', 'comment', 'public-key', 'allowed-address'} and body.get('interface') == WG_INTERFACE
                and valid_pubkey(body.get('public-key')) and re.fullmatch(r'10\.77\.0\.\d{1,3}/32', str(body.get('allowed-address', ''))) is not None)
    if method == 'PATCH' and re.fullmatch(r'interface/wireguard/peers/\*[0-9A-Fa-f]+', path):
        return isinstance(body, dict) and bool(body) and set(body) <= {'comment', 'disabled'}
    if method == 'DELETE' and re.fullmatch(r'interface/wireguard/peers/\*[0-9A-Fa-f]+', path):
        return body is None
    if method == 'DELETE' and re.fullmatch(r'ip/firewall/address-list/\*[0-9A-Fa-f]+', path):
        return body is None
    if method == 'PUT' and path == 'ip/firewall/address-list':
        return (isinstance(body, dict) and set(body) == {'list', 'address', 'comment'} and body.get('list') == RDP_LIST
                and re.fullmatch(r'10\.77\.0\.\d{1,3}', str(body.get('address', ''))) is not None)
    return False
