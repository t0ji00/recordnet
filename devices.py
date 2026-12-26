"""Equipos adicionales de la red, solo lectura.

* olt: HiOSO EPON (HA7304) leyendo sus páginas web con autenticación básica.
* main: datos extra (salud e interfaces) de la RB principal usando la conexión ya abierta.

Nada aquí escribe en los equipos. Las credenciales se guardan cifradas con connection_vault.
"""
import base64
import http.client
import ipaddress
import json
import os
from urllib.parse import quote
import re
import socket
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from html.parser import HTMLParser
from pathlib import Path

import client_usage
import connection_vault as vault

ROOT = Path(__file__).resolve().parent
LINKS_PATH = ROOT/'.local'/'onu_links.json'
POLL_SECONDS = 60
STATE = {'lock': threading.Lock(), 'olt': {}, 'main': {}, 'links': None, 'offline': None}
PREVIOUS = {}  # contadores de interfaces para calcular tráfico


class DeviceError(Exception):
    pass


# ---------------------------------------------------------------- utilidades
def private_host(value):
    try:
        ip = ipaddress.IPv4Address(str(value).strip())
    except ValueError:
        raise DeviceError('Escribe la IP privada del equipo (por ejemplo 10.20.0.2).')
    if not ip.is_private or ip.is_loopback or ip.is_link_local:
        raise DeviceError('Solo se permiten IPs privadas de tu red.')
    return str(ip)


def credentials(body, saved=None):
    user = str(body.get('username') or '').strip()
    password = body.get('password') or ''
    if saved and not password:
        if user and user != saved.get('username'):
            raise DeviceError('Para usar otro usuario escribe su contraseña.')
        user, password = saved['username'], saved['password']
    if not user or not password:
        raise DeviceError('Falta el usuario o la contraseña del equipo.')
    if len(user) > 64 or len(password) > 256 or ':' in user or any(c in user+password for c in '\r\n'):
        raise DeviceError('El formato de las credenciales no es válido.')
    return user, password


def auth_header(user, password):
    return 'Basic '+base64.b64encode(f'{user}:{password}'.encode()).decode()


def number(value):
    try:
        return float(str(value).replace(',', '.'))
    except (TypeError, ValueError):
        return None


def mac(value):
    hexes = re.sub(r'[^0-9A-Fa-f]', '', str(value or ''))
    return ':'.join(hexes[i:i+2] for i in range(0, 12, 2)).upper() if len(hexes) == 12 else ''


def duration_seconds(text):
    """'1H 38M 28S' o '2d03:10:00' (RouterOS 1w2d3h4m5s) -> segundos."""
    text = str(text or '').strip().lower()
    if not text:
        return None
    total, found = 0, False
    for amount, unit in re.findall(r'(\d+)\s*([wdhms])', text):
        total += int(amount)*{'w': 604800, 'd': 86400, 'h': 3600, 'm': 60, 's': 1}[unit]
        found = True
    return total if found else None


# ---------------------------------------------------------------- RouterOS (RB principal)
def routeros_info(get, key):
    """Recursos, salud e interfaces. `key` separa los contadores de cada equipo."""
    resource = (get('system/resource', ['board-name', 'architecture-name', 'version', 'uptime', 'cpu-load', 'free-memory', 'total-memory', 'cpu-count']) or [{}])[0]
    identity = (get('system/identity', ['name']) or [{}])[0].get('name', '')
    try:
        health = [{'name': h.get('name'), 'value': h.get('value'), 'type': h.get('type')} for h in get('system/health', ['name', 'value', 'type'])]
    except Exception:
        health = []
    now = time.time()
    interfaces = []
    old = PREVIOUS.get(key, {})
    new = {}
    for row in get('interface', ['.id', 'name', 'type', 'running', 'disabled', 'rx-byte', 'tx-byte', 'comment', 'link-downs', 'mac-address']):
        if row.get('type') in ('pppoe-in', 'pppoe-out', 'l2tp-in', 'pptp-in', 'sstp-in', 'ovpn-in'):
            continue
        rx, tx = number(row.get('rx-byte')), number(row.get('tx-byte'))
        rx_bps = tx_bps = None
        prev = old.get(row.get('name'))
        if prev and rx is not None and tx is not None and 1 <= now-prev[0] <= 600 and rx >= prev[1] and tx >= prev[2]:
            rx_bps, tx_bps = round((rx-prev[1])*8/(now-prev[0])), round((tx-prev[2])*8/(now-prev[0]))
        if rx is not None and tx is not None:
            new[row.get('name')] = (now, rx, tx)
        interfaces.append({'name': row.get('name'), 'type': row.get('type'), 'comment': row.get('comment') or '',
                           'running': str(row.get('running')).lower() == 'true', 'disabled': str(row.get('disabled')).lower() == 'true',
                           'rx_bytes': rx, 'tx_bytes': tx, 'rx_bps': rx_bps, 'tx_bps': tx_bps,
                           'link_downs': number(row.get('link-downs')), 'mac': row.get('mac-address') or ''})
    PREVIOUS[key] = new
    return {'identity': identity, 'resource': resource, 'health': health, 'interfaces': interfaces}


def ipv4(value):
    try:
        return ipaddress.IPv4Address(str(value).split('%')[0].split('/')[0])
    except ValueError:
        return None


def network_of(address):
    try:
        return ipaddress.IPv4Interface(address).network
    except ValueError:
        return None


def wan_info(get, interfaces):
    """Líneas de internet a partir de las rutas recursivas (gateway testigo /32 con comentario)."""
    routes = get('ip/route', ['dst-address', 'gateway', 'routing-table', 'distance', 'active', 'disabled', 'comment', 'immediate-gw'])
    addresses = get('ip/address', ['address', 'interface', 'disabled'])
    vlans = {v.get('name'): v.get('interface') for v in get('interface/vlan', ['name', 'interface'])}
    by_iface = {i['name']: i for i in interfaces}
    truth = lambda v: str(v).lower() == 'true'
    defaults = [r for r in routes if r.get('dst-address') == '0.0.0.0/0' and not truth(r.get('disabled'))]
    lines = {}
    for r in routes:
        dst = r.get('dst-address', '')
        if truth(r.get('disabled')) or not dst.endswith('/32'):
            continue
        test = dst[:-3]
        users = [d for d in defaults if d.get('gateway') == test]
        if not users:
            continue
        gw = str(r.get('gateway') or '')
        iface = gw.split('%')[1] if '%' in gw else str(r.get('immediate-gw') or '').partition('%')[2]
        hop = ipv4(gw)
        if not iface and hop:
            for a in addresses:
                net = network_of(a.get('address'))
                if net and hop in net and not truth(a.get('disabled')):
                    iface = a.get('interface')
                    break
        info = by_iface.get(iface, {})
        port = vlans.get(iface, iface)
        port_info = by_iface.get(port, {})
        name = (info.get('comment') or port_info.get('comment') or r.get('comment') or test).strip()
        local_ip = next((a['address'].split('/')[0] for a in addresses if a.get('interface') == iface and not truth(a.get('disabled'))), '')
        primary = sorted({d.get('routing-table', 'main') for d in users if int(d.get('distance') or 1) == min(int(x.get('distance') or 1) for x in defaults if x.get('routing-table') == d.get('routing-table'))})
        lines[test] = {
            'id': test, 'name': name, 'route_comment': r.get('comment') or '', 'interface': iface, 'port': port,
            'next_hop': gw.split('%')[0], 'local_ip': local_ip, 'active': truth(r.get('active')),
            'port_disabled': port_info.get('disabled', False), 'running': info.get('running', False),
            'rx_bps': info.get('rx_bps'), 'tx_bps': info.get('tx_bps'), 'link_downs': port_info.get('link_downs'),
            'primary_tables': primary,
        }
    # Tabla -> línea activa preferida (menor distancia con su testigo activo)
    table_line = {}
    for d in sorted(defaults, key=lambda x: int(x.get('distance') or 1)):
        table = d.get('routing-table', 'main')
        line = lines.get(d.get('gateway'))
        if line and line['active'] and table not in table_line:
            table_line[table] = line['id']
    return [l for l in lines.values() if not l['port_disabled']], table_line


# Listas que llena la RB con reglas mangle pasivas según el TTL de las conexiones nuevas de cada cliente:
# TTL 63/127/255 = solo la ONU enruta; cada router extra detrás de la ONU resta 1 (62 = 1 extra, 61 = 2, 60 = 3).
# Solo cuentan los TCP SYN (conexiones reales de los equipos) y cada entrada dura HOP_TIMEOUT en la RB.
# Un paquete raro (teléfono compartiendo datos, VPN…) no debe decidir: se muestrea cada minuto qué niveles
# se vieron hace poco y se queda el que domina en las últimas 24 h.
HOP_LISTS = {'rn-router-normal': 0, 'rn-router-extra': 1, 'rn-router-extra-2': 2, 'rn-router-extra-3': 3}
HOP_TIMEOUT = 15*60       # address-list-timeout de las reglas en la RB
HOP_FRESH = 150           # una entrada cuenta como «vista ahora» si se renovó en los últimos 2,5 min
HOP_WINDOW = 24*3600
HOP_MIN_SHARE = 0.3       # el router extra debe aparecer en al menos el 30 % de las muestras
ROUTER_HOPS = {}          # ip -> cantidad de routers extra (0 = solo la ONU)
HOP_SAMPLES = {}          # ip -> {nivel: [marcas de tiempo]}
HOP_LAST = {}             # (ip, nivel) -> última muestra (evita contar dos veces el mismo minuto)


def hop_level(samples):
    """{nivel: [ts]} -> nivel dominante (0 = solo la ONU) o None sin datos."""
    counts = {lvl: len(ts) for lvl, ts in samples.items() if ts}
    total = sum(counts.values())
    if not total:
        return None
    extra = {lvl: n for lvl, n in counts.items() if lvl > 0}
    extra_total = sum(extra.values())
    if not extra_total or (counts.get(0) and (extra_total < 3 or extra_total/total < HOP_MIN_SHARE)):
        return 0
    return max(sorted(extra), key=lambda lvl: extra[lvl])


def record_hops(entries, now=None):
    now = time.time() if now is None else now
    for address, level, timeout in entries:
        if timeout is not None and timeout < HOP_TIMEOUT - HOP_FRESH:
            continue
        if now - HOP_LAST.get((address, level), 0) < 50:
            continue
        HOP_LAST[(address, level)] = now
        HOP_SAMPLES.setdefault(address, {}).setdefault(level, []).append(now)
    cutoff = now - HOP_WINDOW
    for address in list(HOP_SAMPLES):
        levels = HOP_SAMPLES[address]
        for level in list(levels):
            levels[level] = [t for t in levels[level] if t >= cutoff]
            if not levels[level]:
                del levels[level]
        if not levels:
            del HOP_SAMPLES[address]
    ROUTER_HOPS.clear()
    for address, levels in HOP_SAMPLES.items():
        level = hop_level(levels)
        if level is not None:
            ROUTER_HOPS[address] = level


def pppoe_paths(get):
    """Usuario PPPoE -> servicio, interfaz y puerto físico de la RB; IP -> tabla de ruteo (mangle)."""
    servers = {s.get('service-name'): s.get('interface') for s in get('interface/pppoe-server/server', ['service-name', 'interface'])}
    vlans = {v.get('name'): v.get('interface') for v in get('interface/vlan', ['name', 'interface'])}
    sessions = {}
    for row in get('interface/pppoe-server', ['user', 'service']):
        iface = servers.get(row.get('service'), '')
        sessions[row.get('user')] = {'service': row.get('service'), 'interface': iface, 'port': vlans.get(iface, iface)}
    marks = {}
    for m in get('ip/firewall/mangle', ['action', 'src-address-list', 'new-routing-mark', 'disabled']):
        if m.get('action') == 'mark-routing' and m.get('src-address-list') and str(m.get('disabled')).lower() != 'true':
            marks[m['src-address-list']] = m.get('new-routing-mark')
    ip_table, hops = {}, []
    for entry in get('ip/firewall/address-list', ['list', 'address', 'disabled', 'timeout']):
        if str(entry.get('disabled')).lower() == 'true':
            continue
        if entry.get('list') in marks:
            ip_table[entry.get('address')] = marks[entry['list']]
        level = HOP_LISTS.get(entry.get('list'))
        if level is not None:
            hops.append((entry.get('address'), level, duration_seconds(entry.get('timeout'))))
    record_hops(hops)
    return sessions, ip_table


# ---------------------------------------------------------------- OLT HiOSO
class TableParser(HTMLParser):
    """Filas de todas las tablas: texto de cada celda (o valor del campo si la celda tiene uno)."""

    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.rows, self.row, self.cell, self.field = [], None, None, None

    def handle_starttag(self, tag, attrs):
        if tag == 'tr':
            self.row = []
        elif tag in ('td', 'th') and self.row is not None:
            self.cell, self.field = [], None
        elif tag in ('input', 'select') and self.cell is not None:
            attrs = dict(attrs)
            if attrs.get('type') not in ('button', 'submit', 'hidden', 'radio', 'checkbox') and 'value' in attrs:
                self.field = attrs.get('value') or ''

    def handle_endtag(self, tag):
        if tag in ('td', 'th') and self.cell is not None and self.row is not None:
            text = self.field if self.field is not None else ' '.join(''.join(self.cell).split())
            self.row.append(text.strip())
            self.cell = None
        elif tag == 'tr' and self.row is not None:
            if any(self.row):
                self.rows.append(self.row)
            self.row = None

    def handle_data(self, data):
        if self.cell is not None:
            self.cell.append(data)


def table_rows(html):
    parser = TableParser()
    parser.feed(html)
    return parser.rows


def records(rows, required):
    """Convierte filas en diccionarios usando la primera fila que contiene las columnas requeridas."""
    for index, row in enumerate(rows):
        if all(name in row for name in required):
            header = row
            return [dict(zip(header, r)) for r in rows[index+1:] if len(r) == len(header)]
    return []


ONU_ID = re.compile(r'^(\d+)/(\d+):(\d+)$')
TOKEN = re.compile(r"'((?:[^'\\]|\\.)*)'|\"((?:[^\"\\]|\\.)*)\"|([^,\s]+)")


def js_array(html, name):
    """Valores de `var name=new Array(...)` (la web de HiOSO entrega sus datos así)."""
    match = re.search(r'var\s+'+name+r'\s*=\s*new\s+Array\((.*?)\)\s*;', html, re.S)
    if not match:
        return None
    return [next(g for g in m.groups() if g is not None) for m in TOKEN.finditer(match.group(1))]


# Campos de cada ONU en `onutable` (22 por ONU), verificados contra la tabla que dibuja la OLT.
ONU_STRIDE = 22
CTC = {'0': '--', '1': 'MpcpDiscovery', '5': 'CtcNegDone'}


def offline_reason(code, gasp):
    if code == '0':
        return 'Other'
    if code == '3':
        return 'OLT-init'
    if code == '1':
        return 'Dying_gasp' if gasp == '1' else 'TIMEOUT'
    return 'Código '+code


def distance_from_rtt(rtt):
    # Misma estimación que muestra la OLT (coincide en todas las ONUs).
    return None if rtt is None else max(1, -int(-(rtt-192)*1.64//1))


def onu_record(values):
    match = ONU_ID.match(values[0])
    if not match:
        return None
    status = values[3].strip().lower()
    rtt = number(values[10])
    seconds = number(values[19])
    return {
        'id': values[0], 'pon': int(match.group(2)), 'onu': int(match.group(3)),
        'name': '' if values[1] in ('NA', '--') else values[1], 'mac': mac(values[2]),
        'online': status == 'up', 'status': values[3], 'firmware': values[4], 'chip': values[5],
        'ports': number(values[6]), 'ctc_status': CTC.get(values[7], values[7]), 'rtt': rtt,
        'distance_m': distance_from_rtt(rtt), 'temperature': number(values[11]), 'voltage': number(values[12]),
        'bias_ma': number(values[13]), 'tx_power': number(values[14]), 'rx_power': number(values[15]),
        'online_since': values[16], 'offline_at': values[17], 'offline_reason': offline_reason(values[18], values[21]),
        'online_seconds': int(seconds) if seconds is not None else None, 'deregistrations': number(values[20]),
    }


def parse_onus(html):
    values = js_array(html, 'onutable')
    if values is not None:
        result = []
        for i in range(0, len(values)-ONU_STRIDE+1, ONU_STRIDE):
            record = onu_record(values[i:i+ONU_STRIDE])
            if record:
                result.append(record)
        return result
    return parse_onu_table(html)


def parse_onu_table(html):
    """Respaldo: tabla HTML ya dibujada (otras versiones de firmware)."""
    result = []
    for row in records(table_rows(html), ('Id', 'MacAddress', 'Status', 'RxPower')):
        match = ONU_ID.match(row.get('Id', ''))
        if not match:
            continue
        result.append({
            'id': row['Id'], 'pon': int(match.group(2)), 'onu': int(match.group(3)),
            'name': '' if row.get('Name') in ('NA', '--') else row.get('Name', ''),
            'mac': mac(row.get('MacAddress')), 'online': row.get('Status', '').strip().lower() == 'up', 'status': row.get('Status', ''),
            'firmware': row.get('FwVersion', ''), 'chip': row.get('ChipId', ''), 'ports': number(row.get('Ports')),
            'rtt': number(row.get('RTT')), 'distance_m': number(row.get('Distance')),
            'temperature': number(row.get('Temperature')), 'voltage': None, 'bias_ma': None,
            'tx_power': number(row.get('TxPower')), 'rx_power': number(row.get('RxPower')),
            'online_since': row.get('OnlineTime', ''), 'offline_at': row.get('OfflineTime', ''),
            'offline_reason': row.get('OfflineReason', ''), 'online_seconds': duration_seconds(row.get('Online')),
            'deregistrations': number(row.get('DeregisterCnt')), 'ctc_status': row.get('CtcStatus', ''),
        })
    return result


def parse_fdb(html, uplinks=None):
    """MAC -> ONU. Si se pasa `uplinks` (dict), también MAC -> puerto NNI/GE de la OLT."""
    table = {}
    values = js_array(html, 'olt_fdb')
    if values is not None:
        pairs = [(values[i], values[i+4]) for i in range(0, len(values)-4, 5)]
    else:
        pairs = [(row.get('ObjectId', ''), row.get('MacAddress')) for row in records(table_rows(html), ('ObjectId', 'MacAddress'))]
    for target, address in pairs:
        address = mac(address)
        onu = re.match(r'ONU_(\d+/\d+:\d+)$', target or '')
        nni = re.match(r'(?:NNI|GE)_(\d+/\d+)$', target or '')
        if onu and address:
            table[address] = onu.group(1)
        elif nni and address and uplinks is not None:
            uplinks[address] = nni.group(1)
    return table


SYSTEM_KEYS = {'System Name': 'name', 'Device Model': 'model', 'Software Version': 'software', 'Revision': 'revision',
               'MAC Address': 'mac', 'IP Address': 'ip', 'Run Time': 'uptime', 'Hardware Version': 'hardware', 'SN': 'serial',
               'CPU Usage': 'cpu', 'DRAM Memory': 'memory', 'Total Run Time': 'total_runtime'}


def parse_system(html):
    info = {}
    values, names = js_array(html, 'sysInfo'), js_array(html, 'rowName')
    if values and names and len(values) >= len(names)+3:
        info = {'System Name': values[0], **dict(zip(names, values[3:]))}
    else:
        for row in table_rows(html):
            if len(row) == 2 and row[0].endswith(':'):
                info[row[0][:-1].strip()] = row[1]
    result = {new: info[old] for old, new in SYSTEM_KEYS.items() if old in info}
    if result.get('cpu') and not str(result['cpu']).endswith('%'):
        result['cpu'] += '%'
    if result.get('memory') and not str(result['memory']).endswith('%'):
        result['memory'] += '%'
    return result


def signal_level(rx):
    if rx is None:
        return 'unknown'
    if rx < -27:
        return 'bad'
    if rx < -24 or rx > -8:
        return 'warn'
    return 'good'


def olt_summary(onus):
    pons = {}
    for onu in onus:
        pon = pons.setdefault(onu['pon'], {'pon': onu['pon'], 'total': 0, 'online': 0, 'offline': 0, 'rx': [], 'weak': 0, 'bad': 0})
        pon['total'] += 1
        pon['online' if onu['online'] else 'offline'] += 1
        if onu['online'] and onu['rx_power'] is not None:
            pon['rx'].append(onu['rx_power'])
            level = signal_level(onu['rx_power'])
            pon['weak'] += level == 'warn'
            pon['bad'] += level == 'bad'
    result = []
    for pon in sorted(pons.values(), key=lambda p: p['pon']):
        rx = pon.pop('rx')
        pon['rx_avg'] = round(sum(rx)/len(rx), 2) if rx else None
        pon['rx_min'] = min(rx) if rx else None
        result.append(pon)
    return result


def olt_fetch(config, page):
    if page not in ('onuAllPonOnuList.asp', 'oltMacFdb.asp', 'system.asp'):
        raise DeviceError('Página no permitida.')
    conn = http.client.HTTPConnection(config['host'], 80, timeout=20)
    try:
        conn.request('GET', '/'+page, headers={'Authorization': auth_header(config['username'], config['password'])})
        response = conn.getresponse()
        raw = response.read(3_000_001)
        if response.status == 401:
            raise DeviceError('La OLT rechazó el usuario o la contraseña.')
        if response.status != 200:
            raise DeviceError(f'La OLT respondió HTTP {response.status}.')
        return raw.decode('utf-8', 'replace')
    except (OSError, http.client.HTTPException):
        raise DeviceError('No se pudo conectar con la OLT. Revisa la red y que el servidor tenga acceso.')
    finally:
        conn.close()


def olt_info(config):
    onus = parse_onus(olt_fetch(config, 'onuAllPonOnuList.asp'))
    if not onus:
        raise DeviceError('La OLT respondió, pero no se reconoció la lista de ONUs.')
    uplinks = {}
    try:
        fdb = parse_fdb(olt_fetch(config, 'oltMacFdb.asp'), uplinks)
    except DeviceError:
        fdb = {}
    try:
        system = parse_system(olt_fetch(config, 'system.asp'))
    except DeviceError:
        system = {}
    for onu in onus:
        onu['signal'] = signal_level(onu['rx_power']) if onu['online'] else 'offline'
    online = sum(o['online'] for o in onus)
    return {'system': system, 'onus': onus, 'fdb': fdb, 'uplinks': uplinks, 'pons': olt_summary(onus),
            'totals': {'total': len(onus), 'online': online, 'offline': len(onus)-online,
                       'weak': sum(o['signal'] == 'warn' for o in onus), 'bad': sum(o['signal'] == 'bad' for o in onus)}}


# ---------------------------------------------------------------- acciones de escritura en la OLT
ACTIONS_LOG = ROOT/'.local'/'olt_acciones.log'


def olt_request(config, method, path, body=None):
    """Única vía de escritura: rutas fijas, nunca parámetros libres."""
    if (method, path) not in (('POST', '/goform/deleteOnu'), ('POST', '/goform/setOnu'), ('GET', '/goform/saveConfiguration?savecfg=')):
        raise DeviceError('Acción no permitida en la OLT.')
    conn = http.client.HTTPConnection(config['host'], 80, timeout=20)
    try:
        headers = {'Authorization': auth_header(config['username'], config['password'])}
        if body is not None:
            headers['Content-Type'] = 'application/x-www-form-urlencoded'
        conn.request(method, path, body=body, headers=headers)
        response = conn.getresponse()
        response.read(200_000)
        if response.status == 401:
            raise DeviceError('La OLT rechazó el usuario o la contraseña.')
        if response.status not in (200, 302):
            raise DeviceError(f'La OLT respondió HTTP {response.status}.')
    except (OSError, http.client.HTTPException):
        raise DeviceError('No se pudo confirmar la acción en la OLT. Actualiza y revisa antes de reintentar.')
    finally:
        conn.close()


def log_action(text):
    try:
        ACTIONS_LOG.parent.mkdir(parents=True, exist_ok=True)
        with open(ACTIONS_LOG, 'a', encoding='utf-8') as stream:
            stream.write(time.strftime('%Y-%m-%d %H:%M:%S ')+text+'\n')
    except OSError:
        pass


def reboot_onu(onu_id, refresh=True):
    """Reinicia una ONU en línea (ficha de la ONU → Operation: Reboot; POST /goform/setOnu con rebootOp).
    Se envía el mismo nombre que ya tiene la ONU, así que solo cambia la operación."""
    onu_id = str(onu_id or '').strip()
    if not ONU_ID.match(onu_id):
        raise DeviceError('ID de ONU no válido.')
    entry = STATE.get('olt') or {}
    config = entry.get('config')
    if not config:
        raise DeviceError('Conecta la OLT primero.')
    onu = next((o for o in (entry.get('data') or {}).get('onus', []) if o['id'] == onu_id), None)
    if not onu:
        raise DeviceError('Esa ONU ya no aparece en la OLT. Actualiza la lista.')
    if not onu.get('online'):
        raise DeviceError(f'La ONU {onu_id} está fuera de línea; no se puede reiniciar.')
    name = onu.get('name') or 'NA'
    if not re.fullmatch(r'[\w .\-]{1,30}', name):
        name = 'NA'
    for user, link in (load_links() or {}).items():
        if link.get('onu') == onu_id:
            client_usage.note_action(user, 'reboot')
    body = 'onuId='+quote(onu_id, safe='')+'&onuName='+quote(name, safe='')+'&onuOperation=rebootOp'
    olt_request(config, 'POST', '/goform/setOnu', body)
    log_action(f"reiniciar ONU {onu_id} mac={onu['mac']}")
    return {'message': f'Orden de reinicio enviada a la ONU {onu_id}. Vuelve en 1–2 minutos.', 'onu': onu_id}


def delete_onu(onu_id, confirm, save=True):
    """Elimina (desregistra) una ONU de la OLT. Requiere escribir su ID exacto como confirmación."""
    onu_id = str(onu_id or '').strip()
    if not ONU_ID.match(onu_id):
        raise DeviceError('ID de ONU no válido.')
    if str(confirm or '').strip() != onu_id:
        raise DeviceError('Para confirmar, escribe exactamente el ID de la ONU.')
    entry = STATE.get('olt') or {}
    config = entry.get('config')
    onus = {o['id']: o for o in (entry.get('data') or {}).get('onus', [])}
    if not config:
        raise DeviceError('Conecta la OLT primero.')
    onu = onus.get(onu_id)
    if not onu:
        raise DeviceError('Esa ONU ya no aparece en la OLT. Actualiza la lista.')
    olt_request(config, 'POST', '/goform/deleteOnu', 'onuId='+quote(onu_id, safe=''))
    saved = False
    if save:
        try:
            olt_request(config, 'GET', '/goform/saveConfiguration?savecfg=')
            saved = True
        except DeviceError:
            saved = False
    try:
        data = olt_info(config)
        STATE['olt'] = {'config': config, 'data': data, 'error': '', 'updated_at': time.time()}
        still = any(o['id'] == onu_id and o['mac'] == onu['mac'] for o in data['onus'])
    except DeviceError:
        still = None
    log_action(f"eliminar ONU {onu_id} mac={onu['mac']} estado={'en linea' if onu['online'] else 'fuera de linea'} guardado={saved} sigue={still}")
    if still:
        message = f'La OLT recibió la orden, pero la ONU {onu_id} sigue en la lista (puede haberse vuelto a registrar si está conectada).'
    else:
        message = f'ONU {onu_id} eliminada' + (' y configuración guardada en la OLT.' if saved else '. No se pudo guardar la configuración: guárdala desde la OLT para que no reaparezca tras un reinicio.')
    return {'message': message, 'devices': view()}


# ---------------------------------------------------------------- tiempo fuera de línea de cada ONU (hora del servidor)
OFFLINE_PATH = ROOT/'.local'/'onu_offline.json'


def load_offline():
    if STATE.get('offline') is None:
        try:
            STATE['offline'] = json.loads(OFFLINE_PATH.read_text('utf-8'))
        except (OSError, ValueError):
            STATE['offline'] = {}
    return STATE['offline']


def track_offline(onus, now=None):
    """Guarda desde cuándo ve el servidor cada ONU fuera de línea (clave id|mac). El reloj de la OLT no es fiable."""
    now = int(now or time.time())
    seen = load_offline()
    current = {}
    for o in onus:
        if o.get('online'):
            continue
        key = f"{o['id']}|{o.get('mac') or ''}"
        current[key] = seen.get(key, now)
    if current != seen:
        STATE['offline'] = current
        try:
            vault.atomic_write(OFFLINE_PATH, json.dumps(current).encode())
        except OSError:
            pass
    return current


def offline_since(onu):
    return load_offline().get(f"{onu['id']}|{onu.get('mac') or ''}")


# ---------------------------------------------------------------- enlace cliente ↔ ONU
def load_links():
    if STATE['links'] is None:
        try:
            STATE['links'] = json.loads(LINKS_PATH.read_text('utf-8'))
        except (OSError, ValueError):
            STATE['links'] = {}
    return STATE['links']


def save_links(links):
    try:
        vault.atomic_write(LINKS_PATH, json.dumps(links, ensure_ascii=False).encode())
    except OSError:
        pass


ONU_FIELDS = ('id', 'pon', 'onu', 'mac', 'online', 'status', 'rx_power', 'tx_power', 'temperature', 'voltage', 'bias_ma', 'distance_m', 'rtt',
              'online_seconds', 'offline_reason', 'offline_at', 'online_since', 'deregistrations', 'firmware', 'ports', 'signal')


def attach(snapshot):
    """Añade a cada cliente su ONU (por la MAC de su sesión) y su recorrido: puerto de la RB y línea."""
    if snapshot:
        attach_paths(snapshot)
    olt = STATE['olt'].get('data')
    if not snapshot or not olt:
        return snapshot
    by_id = {o['id']: o for o in olt['onus']}
    by_mac = {o['mac']: o['id'] for o in olt['onus'] if o['mac']}
    links, changed = load_links(), False
    for client in snapshot.get('clients', []):
        caller = mac(client.get('caller_id'))
        onu_id, source = None, None
        if caller:
            onu_id = olt['fdb'].get(caller) or by_mac.get(caller)
            source = 'Sesión actual' if onu_id else None
        if onu_id:
            if links.get(client['username'], {}).get('onu') != onu_id:
                links[client['username']] = {'onu': onu_id, 'mac': caller, 'at': int(time.time())}
                changed = True
        elif client['username'] in links:
            onu_id, source = links[client['username']]['onu'], 'Último enlace conocido'
        onu = by_id.get(onu_id)
        client['onu'] = {**{k: onu.get(k) for k in ONU_FIELDS}, 'link': source} if onu else None
    if changed:
        save_links(links)
    return snapshot


def attach_paths(snapshot):
    main = (STATE.get('main') or {}).get('data') or {}
    sessions, ip_table = main.get('_sessions') or {}, main.get('_ip_table') or {}
    lines = {l['id']: l for l in main.get('wan') or []}
    table_line = main.get('table_line') or {}
    targets = []
    for client in snapshot.get('clients', []):
        session = sessions.get(client.get('username'))
        ips = [a.strip() for a in str(client.get('address') or '').split(',') if a.strip()]
        probe_ips = [a for a in ips if reachable_target(a)]
        targets += probe_ips
        client['reach'] = REACH.get(probe_ips[0]) if probe_ips else None
        levels = [ROUTER_HOPS[a] for a in ips if a in ROUTER_HOPS]
        client['router_hops'] = max(levels) if levels else None
        client['router_extra'] = None if not levels else max(levels) > 0
        table = next((ip_table[a] for a in ips if a in ip_table), 'main')
        line = lines.get(table_line.get(table)) if ips else None
        client['path'] = {
            'rb_interface': session['interface'] if session else None, 'rb_port': session['port'] if session else None,
            'service': session['service'] if session else None, 'routing_table': table if ips else None,
            'line': {'id': line['id'], 'name': line['name'], 'port': line['port']} if line else None,
        } if (session or ips) else None
    if targets:
        REACH_TARGETS['ips'], REACH_TARGETS['at'] = targets, time.time()


# ---------------------------------------------------------------- alcance de los routers de clientes
REACH = {}          # ip -> {'ping': bool, 'web': puerto o None, 'scheme': 'http'|'https'|None, 'at': epoch}
REACH_TARGETS = {'ips': [], 'at': 0}
REACH_SECONDS = 120
WEB_PORTS = ((80, 'http'), (1024, 'http'), (443, 'https'), (8080, 'http'))   # acceso remoto a routers/ONUs de clientes
CLIENT_NETS = [ipaddress.ip_network(n) for n in ('192.168.50.0/24', '192.168.70.0/24', '192.168.60.0/24', '10.50.1.0/24', '10.50.2.0/24')]


def reachable_target(value):
    """Solo se sondean IPs de las redes de clientes (nunca direcciones públicas ni otras redes)."""
    try:
        ip = ipaddress.ip_address(value)
    except ValueError:
        return False
    return any(ip in net for net in CLIENT_NETS)


def ping(ip, timeout=1):
    if os.name == 'nt':
        cmd = ['ping', '-n', '1', '-w', str(int(timeout*1000)), ip]
        flags = getattr(subprocess, 'CREATE_NO_WINDOW', 0)
    else:
        cmd = ['ping', '-c', '1', '-W', str(int(timeout)), ip]
        flags = 0
    try:
        out = subprocess.run(cmd, capture_output=True, timeout=timeout+3, creationflags=flags).stdout
    except Exception:
        return False
    return b'ttl=' in out.lower()


def open_ports(ip, timeout=1.5):
    """Puertos de administración web abiertos (se prueban todos, en orden de preferencia)."""
    found = []
    for port, scheme in WEB_PORTS:
        try:
            with socket.create_connection((ip, port), timeout=timeout):
                found.append((port, scheme))
        except OSError:
            continue
    return found


def web_port(ip, timeout=1.5):
    found = open_ports(ip, timeout)
    return found[0] if found else (None, None)


PING_TIME = re.compile(r'(?:time|tiempo)\s*[=<]\s*(\d+(?:[.,]\d+)?)\s*ms', re.I)


def ping_times(ip, count=4, timeout=1):
    """Envía `count` pings y devuelve la lista de tiempos (ms) de las respuestas recibidas."""
    if os.name == 'nt':
        cmd = ['ping', '-n', str(count), '-w', str(int(timeout*1000)), ip]
        flags = getattr(subprocess, 'CREATE_NO_WINDOW', 0)
    else:
        cmd = ['ping', '-c', str(count), '-i', '0.3', '-W', str(int(timeout)), ip]
        flags = 0
    try:
        out = subprocess.run(cmd, capture_output=True, timeout=count*(timeout+1)+5, creationflags=flags).stdout.decode('utf-8', 'replace')
    except Exception:
        return []
    return [float(m.group(1).replace(',', '.')) for line in out.splitlines() if 'ttl' in line.lower() for m in [PING_TIME.search(line)] if m]


def ping_stats(ip, count=4):
    times = ping_times(ip, count)
    return {'target': ip, 'sent': count, 'received': len(times), 'loss': round(100*(count-len(times))/count),
            'avg': round(sum(times)/len(times), 1) if times else None, 'min': min(times) if times else None,
            'max': max(times) if times else None, 'at': int(time.time())}


LINE_PING = {}   # id de línea (testigo) -> {'internet': stats, 'gateway': stats, 'history': [ms|None,...]}
LINE_PING_SECONDS = 2   # en vivo: un ping por destino cada 2 s
PING_WINDOW = 15        # las estadísticas (pérdida, media, mín, máx) cubren los últimos 15 pings (~30 s)
LIVE_SECONDS = 2
LIVE = {'at': 0, 'traffic': {}, 'prev': {}}   # tráfico de las interfaces de cada línea, cada 2 s


def window_stats(target, samples):
    got = [x for x in samples if x is not None]
    n = len(samples)
    return {'target': target, 'sent': n, 'received': len(got), 'loss': round(100 * (n - len(got)) / n) if n else 0,
            'avg': round(sum(got) / len(got), 1) if got else None, 'min': min(got) if got else None,
            'max': max(got) if got else None, 'last': samples[-1] if samples else None, 'at': int(time.time())}


def ping_lines(lines):
    """Un ping por destino: testigo (1.1.1.x, sale por su línea gracias a la ruta /32) y gateway. Ventana deslizante."""
    jobs = {}
    for line in lines:
        if ipv4(line.get('id')):
            jobs[(line['id'], 'internet')] = line['id']
        if ipv4(line.get('next_hop')):
            jobs[(line['id'], 'gateway')] = line['next_hop']
    if not jobs:
        return LINE_PING
    with ThreadPoolExecutor(max_workers=len(jobs)) as pool:
        results = dict(zip(jobs, pool.map(lambda ip: ping_times(ip, 1), jobs.values())))
    for (line_id, kind), times in results.items():
        entry = LINE_PING.setdefault(line_id, {'history': []})
        value = times[0] if times else None
        entry[kind + '_samples'] = (entry.get(kind + '_samples', []) + [value])[-PING_WINDOW:]
        entry[kind] = window_stats(jobs[(line_id, kind)], entry[kind + '_samples'])
        if kind == 'internet':
            entry['history'] = (entry['history'] + [value])[-60:]
    return LINE_PING


def ping_public(line_id):
    p = LINE_PING.get(line_id)
    return {k: v for k, v in p.items() if not k.endswith('_samples')} if p else None


def live_traffic(get, lines, rows=None):
    """Contadores de las interfaces de las líneas. Con `rows` (la lista completa ya leída) no hace más consultas."""
    now = time.time()
    by_name = {r.get('name'): r for r in rows} if rows is not None else None
    for name in sorted({l.get('interface') for l in lines if l.get('interface')}):
        if not re.fullmatch(r'[\w.\-]{1,64}', name):
            continue
        try:
            row = by_name.get(name, {}) if by_name is not None else (get('interface/' + quote(name, safe=''), ['name', 'rx-byte', 'tx-byte', 'running']) or [{}])[0]
        except Exception:
            continue
        rx, tx = number(row.get('rx-byte')), number(row.get('tx-byte'))
        if rx is None or tx is None:
            continue
        prev = LIVE['prev'].get(name)
        LIVE['prev'][name] = (now, rx, tx)
        if prev and 0.5 <= now - prev[0] <= 60 and rx >= prev[1] and tx >= prev[2]:
            rxb, txb = round((rx - prev[1]) * 8 / (now - prev[0])), round((tx - prev[2]) * 8 / (now - prev[0]))
            t = LIVE['traffic'].setdefault(name, {'history': []})
            t.update(rx_bps=rxb, tx_bps=txb, running=str(row.get('running')).lower() == 'true', at=now)
            t['history'] = (t['history'] + [[rxb, txb]])[-60:]
    LIVE['at'] = now


CLIENT_LIVE = {'at': 0, 'prev': {}, 'clients': {}, 'rb': {}}   # bajada/subida de cada cliente y CPU/memoria de la RB, cada 2 s
OLT_LIVE_SECONDS = 10   # señal de las ONUs y CPU/memoria de la OLT


RESOURCE_SECONDS = 10


def live_clients(get, now=None, rows=None):
    """Contadores de todas las interfaces PPPoE en una sola consulta; la bajada del cliente es el tx de la RB."""
    now = time.time() if now is None else now
    if rows is None:
        rows = get('interface', ['name', 'type', 'rx-byte', 'tx-byte', 'running']) or []
    seen = {}
    resets = []
    for row in rows:
        name = str(row.get('name') or '')
        if row.get('type') != 'pppoe-in' or not (name.startswith('<pppoe-') and name.endswith('>')):
            continue
        user, rx, tx = name[7:-1], number(row.get('rx-byte')), number(row.get('tx-byte'))
        if rx is None or tx is None:
            continue
        prev = CLIENT_LIVE['prev'].get(user)
        seen[user] = (now, rx, tx)
        if prev and (rx < prev[1] or tx < prev[2]):
            resets.append(user)   # se reconectó entre dos lecturas: contadores en cero de nuevo
        if prev and 0.5 <= now - prev[0] <= 60 and rx >= prev[1] and tx >= prev[2]:
            span = now - prev[0]
            down, up = round((tx - prev[2]) * 8 / span), round((rx - prev[1]) * 8 / span)
            CLIENT_LIVE['clients'][user] = {'down': down, 'up': up, 'at': now}
            try:
                client_usage.record(user, now, tx - prev[2], rx - prev[1], down, up)
            except Exception:
                pass
    before = set(CLIENT_LIVE['prev'])
    # Caídas de sesión PPPoE. Si la lectura llega sin ninguna sesión, se toma como lectura fallida y no como caída masiva.
    if CLIENT_LIVE.get('primed') and (seen or len(before) < 5):
        for user in before - set(seen):
            client_usage.went_down(user, 'pppoe', now)
        for user in set(seen) - before:
            client_usage.came_back(user, 'pppoe', now)
        for user in resets:
            client_usage.went_down(user, 'pppoe', now, back_at=now)
    elif seen and not CLIENT_LIVE.get('primed'):
        CLIENT_LIVE['primed'] = True
        client_usage.came_back_many(list(seen), 'pppoe', now)   # cierra caídas que quedaron abiertas al reiniciar el servidor
    if seen or len(before) < 5:
        CLIENT_LIVE['prev'] = seen
    try:
        client_usage.maybe_flush(now)
    except Exception:
        pass
    for user in [u for u in CLIENT_LIVE['clients'] if u not in seen]:
        CLIENT_LIVE['clients'].pop(user, None)
    if now - CLIENT_LIVE.get('rb_at', 0) >= RESOURCE_SECONDS or not CLIENT_LIVE['rb']:
        try:
            res = (get('system/resource', ['cpu-load', 'free-memory', 'total-memory', 'uptime']) or [{}])[0]
            CLIENT_LIVE['rb'] = {k: res.get(k) for k in ('cpu-load', 'free-memory', 'total-memory', 'uptime')}
            CLIENT_LIVE['rb_at'] = now
        except Exception:
            pass
    CLIENT_LIVE['at'] = now


ONU_SEEN = {}   # id de ONU -> en línea en la lectura anterior


def track_onu_drops(onus, now=None):
    """Caídas de fibra: una ONU que pasa de en línea a apagada se anota para su cliente."""
    now = time.time() if now is None else now
    by_onu = {}
    for user, link in (load_links() or {}).items():
        if link.get('onu'):
            by_onu.setdefault(link['onu'], []).append(user)
    for onu in onus:
        was, now_on = ONU_SEEN.get(onu['id']), bool(onu['online'])
        ONU_SEEN[onu['id']] = now_on
        if was is None or was == now_on:
            continue
        for user in by_onu.get(onu['id'], []):
            try:
                (client_usage.came_back if now_on else client_usage.went_down)(user, 'onu', now)
            except Exception:
                pass
    # Motivo de la última caída según la OLT. Se compara por segundos en línea, porque el reloj de la OLT no es fiable.
    client_usage.set_onu_reasons([(user, onu.get('offline_reason'), now - onu['online_seconds'] if onu['online'] and onu.get('online_seconds') is not None else None)
                                  for onu in onus if not onu['online'] or onu.get('online_seconds') is not None for user in by_onu.get(onu['id'], [])])


def onu_users():
    """Clientes que tienen una ONU enlazada en la OLT."""
    return {user for user, link in (load_links() or {}).items() if link.get('onu')}


def olt_live():
    """Relee la lista de ONUs (señal) y el sistema de la OLT; conserva la tabla MAC de la última lectura completa."""
    entry = STATE.get('olt') or {}
    config, old = entry.get('config'), entry.get('data')
    if not config or not old:
        return
    onus = parse_onus(olt_fetch(config, 'onuAllPonOnuList.asp'))
    if not onus:
        return
    for onu in onus:
        onu['signal'] = signal_level(onu['rx_power']) if onu['online'] else 'offline'
    track_onu_drops(onus)
    data = {**old, 'onus': onus, 'pons': olt_summary(onus)}
    try:
        data['system'] = parse_system(olt_fetch(config, 'system.asp')) or old.get('system', {})
    except DeviceError:
        pass
    online = sum(o['online'] for o in onus)
    data['totals'] = {'total': len(onus), 'online': online, 'offline': len(onus) - online,
                      'weak': sum(o['signal'] == 'warn' for o in onus), 'bad': sum(o['signal'] == 'bad' for o in onus)}
    STATE['olt'] = {**entry, 'data': data, 'signal_at': time.time()}


def clients_live_view():
    olt = (STATE.get('olt') or {}).get('data') or {}
    by_id = {o['id']: o for o in olt.get('onus') or []}
    links = load_links()
    now = time.time()
    onus = {}
    for user, link in links.items():
        o = by_id.get(link.get('onu'))
        if o:
            onus[user] = {k: o.get(k) for k in ONU_FIELDS}
    fresh = {u: v for u, v in CLIENT_LIVE['clients'].items() if now - v['at'] < 15}
    system = olt.get('system') or {}
    return {'at': CLIENT_LIVE['at'], 'seconds': LIVE_SECONDS, 'traffic': fresh, 'onus': onus, 'rb': CLIENT_LIVE['rb'],
            'olt': {'cpu': system.get('cpu'), 'memory': system.get('memory'), 'totals': olt.get('totals'), 'pons': olt.get('pons'),
                    'at': (STATE.get('olt') or {}).get('signal_at') or (STATE.get('olt') or {}).get('updated_at')}}


def live_for(line):
    t = LIVE['traffic'].get(line.get('interface'))
    return t if t and time.time() - t.get('at', 0) < 15 else None


def live_view():
    lines = ((STATE.get('main') or {}).get('data') or {}).get('wan') or []
    out = []
    for l in lines:
        t = live_for(l) or {}
        out.append({'id': l['id'], 'rx_bps': t.get('rx_bps'), 'tx_bps': t.get('tx_bps'), 'running': t.get('running'),
                    'traffic_history': t.get('history', []), 'ping': ping_public(l['id'])})
    return {'at': LIVE['at'], 'seconds': LIVE_SECONDS, 'lines': out}


def probe(ip):
    found = open_ports(ip)
    port, scheme = found[0] if found else (None, None)
    alive = bool(port) or ping(ip)
    return {'ping': alive, 'web': port, 'scheme': scheme, 'ports': [p for p, _ in found], 'at': int(time.time())}


def probe_all(ips, workers=32):
    ips = sorted({ip for ip in ips if reachable_target(ip)})
    if not ips:
        return {}
    with ThreadPoolExecutor(max_workers=min(workers, len(ips))) as pool:
        results = dict(zip(ips, pool.map(probe, ips)))
    REACH.clear()
    REACH.update(results)
    return results


def reach_summary():
    values = list(REACH.values())
    return {'checked': len(values), 'alive': sum(1 for v in values if v['ping']), 'web': sum(1 for v in values if v['web']),
            'at': max((v['at'] for v in values), default=None)}


# ---------------------------------------------------------------- conexión y sondeo
def connect(kind, body):
    if kind != 'olt':
        raise DeviceError('Equipo no válido.')
    try:
        saved = vault.load_device(kind)
    except vault.VaultError as exc:
        raise DeviceError(str(exc))
    host = private_host(body.get('host') or (saved or {}).get('host', ''))
    user, password = credentials(body, saved)
    config = {'host': host, 'username': user, 'password': password}
    data = olt_info(config)
    if body.get('remember', True):
        try:
            vault.save_device(kind, config)
        except vault.VaultError as exc:
            raise DeviceError(str(exc))
    with STATE['lock']:
        STATE[kind] = {'config': config, 'data': data, 'error': '', 'updated_at': time.time()}
    return view()


def disconnect(kind):
    if kind != 'olt':
        raise DeviceError('Equipo no válido.')
    try:
        vault.forget_device(kind)
    except vault.VaultError as exc:
        raise DeviceError(str(exc))
    with STATE['lock']:
        STATE[kind] = {}
    return view()


def poll(main_get=None):
    """Actualiza todos los equipos; un fallo en uno no afecta a los demás."""
    for kind in ('olt',):
        entry = STATE.get(kind) or {}
        config = entry.get('config')
        if not config:
            try:
                saved = vault.load_device(kind)
            except vault.VaultError as exc:
                STATE[kind] = {'error': str(exc)}
                continue
            if not saved:
                continue
            config = saved
        try:
            data = olt_info(config)
            STATE[kind] = {'config': config, 'data': data, 'error': '', 'updated_at': time.time()}
            try:
                track_offline(data.get('onus') or [])
            except Exception:
                pass
        except Exception as exc:
            STATE[kind] = {**entry, 'config': config, 'error': str(exc) if isinstance(exc, DeviceError) else 'No se pudo actualizar el equipo.'}
    if main_get:
        try:
            info = routeros_info(main_get, 'main')
            try:
                info['wan'], info['table_line'] = wan_info(main_get, info['interfaces'])
                sessions, ip_table = pppoe_paths(main_get)
                info['_sessions'], info['_ip_table'] = sessions, ip_table
                try:
                    import line_assign
                    info['line_options'] = line_assign.options(info['wan'], info['table_line'], line_assign.mark_lists(main_get), line_assign.table_order(main_get))
                except Exception:
                    info['line_options'] = []
            except Exception:
                info.setdefault('wan', [])
            STATE['main'] = {'data': info, 'error': '', 'updated_at': time.time()}
        except Exception:
            STATE['main'] = {**STATE.get('main', {}), 'error': 'No se pudieron leer las interfaces y la salud de la RB principal.'}
    return view()


def view():
    def public(kind):
        entry = STATE.get(kind) or {}
        config = entry.get('config') or {}
        try:
            saved = vault.device_exists(kind)
        except vault.VaultError:
            saved = False
        return {'configured': bool(config) or saved, 'host': config.get('host', ''), 'port': config.get('port'),
                'username': config.get('username', ''), 'data': entry.get('data'), 'error': entry.get('error', ''),
                'updated_at': entry.get('updated_at')}
    main = dict(STATE.get('main') or {})
    if main.get('data'):
        main['data'] = {k: v for k, v in main['data'].items() if not k.startswith('_')}
        rb_macs = {i['name']: mac(i.get('mac')) for i in main['data'].get('interfaces', [])}
        olt_data = (STATE.get('olt') or {}).get('data') or {}
        main['data']['wan'] = [{**l, **({'rx_bps': live_for(l)['rx_bps'], 'tx_bps': live_for(l)['tx_bps'], 'traffic_history': live_for(l)['history']} if live_for(l) else {}), 'ping': ping_public(l['id'])} for l in main['data'].get('wan') or []]
        main['data']['olt_uplink'] = next(({'rb_port': name, 'olt_port': olt_data.get('uplinks', {}).get(m)} for name, m in rb_macs.items() if m and m in olt_data.get('uplinks', {})), None)
    result = {'olt': public('olt'), 'main': {k: main.get(k) for k in ('data', 'error', 'updated_at')}, 'reach': reach_summary()}
    try:
        import line_assign
        result['line_assignments'] = line_assign.assignments()
    except Exception:
        result['line_assignments'] = {}
    if result['olt']['data']:
        olt = dict(result['olt']['data'])
        olt.pop('fdb', None)  # no hace falta en el navegador
        olt.pop('uplinks', None)
        result['olt']['data'] = olt
    return result


def start(main_get_factory):
    def loop():
        while True:
            try:
                poll(main_get_factory())
            except Exception:
                pass
            time.sleep(POLL_SECONDS)
    threading.Thread(target=loop, daemon=True, name='recordnet-devices').start()

    def reach_loop():
        time.sleep(20)
        while True:
            try:
                probe_all(REACH_TARGETS['ips'])
            except Exception:
                pass
            time.sleep(REACH_SECONDS)
    threading.Thread(target=reach_loop, daemon=True, name='recordnet-reach').start()

    def line_loop():
        time.sleep(10)
        while True:
            started = time.time()
            lines = (STATE.get('main') or {}).get('data', {}).get('wan') or []
            try:
                ping_lines(lines)
            except Exception:
                pass
            time.sleep(max(0.3, LINE_PING_SECONDS - (time.time() - started)))
    threading.Thread(target=line_loop, daemon=True, name='recordnet-line-ping').start()

    def live_loop():
        time.sleep(8)
        while True:
            started = time.time()
            try:
                get = main_get_factory()
                if get:
                    # Una sola consulta de interfaces cada 2 s para líneas y clientes (menos sesiones HTTPS en la RB).
                    rows = get('interface', ['name', 'type', 'rx-byte', 'tx-byte', 'running']) or []
                    live_traffic(get, (STATE.get('main') or {}).get('data', {}).get('wan') or [], rows)
                    try:
                        live_clients(get, rows=rows)
                    except Exception:
                        pass
            except Exception:
                pass
            time.sleep(max(0.3, LIVE_SECONDS - (time.time() - started)))
    threading.Thread(target=live_loop, daemon=True, name='recordnet-live').start()

    def olt_loop():
        time.sleep(30)
        while True:
            started = time.time()
            try:
                olt_live()
            except Exception:
                pass
            time.sleep(max(2, OLT_LIVE_SECONDS - (time.time() - started)))
    threading.Thread(target=olt_loop, daemon=True, name='recordnet-olt-live').start()
