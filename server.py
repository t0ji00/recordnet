#!/usr/bin/env python3
"""Nexo local: loopback-only server and read-only RouterOS HTTPS connector."""
from client_management import SECRET_FIELDS, ClientError, perform, version
import billing
import connection_vault
import billing_worker
import whatsapp_sender
import suspension_plan
import client_contacts
import client_usage
from urllib.parse import parse_qs, urlsplit
import client_history
import queue_plans
import plan_catalog
import devices
import scheduled_tasks
import alerts
import line_assign
import service_cuts
import rb_access
import notice_page
import argparse
import os
import base64
import ipaddress
import http.client
import re
import socket
import json
from pathlib import Path
import ssl
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib import error, parse, request

ROOT = Path(__file__).resolve().parent
LOCAL = {'lock': threading.Lock()}
ORIGIN = None
ROUTER_CA = ROOT/'.local'/'router-ca.crt'
ROUTER_HOSTS = {'tu-router.sn.mynetname.net', '203.0.113.10', '10.8.0.1'}

class AppError(Exception):
    def __init__(self, message, status=400):
        super().__init__(message)
        self.status = status


def check_router_address(value):
    address = ipaddress.IPv4Address(value)
    if address.is_loopback or address.is_link_local or address.is_multicast or address.is_unspecified or address.is_reserved:
        raise AppError('La dirección indicada no corresponde a una RB accesible.')
    return str(address)


def normalize_router_host(value):
    host = str(value).strip().rstrip('.').lower()
    try:
        return check_router_address(host)
    except ValueError:
        labels = host.split('.')
        if len(host) > 253 or len(labels) < 2 or re.fullmatch(r'[0-9.]+', host) or not all(re.fullmatch(r'[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?', label) for label in labels):
            raise AppError('Introduce una IP o dominio válido, sin https://, puerto ni ruta.')
        return host


def resolve_router_host(host):
    host = normalize_router_host(host)
    try:
        return check_router_address(host)
    except ValueError:
        try:
            answers = socket.getaddrinfo(host, None, socket.AF_INET, socket.SOCK_STREAM)
        except OSError:
            raise AppError('No se pudo resolver el dominio de la RB. Revisa el nombre y la conexión a internet.', 502)
        addresses = sorted({check_router_address(answer[4][0]) for answer in answers})
        if not addresses:
            raise AppError('El dominio no tiene una dirección IPv4 disponible.', 502)
        return addresses[0]


class PinnedHTTPSConnection(http.client.HTTPSConnection):
    def __init__(self, host, *, address, **kwargs):
        super().__init__(host, **kwargs)
        self.router_address = address

    def connect(self):
        # Pin the validated destination while checking TLS against the original hostname.
        raw = socket.create_connection((self.router_address, self.port), self.timeout)
        try:
            self.sock = self._context.wrap_socket(raw, server_hostname=self.host)
        except Exception:
            raw.close()
            raise


class PinnedHTTPSHandler(request.HTTPSHandler):
    def __init__(self, *, context, address):
        super().__init__(context=context)
        self.router_context, self.router_address = context, address

    def https_open(self, req):
        def connection(host, **kwargs):
            return PinnedHTTPSConnection(host, address=self.router_address, **kwargs)
        return self.do_open(connection, req, context=self.router_context)


class NoRedirect(request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def router_config(body):
    host = normalize_router_host(body.get('host', ''))
    try:
        port = int(body.get('port', 443))
    except (ValueError, TypeError):
        raise AppError('El puerto debe ser un número entre 1 y 65535.')
    if not 1 <= port <= 65535:
        raise AppError('El puerto debe estar entre 1 y 65535.')
    user, password = body.get('username'), body.get('password')
    if not isinstance(user, str) or not user.strip() or not isinstance(password, str) or not password:
        raise AppError('Falta el usuario o la contraseña de consulta de la RB.')
    if len(user) > 128 or len(password) > 1024 or ':' in user or '\n' in user or '\r' in user:
        raise AppError('El formato de las credenciales no es válido.')
    ca = body.get('ca', '')
    if not isinstance(ca, str) or len(ca) > 32000 or 'PRIVATE KEY' in ca:
        raise AppError('El certificado CA no es válido.')
    context = ssl.create_default_context()
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    if ca.strip():
        try:
            context.load_verify_locations(cadata=ca.strip())
        except (ssl.SSLError, ValueError):
            raise AppError('No se pudo leer el certificado CA. Usa un archivo PEM (.crt) con BEGIN CERTIFICATE.')
    if not ca.strip() and host in ROUTER_HOSTS and ROUTER_CA.is_file():
        context.load_verify_locations(cafile=str(ROUTER_CA))
    auth = base64.b64encode(f'{user.strip()}:{password}'.encode()).decode()
    return {'host': host, 'port': port, 'auth': auth, 'context': context, 'ca': ca, 'write_enabled': body.get('write_enabled') is True}


def decode_router_json(raw):
    try:
        text = raw.decode('utf-8-sig')
        legacy = False
    except UnicodeDecodeError:
        # RouterOS can retain legacy Windows text in PPP names/comments.
        try:
            text = raw.decode('cp1252')
        except UnicodeDecodeError:
            text = raw.decode('latin-1')
        legacy = True
    return json.loads(text), legacy


def router_get(config, path, fields):
    # Routes are fixed by the server. Never relay arbitrary paths or write methods.
    url = f'https://{config["host"]}:{config["port"]}/rest/{path}?'+parse.urlencode({'.proplist': ','.join(fields)})
    req = request.Request(url, headers={'Authorization': 'Basic '+config['auth'], 'Accept': 'application/json'}, method='GET')
    opener = request.build_opener(request.ProxyHandler({}), PinnedHTTPSHandler(context=config['context'], address=resolve_router_host(config['host'])), NoRedirect())
    try:
        with opener.open(req, timeout=12) as response:
            raw = response.read(8_000_001)
            if len(raw) > 8_000_000:
                raise AppError('La respuesta de la RB es demasiado grande.', 502)
            data, legacy = decode_router_json(raw)
            if legacy:
                LOCAL.setdefault('encoding_warnings', set()).add(path)
            if isinstance(data, dict):
                data = [data]
            if not isinstance(data, list) or not all(isinstance(item, dict) for item in data):
                raise AppError('La RB devolvió un formato inesperado.', 502)
            # A second allowlist prevents returning passwords even if .proplist is ignored.
            return [{k: row[k] for k in fields if k in row} for row in data]
    except error.HTTPError as exc:
        exc.close()
        if exc.code in (401, 403):
            raise AppError(f'La RB rechazó el acceso HTTP {exc.code} en {path}. Revisa usuario, contraseña y permisos read,api,rest-api.', 502)
        if exc.code == 404:
            raise AppError('REST no está disponible en ese puerto. Revisa www-ssl y RouterOS 7.', 502)
        raise AppError(f'La RB respondió HTTP {exc.code}. Revisa el servicio REST.', 502)
    except (ssl.SSLCertVerificationError, error.URLError) as exc:
        reason = getattr(exc, 'reason', exc)
        if isinstance(reason, ssl.SSLCertVerificationError):
            raise AppError('No se pudo verificar el certificado HTTPS. Importa la CA de la RB y comprueba que el certificado incluya el dominio o la IP de consulta en subject-alt-name.', 502)
        raise AppError('No se pudo conectar por HTTPS. Revisa la IP, puerto, www-ssl, firewall y acceso desde este Mac.', 502)
    except (TimeoutError, OSError):
        raise AppError('La conexión HTTPS agotó el tiempo o fue interrumpida. Revisa conectividad y puerto.', 502)
    except UnicodeDecodeError as exc:
        raise AppError(f'Codificación no UTF-8 en {path}, byte {exc.start}.', 502)
    except json.JSONDecodeError as exc:
        raise AppError(f'JSON no válido en {path}, línea {exc.lineno}, columna {exc.colno}: {exc.msg}.', 502)


def router_mutate(config, method, path, body=None):
    allowed=(method=='POST' and path=='system/reboot' and body=={}) or (method=='DELETE' and re.fullmatch(r'ip/firewall/connection/\*[0-9A-Fa-f]+',path)) or (method=='PUT' and path=='ppp/profile' and isinstance(body,dict) and set(body)=={'copy-from','name','address-list','use-ipv6'} and body.get('address-list')==suspension_plan.LIST and body.get('use-ipv6')=='no' and str(body.get('name','')).startswith(suspension_plan.PREFIX)) or (method=='PATCH' and re.fullmatch(r'queue/simple/\*[0-9A-Fa-f]+',path) and isinstance(body,dict) and set(body)=={'max-limit'}) or (method=='PATCH' and re.fullmatch(r'queue/simple/\*[0-9A-Fa-f]+',path) and isinstance(body,dict) and set(body)=={'name','max-limit'} and re.fullmatch(r'[\w.@-]{1,64}',str(body.get('name','')))) or (method=='PATCH' and re.fullmatch(r'queue/simple/\*[0-9A-Fa-f]+',path) and isinstance(body,dict) and set(body)=={'target','max-limit'} and re.fullmatch(r'\d{1,3}(?:\.\d{1,3}){3}/32',str(body.get('target',''))) and devices.reachable_target(str(body['target']).split('/')[0])) or (method=='PUT' and path=='queue/simple' and isinstance(body,dict) and set(body)<={'name','target','max-limit','comment','queue'} and {'name','target','max-limit','comment'}<=set(body) and body.get('queue',queue_plans.QUEUE_TYPE)==queue_plans.QUEUE_TYPE and body.get('comment')==queue_plans.QUEUE_COMMENT and re.fullmatch(r'\d{1,3}(?:\.\d{1,3}){3}/32',str(body.get('target',''))) and devices.reachable_target(str(body['target']).split('/')[0])) or (method=='PUT' and path=='ppp/profile' and isinstance(body,dict) and body.get('name')==queue_plans.PLAN_PROFILE and 'rate-limit' not in body and 'copy-from' not in body and set(body)<={'name',*queue_plans.PROFILE_COPY}) or (method=='PUT' and path=='ppp/secret') or (method=='PATCH' and re.fullmatch(r'ppp/secret/\*[0-9A-Fa-f]+',path)) or (method=='DELETE' and re.fullmatch(r'ppp/(?:secret|active)/\*[0-9A-Fa-f]+',path)) or (method=='DELETE' and re.fullmatch(r'ip/firewall/address-list/\*[0-9A-Fa-f]+',path)) or (method=='PUT' and path=='ip/firewall/address-list' and isinstance(body,dict) and set(body)=={'list','address','comment'} and re.fullmatch(r'[\w.\-]{1,64}',str(body.get('list',''))) and (str(body.get('comment','')).startswith(line_assign.COMMENT) or (body.get('list')==service_cuts.LIST and str(body.get('comment','')).startswith(service_cuts.COMMENT))) and devices.reachable_target(str(body.get('address',''))))
    allowed=allowed or rb_access.allowed_write(method,path,body)
    if not allowed:
        raise AppError('Operación de escritura no permitida.',403)
    if not config.get('write_enabled'):
        raise AppError('Habilita la gestión PPPoE al conectar.',403)
    url=f'https://{config["host"]}:{config["port"]}/rest/{path}'
    raw=None if body is None else json.dumps(body,ensure_ascii=False).encode()
    req=request.Request(url,data=raw,headers={'Authorization':'Basic '+config['auth'],'Accept':'application/json','Content-Type':'application/json'},method=method)
    opener=request.build_opener(request.ProxyHandler({}),PinnedHTTPSHandler(context=config['context'],address=resolve_router_host(config['host'])),NoRedirect())
    try:
        with opener.open(req,timeout=12) as response:
            # RouterOS may return the account password. Never parse, log or relay that body.
            response.read(1_000_001)
    except error.HTTPError as exc:
        code=exc.code
        exc.close()
        if code in (401,403):
            raise AppError('La RB rechazó la operación. Revisa los permisos read,write,api,rest-api del usuario de gestión.',403)
        raise AppError(f'La RB rechazó la operación (HTTP {code}). Actualiza la ficha y revisa los campos.',502)
    except (error.URLError,TimeoutError,OSError):
        raise AppError('No se pudo confirmar la operación. Puede haberse aplicado en la RB: actualiza los datos antes de reintentar.',502)


def truth(value):
    return str(value).lower() in ('true', 'yes', '1')


def integer(value):
    try:
        return int(value)
    except (ValueError, TypeError):
        return None


def build_clients(accounts, active, profiles, interfaces, previous=None, now=None):
    now = time.time() if now is None else now
    previous = previous or {}
    profile_map = {p.get('name'): p for p in profiles}
    interface_map = {i.get('name'): i for i in interfaces if i.get('type') == 'pppoe-in'}
    online = {}
    for session in active:
        if session.get('service') == 'pppoe':
            online.setdefault(session.get('name', ''), []).append(session)
    records = {a['name']: a for a in accounts if a.get('name') and a.get('service', 'any') in ('pppoe', 'any')}
    for name in online:
        if name and name not in records:
            records[name] = {'name': name, 'external': True}
    result = []
    for name, account in records.items():
        sessions = online.get(name, [])
        first = sessions[0] if sessions else {}
        profile = account.get('profile', '')
        interface = interface_map.get(f'<pppoe-{name}>', {}) if len(sessions) == 1 else {}
        rx, tx = integer(interface.get('rx-byte')), integer(interface.get('tx-byte'))
        old = previous.get(name, {})
        down, up = None, None
        elapsed = now-old.get('sample_time', now)
        same_session = first.get('.id') and first.get('.id') == old.get('session_id') and interface.get('.id') and interface.get('.id') == old.get('interface_id')
        if same_session and 1 <= elapsed <= 300 and rx is not None and tx is not None:
            if old.get('rx_bytes') is not None and old.get('tx_bytes') is not None and rx >= old['rx_bytes'] and tx >= old['tx_bytes']:
                up = round((rx-old['rx_bytes'])*8/elapsed, 2)
                down = round((tx-old['tx_bytes'])*8/elapsed, 2)
        result.append({'id': account.get('.id', 'active:'+name), 'edit_version': version(account) if not account.get('external') else None, 'account': {k: account.get(k,'') for k in SECRET_FIELDS if k not in ('.id','name','profile','comment','disabled')}, 'username': name, 'comment': account.get('comment', ''), 'profile': profile or 'No disponible', 'rate_limit': profile_map.get(profile, {}).get('rate-limit', ''), 'enabled': None if account.get('external') else not truth(account.get('disabled', 'false')), 'online': bool(sessions), 'session_count': len(sessions), 'address': ', '.join(s.get('address', '') for s in sessions), 'caller_id': first.get('caller-id', ''), 'uptime': first.get('uptime', ''), 'source': 'Sesión activa / externo' if account.get('external') else 'PPP Secrets', 'rx_bytes': rx, 'tx_bytes': tx, 'download_bps': down, 'upload_bps': up, 'session_id': first.get('.id'), 'interface_id': interface.get('.id'), 'sample_time': now})
    return sorted(result, key=lambda c: (not c['online'], c['username'].lower()))


def snapshot(config, previous=None):
    LOCAL['encoding_warnings'] = set()
    resource = router_get(config, 'system/resource', ['board-name','architecture-name','version','uptime','cpu-load','free-memory','total-memory'])
    accounts = router_get(config, 'ppp/secret', SECRET_FIELDS)
    active = router_get(config, 'ppp/active', ['.id','name','service','address','caller-id','uptime'])
    profiles = router_get(config, 'ppp/profile', ['.id','name','rate-limit','local-address','remote-address'])
    warnings = []
    try:suspension_ready=suspension_plan.ready(router_get(config,'ip/firewall/filter',suspension_plan.FILTER_FIELDS))
    except AppError:suspension_ready=False
    try:
        simple_queues=router_get(config,'queue/simple',queue_plans.FIELDS)
    except AppError:
        simple_queues=None
        warnings.append('No se pudieron consultar las colas. Los planes por Simple Queue no se actualizaron.')
    try:
        interfaces = router_get(config, 'interface', ['.id','name','type','running','disabled','rx-byte','tx-byte'])
    except AppError:
        interfaces = []
        warnings.append('No se pudieron consultar los contadores de interfaces. Los datos PPPoE sí se actualizaron.')
    old = {c['username']: c for c in (previous or {}).get('clients', [])}
    return devices.attach(client_history.enrich(client_contacts.enrich(plan_catalog.enrich({'suspension_ready':suspension_ready,'management_enabled': bool(config.get('write_enabled')), 'clients': build_clients(accounts, active, profiles, interfaces, old), 'profiles': profiles, 'simple_queues':simple_queues, 'router': resource[0] if resource else {}, 'updated_at': time.time(), 'warnings': warnings, 'host': config['host'], 'port': config['port']}))))


class Handler(BaseHTTPRequestHandler):
    server_version = 'RecordNetLocal/0.3'
    def log_message(self, *args):
        pass  # No request bodies, credentials, client identities or query strings in logs.

    def respond(self, data, status=200):
        raw = json.dumps(data, ensure_ascii=False).encode()
        self.send_response(status)
        self.headers_common()
        self.send_header('Content-Type', 'application/json; charset=utf-8')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def headers_common(self):
        self.send_header('Cache-Control', 'no-store')
        self.send_header('X-Content-Type-Options', 'nosniff')
        self.send_header('Referrer-Policy', 'no-referrer')
        self.send_header('X-Frame-Options', 'DENY')
        self.send_header('Content-Security-Policy', "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https://tile.openstreetmap.org https://server.arcgisonline.com; connect-src 'self' https://nominatim.openstreetmap.org; frame-ancestors 'none'; form-action 'self'; base-uri 'none'")

    def check_host(self):
        if self.headers.get('Host') != parse.urlsplit(ORIGIN).netloc:
            raise AppError('Host no permitido. Abre la dirección local indicada al iniciar.', 403)

    def body(self):
        if self.headers.get('Origin') != ORIGIN or self.headers.get('X-Nexo-Request') != '1':
            raise AppError('Origen no permitido.', 403)
        if self.headers.get('Content-Type', '').split(';')[0] != 'application/json':
            raise AppError('Se requiere JSON.', 415)
        try:
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= 65536:
                raise ValueError()
            result = json.loads(self.rfile.read(size))
            if not isinstance(result, dict):
                raise ValueError()
            return result
        except (ValueError, UnicodeDecodeError):
            raise AppError('Solicitud no válida o demasiado grande.')

    def do_GET(self):
        try:
            self.check_host()
            if self.path == '/api/billing':
                with LOCAL['lock']:billing.sync_zones(LOCAL.get('snapshot'))
                view=billing.view();view['worker_error']=billing_worker.LAST_ERROR;view['last_tick']=billing_worker.LAST_TICK
                return self.respond(view)
            if self.path == '/api/routers':
                return self.respond(billing.router_records())
            if self.path == '/api/plans':
                return self.respond(plan_catalog.catalog())
            if self.path == '/api/status':
                return self.respond({'connected': bool(LOCAL.get('router')), 'access': 'local-only', 'router_ca_ready': ROUTER_CA.is_file(), 'connection_saved': connection_vault.exists(), 'reconnecting': bool(LOCAL.get('reconnecting')), 'last_error': LOCAL.get('last_error', '')})
            if self.path == '/api/devices':
                return self.respond(devices.view())
            if self.path == '/api/schedules':
                return self.respond(scheduled_tasks.view(SCHED_CTX))
            if self.path == '/api/access':
                if not LOCAL.get('router'):raise AppError('La RB principal no está conectada.',409)
                try:return self.respond(rb_access.view(ACCESS_CTX))
                except rb_access.AccessError as exc:raise AppError(str(exc),exc.status)
            if self.path == '/api/cuts':
                return self.respond(service_cuts.view(LOCAL.get('snapshot')))
            if self.path.startswith('/api/clients/usage?'):
                user=(parse_qs(urlsplit(self.path).query).get('user') or [''])[0]
                if not user or len(user)>120:raise AppError('Falta el cliente.',400)
                return self.respond(client_usage.usage_view(user,onu_users=devices.onu_users()))
            if self.path.startswith('/api/clients/usage-summary?'):
                q=parse_qs(urlsplit(self.path).query)
                pick=lambda k:int((q.get(k) or ['1'])[0]) if (q.get(k) or ['1'])[0] in ('1','7','30') else 1
                return self.respond(client_usage.summary(pick('usage'),pick('drops'),onu_users=devices.onu_users()))
            if self.path in ('/api/clients/live','/api/clients/live?spark=1'):
                view=devices.clients_live_view()
                if self.path.endswith('spark=1'):view.update(client_usage.live_extra())
                return self.respond(view)
            if self.path == '/api/devices/live':
                return self.respond(devices.live_view())
            if self.path == '/api/alerts':
                return self.respond(alerts.view())
            if self.path == '/api/firewall':
                config=LOCAL.get('router')
                if not config:raise AppError('Conecta tu RB primero.', 409)
                return self.respond(firewall_view(config))
            if self.path == '/api/snapshot':
                return self.respond({'snapshot': LOCAL.get('snapshot')})
            files = {'/': ('index.html','text/html'), '/index.html': ('index.html','text/html'), '/app.js': ('app.js','text/javascript'), '/styles.css': ('styles.css','text/css'), '/vendor/leaflet.js': ('vendor/leaflet.js','text/javascript'), '/vendor/leaflet.css': ('vendor/leaflet.css','text/css')}
            item = files.get(self.path)
            if not item:
                raise AppError('No encontrado.', 404)
            raw = (ROOT/'local'/item[0]).read_bytes()
            self.send_response(200)
            self.headers_common()
            self.send_header('Content-Type', item[1]+'; charset=utf-8')
            self.send_header('Content-Length', str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
        except AppError as exc:
            self.respond({'error': str(exc)}, exc.status)

    def do_POST(self):
        try:
            self.check_host()
            body = self.body()
            route = self.path
            sess = LOCAL
            if route=='/api/routers/save':
                with sess['lock']:
                    try:
                        result=billing.save_router_records(body.get('records'))
                        billing.sync_zones(sess.get('snapshot'))
                    except billing.BillingError as exc:raise AppError(str(exc))
                return self.respond(result)
            if route.startswith('/api/billing/'):
                with sess['lock']:
                    try:
                        if route=='/api/billing/zones':
                            billing.save_zone_rules(body.get('records'))
                            billing.sync_zones(sess.get('snapshot'))
                        elif route=='/api/billing/settings':
                            billing.save_settings(body)
                        elif route=='/api/billing/whatsapp-token':
                            whatsapp_sender.configure(body.get('token'))
                        elif route=='/api/billing/enroll':
                            snap=sess.get('snapshot')
                            if not snap:raise AppError('Conecta la RB para identificar los clientes.',409)
                            client=next((c for c in snap['clients'] if c['id']==body.get('client_id')),None)
                            if not client:raise AppError('Cliente no encontrado. Actualiza los datos.',409)
                            billing.enroll(body,client,snap['host'])
                        elif route=='/api/billing/generate':
                            if not sess.get('snapshot'):raise AppError('Conecta la RB para generar facturas.',409)
                            billing.generate(sess['snapshot'],manual=True)
                        elif route=='/api/billing/pay':
                            billing.record_payment(body)
                        elif route=='/api/billing/retry':
                            billing.retry(body)
                        elif route=='/api/billing/cut':
                            billing.request_cut(body)
                        else:raise AppError('Ruta no disponible.',404)
                    except (billing.BillingError,whatsapp_sender.WhatsAppError) as exc:
                        raise AppError(str(exc),getattr(exc,'status',400))
                    return self.respond(billing.view())
            if route=='/api/clients/zone':
                try:
                    with sess['lock']:
                        n=billing.assign_zone(body.get('usernames'),None if body.get('auto') or body.get('remove') else body.get('zone'),body.get('due_day'),LOCAL.get('snapshot'),remove=body.get('remove') is True)
                    return self.respond({'updated':n,'billing':billing.view(),'cuts':service_cuts.view(LOCAL.get('snapshot'))})
                except billing.BillingError as exc:raise AppError(str(exc),exc.status)
            if route.startswith('/api/access/'):
                action=route.removeprefix('/api/access/')
                handlers={'user-save':rb_access.user_save,'user-delete':rb_access.user_delete,'peer-add':rb_access.peer_add,'peer-update':rb_access.peer_update,'peer-delete':rb_access.peer_delete}
                if action not in handlers:raise AppError('Ruta no disponible.',404)
                if not LOCAL.get('router'):raise AppError('La RB principal no está conectada.',409)
                try:
                    with sess['lock']:result=handlers[action](body,ACCESS_CTX)
                    return self.respond({**result,'access':rb_access.view(ACCESS_CTX)})
                except rb_access.AccessError as exc:raise AppError(str(exc),exc.status)
            if route.startswith('/api/cuts/'):
                action=route.removeprefix('/api/cuts/')
                try:
                    if action=='settings':service_cuts.save_settings(body);result={}
                    else:
                        if not LOCAL.get('router'):raise service_cuts.CutError('La RB principal no está conectada.',409)
                        if action=='pay':result=service_cuts.pay(str(body.get('username','')),CUT_CTX,undo=body.get('undo') is True)
                        elif action=='extend':result=service_cuts.extend(str(body.get('username','')),CUT_CTX,undo=body.get('undo') is True,days=body.get('days'))
                        elif action in ('suspend','reactivate'):result={'results':service_cuts.set_suspended(body.get('usernames'),action=='suspend',CUT_CTX,reason='manual' if action=='suspend' else 'reactivado a mano')}
                        else:raise AppError('Ruta no disponible.',404)
                except service_cuts.CutError as exc:raise AppError(str(exc),exc.status)
                return self.respond({**result,'cuts':service_cuts.view(LOCAL.get('snapshot'))})
            if route=='/api/clients/line':
                try:
                    if not LOCAL.get('router'):raise line_assign.LineError('La RB principal no está conectada.',409)
                    result=line_assign.apply(body.get('usernames'),body.get('option'),LINE_CTX)
                    if LOCAL.get('snapshot'):devices.attach(LOCAL['snapshot'])
                    return self.respond(result)
                except line_assign.LineError as exc:raise AppError(str(exc),exc.status)
            if route.startswith('/api/alerts/'):
                try:
                    action=route.removeprefix('/api/alerts/')
                    if action=='clear':
                        cleared=alerts.clear(body);view=alerts.view();view['result']={'cleared':cleared};return self.respond(view)
                    if action=='settings':
                        alerts.save_settings(body);return self.respond(alerts.view())
                except alerts.AlertError as exc:raise AppError(str(exc),exc.status)
                raise AppError('Ruta no disponible.',404)
            if route.startswith('/api/schedules/'):
                action=route.removeprefix('/api/schedules/')
                try:
                    if action=='save':
                        scheduled_tasks.save(body)
                    elif action=='delete':
                        scheduled_tasks.delete(body)
                    elif action=='group-save':
                        scheduled_tasks.save_group(body)
                    elif action=='group-delete':
                        scheduled_tasks.delete_group(body)
                    elif action=='run':
                        task=scheduled_tasks.get(body.get('id'))
                        if str(body.get('confirm','')).strip().upper()!='EJECUTAR':raise scheduled_tasks.TaskError('Para ejecutar ahora escribe EJECUTAR.')
                        scheduled_tasks.run_async(task,'manual',SCHED_CTX)
                        time.sleep(1.5)
                        view=scheduled_tasks.view(SCHED_CTX);view['result']={'summary':'Tarea en marcha. El resultado aparecerá en el historial.'}
                        return self.respond(view)
                    elif action=='preview':
                        kind=body.get('kind','olt_cleanup')
                        if kind=='onu_reboot':
                            params=scheduled_tasks.clean_params('onu_reboot',body.get('params'))
                            return self.respond(scheduled_tasks.reboot_targets(params,devices,LOCAL.get('snapshot')))
                        params=scheduled_tasks.clean_params('olt_cleanup',body.get('params'))
                        return self.respond(scheduled_tasks.cleanup_candidates(params,devices,LOCAL.get('snapshot')))
                    else:raise AppError('Ruta no disponible.',404)
                except scheduled_tasks.TaskError as exc:
                    raise AppError(str(exc),exc.status)
                return self.respond(scheduled_tasks.view(SCHED_CTX))
            if route.startswith('/api/devices/'):
                action=route.removeprefix('/api/devices/')
                try:
                    if action=='connect':return self.respond(devices.connect(str(body.get('kind')),body))
                    if action=='disconnect':return self.respond(devices.disconnect(str(body.get('kind'))))
                    if action=='olt/reboot-onu':
                        if str(body.get('confirm','')).strip()!=str(body.get('onu_id','')).strip():raise devices.DeviceError('Para confirmar, escribe exactamente el ID de la ONU.')
                        with devices.STATE['lock']:return self.respond(devices.reboot_onu(body.get('onu_id')))
                    if action=='olt/delete-onu':
                        with devices.STATE['lock']:return self.respond(devices.delete_onu(body.get('onu_id'),body.get('confirm'),body.get('save') is not False))
                    if action=='refresh':
                        last=(devices.STATE.get('olt') or {}).get('updated_at') or 0
                        return self.respond(devices.view() if time.time()-last<15 else devices.poll(main_get()))
                except devices.DeviceError as exc:raise AppError(str(exc),502)
                raise AppError('Ruta no disponible.',404)
            if route=='/api/plans/save':
                with sess['lock']:
                    config=sess.get('router')
                    if not config: raise AppError('Conecta la RB para seleccionar sus perfiles.',409)
                    try:
                        values=body.get('plan',{})
                        if isinstance(values,dict) and str(values.get('id','')).startswith('queue-'):
                            queue_plans.save(config,values,router_get,router_mutate)
                            try:sess['snapshot']=snapshot(config,sess.get('snapshot'))
                            except AppError:pass
                            return self.respond(plan_catalog.catalog())
                        profiles=router_get(config,'ppp/profile',['name'])
                        return self.respond(plan_catalog.save(body,config['host'],[p['name'] for p in profiles]))
                    except plan_catalog.PlanError as exc:
                        raise AppError(str(exc),exc.status)
            if route=='/api/clients/location':
                with sess['lock']:
                    result=sess.get('snapshot')
                    if not result or not sess.get('router'):raise AppError('Conecta la RB para identificar al cliente.',409)
                    client=next((c for c in result['clients'] if c['id']==body.get('id')),None)
                    if not client:raise AppError('El cliente ya no está en la consulta actual. Actualiza la lista.',409)
                    try:location=client_contacts.set_location(result['host'],client['id'],body)
                    except client_contacts.ContactError as exc:raise AppError(str(exc),exc.status)
                    client['location']=location
                    return self.respond({'location':location})
            if route=='/api/clients/contact':
                with sess['lock']:
                    result=sess.get('snapshot')
                    if not result or not sess.get('router'):raise AppError('Conecta la RB para identificar al cliente.',409)
                    client=next((c for c in result['clients'] if c['id']==body.get('id')),None)
                    if not client:raise AppError('El cliente ya no está en la consulta actual. Actualiza la lista.',409)
                    try:contact=client_contacts.save(result['host'],client['id'],body)
                    except client_contacts.ContactError as exc:raise AppError(str(exc),exc.status)
                    client['contact']=contact
                    return self.respond({'contact':contact})
            if route.startswith('/api/clients/'):

                with sess['lock']:
                    if not sess.get('router'):
                        raise AppError('Conecta tu RB primero.',409)
                    selected=None
                    target_client=None
                    suspension_base=None
                    suspension_variant=None
                    if 'plan_id' in body:
                        if route not in ('/api/clients/create','/api/clients/update'):
                            raise AppError('La asignación de plan requiere crear o editar un cliente.')
                        if body['plan_id']:
                            try: selected=plan_catalog.selected_plan(body['plan_id'],body.get('plan_revision'),sess['router']['host'])
                            except plan_catalog.PlanError as exc: raise AppError(str(exc),exc.status)
                            if not isinstance(body.get('fields'),dict): raise AppError('Campos no válidos.')
                            target_client=next((c for c in (sess.get('snapshot') or {}).get('clients',[]) if c['id']==body.get('id')),None)
                            if selected.get('binding_kind')=='suspension':
                                if route!='/api/clients/update' or not target_client:raise AppError('El plan No Internet se asigna desde la ficha de una cuenta existente.',409)
                                if body['fields'].get('disabled')=='true':raise AppError('No Internet conserva la cuenta habilitada; no selecciones Deshabilitada.')
                                try:suspension_base,suspension_variant=suspension_plan.prepare(sess['router'],target_client,router_get,router_mutate)
                                except plan_catalog.PlanError as exc:raise AppError(str(exc),exc.status)
                                body['fields']={**body['fields'],'profile':suspension_variant}
                            elif selected.get('binding_kind')=='queue':
                                if route=='/api/clients/create':
                                    # Cliente nuevo: necesita IP fija; se crea en el perfil sin límite y luego su cola.
                                    new_ip=str(body['fields'].get('remote-address','')).strip()
                                    target_client={'username':str(body['fields'].get('name','')),'profile':body['fields'].get('profile') or 'default','account':{'remote-address':new_ip},'new':True}
                                    if not queue_plans.fixed_ip(target_client):raise AppError('Para asignar un plan a un cliente nuevo, ponle una IP fija (IP remota).',409)
                                    try:body['fields']={**body['fields'],'profile':queue_plans.ensure_plan_profile(sess['router'],target_client,router_get,router_mutate)}
                                    except plan_catalog.PlanError as exc:raise AppError(str(exc),exc.status)
                                elif route!='/api/clients/update':raise AppError('Ruta no válida para planes.',409)
                                else:target_client=next((c for c in (sess.get('snapshot') or {}).get('clients',[]) if c['id']==body.get('id')),None)
                                if not target_client:raise AppError('No encontré la cuenta. Actualiza e inténtalo de nuevo.',409)
                                if target_client.get('new'):pass
                                elif target_client.get('queue_binding'):
                                    if not isinstance(body.get('queue_version'),str):raise AppError('Actualiza la ficha del cliente antes de cambiar el plan.',409)
                                    body['fields']={**body['fields'],'profile':suspension_plan.original(sess['router']['host'],target_client)}
                                else:
                                    # Sin cola propia (velocidad por perfil): se le crea su cola y pasa a un perfil sin límite.
                                    if not queue_plans.fixed_ip(target_client):raise AppError('Este cliente no tiene IP fija: ponle una IP fija para poder asignarle un plan.',409)
                                    try:plan_profile=queue_plans.ensure_plan_profile(sess['router'],target_client,router_get,router_mutate)
                                    except plan_catalog.PlanError as exc:raise AppError(str(exc),exc.status)
                                    body['fields']={**body['fields'],'profile':plan_profile}
                            else:body['fields']={**body['fields'],'profile':selected['profile']}
                    try:
                        message=perform(sess['router'],route.removeprefix('/api/clients/'),body,router_get,router_mutate)
                    except ClientError as exc:
                        raise AppError(str(exc),exc.status)
                    try:
                        if selected and selected.get('binding_kind')=='suspension':
                            suspension_plan.mark(sess['router']['host'],target_client,suspension_base,suspension_variant)
                            suspension_plan.reconnect(sess['router'],body['fields'].get('name',target_client['username']),router_get,router_mutate,purge=True,fixed=target_client.get('account',{}).get('remote-address'))
                            message='Plan No Internet aplicado. La cuenta permanece habilitada; su sesión se reinicia para activar el bloqueo.'
                        elif selected and target_client and target_client.get('suspended'):
                            suspension_plan.clear(sess['router']['host'],target_client['id'])
                        if selected and selected.get('binding_kind')=='queue':
                            try:
                                if target_client.get('queue_binding'):queue_plans.apply_to_client(sess['router'],target_client,selected,body.get('queue_version'),router_get,router_mutate)
                                elif target_client.get('new'):
                                    queue_plans.create_queue(sess['router'],target_client,selected,router_get,router_mutate)
                                    message='Cliente creado con su plan: se creó su cola en la RB.'
                                else:
                                    queue_plans.create_queue(sess['router'],target_client,selected,router_get,router_mutate)
                                    suspension_plan.reconnect(sess['router'],body['fields'].get('name',target_client['username']),router_get,router_mutate)
                                    message='Plan aplicado: se creó su cola en la RB y su conexión se reinició unos segundos para tomar la nueva velocidad.'
                            except plan_catalog.PlanError as exc:raise AppError(str(exc),exc.status)
                        if selected and selected.get('binding_kind')!='suspension' and target_client and target_client.get('suspended'):
                            suspension_plan.reconnect(sess['router'],body['fields'].get('name',target_client['username']),router_get,router_mutate)
                        result=snapshot(sess['router'],sess.get('snapshot'))
                        if 'plan_id' in body:
                            client=next((c for c in result['clients'] if (c['id']==body.get('id') if body.get('id') else c['username']==body.get('fields',{}).get('name'))),None)
                            if not client: raise AppError('La RB cambió, pero no se pudo identificar la cuenta para guardar su plan comercial.',502)
                            if selected and selected.get('binding_kind') in ('queue','suspension'):pass
                            elif selected: plan_catalog.assign(result['host'],client['id'],client['username'],selected)
                            else: plan_catalog.unassign(result['host'],client['id'])
                            result=plan_catalog.enrich(result)
                        sess['snapshot']=result
                        return self.respond({'ok':True,'message':message,'snapshot':result})
                    except (AppError,plan_catalog.sqlite3.Error) as exc:
                        return self.respond({'ok':True,'message':message,'refresh_error':'La cuenta se guardó en la RB, pero no se pudo completar el plan: '+str(exc)+' Actualiza y verifica el plan antes de continuar.','snapshot':None})
            if route in ('/api/router/connect', '/api/router/refresh', '/api/router/disconnect'):
                LOCAL['last_error'] = ''
                with sess['lock']:
                    if route == '/api/router/disconnect':
                        try:connection_vault.forget()
                        except connection_vault.VaultError as exc:raise AppError(str(exc),500)
                        sess.pop('router', None)
                        sess.pop('snapshot', None)
                        return self.respond({'ok': True})
                    if route.endswith('/connect'):
                        if not body.get('password') and connection_vault.exists():
                            # Reuse the saved password (never sent to the browser) to change host or options.
                            try:saved=connection_vault.load()
                            except connection_vault.VaultError as exc:raise AppError(str(exc),500)
                            user=str(body.get('username') or '').strip() or saved['username']
                            if user!=saved['username']:raise AppError('Para usar otro usuario escribe su contraseña.')
                            body={**body,'username':user,'password':saved['password'],'ca':body.get('ca') or saved.get('ca','')}
                        config = router_config(body)
                        result = snapshot(config)
                        try:
                            if body.get('remember_connection') is True:connection_vault.save(config)
                            else:connection_vault.forget()
                        except connection_vault.VaultError as exc:raise AppError(str(exc),500)
                        sess['router'], sess['snapshot'] = config, result
                    else:
                        if not sess.get('router'):
                            raise AppError('Conecta tu RB primero.', 409)
                        last = sess.get('snapshot')
                        if last and time.time()-last['updated_at'] < 5:
                            return self.respond({'snapshot': last})
                        result = snapshot(sess['router'], last)
                        sess['snapshot'] = result
                    return self.respond({'snapshot': result})
            raise AppError('Ruta no disponible.', 404)
        except AppError as exc:
            if self.path.startswith('/api/router/'):
                LOCAL['last_error'] = str(exc)
            self.respond({'error': str(exc)}, exc.status)
        except Exception:
            self.respond({'error': 'No se pudo completar la operación local. Revisa la configuración e inténtalo otra vez.'}, 500)


def sched_mutate(method,path,body):
    config=LOCAL.get('router')
    if not config:raise scheduled_tasks.TaskError('La RB principal no está conectada.',409)
    try:return router_mutate(config,method,path,body)
    except AppError as exc:
        if path=='system/reboot' and exc.status==403:raise scheduled_tasks.TaskError('La RB rechazó el reinicio: el usuario de RecordNet necesita el permiso «reboot» (además de «write»).',403)
        if path=='system/reboot' and exc.status==502:return None  # al reiniciar, la RB corta la conexión: es lo esperado
        raise


SCHED_CTX={'devices':devices,'snapshot':lambda:LOCAL.get('snapshot'),'mutate':sched_mutate,'lock':devices.STATE['lock']}
ACCESS_CTX={'get':lambda path,fields:router_get(LOCAL['router'],path,fields),'mutate':lambda m,p,b=None:router_mutate(LOCAL['router'],m,p,b)}
LINE_CTX={'devices':devices,'snapshot':lambda:LOCAL.get('snapshot'),'get':lambda path,fields:router_get(LOCAL['router'],path,fields),'mutate':lambda m,p,b:router_mutate(LOCAL['router'],m,p,b)}
CUT_CTX={**LINE_CTX,'connected':lambda:bool(LOCAL.get('router'))}
ALERT_CTX={'devices':devices,'snapshot':lambda:LOCAL.get('snapshot'),'connected':lambda:bool(LOCAL.get('router')),'billing_error':lambda:billing_worker.LAST_ERROR}


def main_get():
    config=LOCAL.get('router')
    return (lambda path,fields:router_get(config,path,fields)) if config else None


FW_RULE_FIELDS=['.id','chain','action','src-address-list','dst-address-list','in-interface','out-interface','in-interface-list','out-interface-list','src-address','dst-address','protocol','dst-port','connection-state','new-routing-mark','routing-mark','to-addresses','comment','disabled','dynamic','invalid','bytes','packets']

def firewall_view(config):
    """Solo lectura: reglas con contadores, listas de direcciones y listas de interfaces, y qué reglas usan cada lista."""
    out={'rules':{}}
    for kind in ('filter','nat','mangle','raw'):
        out['rules'][kind]=router_get(config,f'ip/firewall/{kind}',FW_RULE_FIELDS)
    entries=router_get(config,'ip/firewall/address-list',['list','disabled','dynamic'])
    lists={}
    for e in entries:
        item=lists.setdefault(e.get('list',''),{'entries':0,'disabled':0,'dynamic':0,'used_by':[]})
        item['entries']+=1;item['disabled']+=e.get('disabled')=='true';item['dynamic']+=e.get('dynamic')=='true'
    ifaces={}
    for m in router_get(config,'interface/list/member',['list','interface','disabled']):
        ifaces.setdefault(m.get('list',''),{'members':[],'used_by':[]})['members'].append(m.get('interface',''))
    for l in router_get(config,'interface/list',['name','builtin']):
        ifaces.setdefault(l.get('name',''),{'members':[],'used_by':[]})['builtin']=l.get('builtin')=='true'
    for kind,rows in out['rules'].items():
        for r in rows:
            ref=f"{kind} {r.get('chain','')} {r.get('comment','') or r.get('action','')}"+(' (deshabilitada)' if r.get('disabled')=='true' else '')
            for k in ('src-address-list','dst-address-list'):
                if r.get(k):lists.setdefault(r[k].lstrip('!'),{'entries':0,'disabled':0,'dynamic':0,'used_by':[]})['used_by'].append(ref)
            for k in ('in-interface-list','out-interface-list'):
                if r.get(k):ifaces.setdefault(r[k].lstrip('!'),{'members':[],'used_by':[]})['used_by'].append(ref)
    for r in router_get(config,'ppp/profile',['name','address-list']):
        if r.get('address-list'):lists.setdefault(r['address-list'],{'entries':0,'disabled':0,'dynamic':0,'used_by':[]})['used_by'].append('perfil PPP '+r.get('name',''))
    out['address_lists']=lists;out['interface_lists']=ifaces
    return out

def restore_connection():
    """Called at startup and on retry; no secret is returned by the API."""
    with LOCAL['lock']:
        if LOCAL.get('router') or not connection_vault.exists():return False
        LOCAL['reconnecting']=True
        try:
            body=connection_vault.load()
            config=router_config(body)
            result=snapshot(config)
            LOCAL['router'],LOCAL['snapshot']=config,result
            LOCAL['last_error']=''
            return True
        except connection_vault.VaultError as exc:LOCAL['last_error']=str(exc)
        except Exception:LOCAL['last_error']='No se pudo reconectar a la RB guardada. Se reintentará automáticamente; revisa la red, el certificado o actualiza las credenciales.'
        finally:LOCAL['reconnecting']=False
    return False

def start_reconnection():
    def loop():
        while True:
            restore_connection()
            time.sleep(30)
    threading.Thread(target=loop,daemon=True,name='recordnet-reconnection').start()


def main():
    global ORIGIN
    parser = argparse.ArgumentParser(description='Nexo local · consulta MikroTik por HTTPS')
    parser.add_argument('--port', type=int, default=int(os.environ.get('RECORDNET_PORT', 5176)))
    parser.add_argument('--bind', default=os.environ.get('RECORDNET_BIND', '127.0.0.1'), help='IP donde escucha (por ejemplo, la IP de la VPN)')
    args = parser.parse_args()
    bind = str(ipaddress.IPv4Address(args.bind))
    ORIGIN = f'http://{bind}:{args.port}'
    server = ThreadingHTTPServer((bind, args.port), Handler)
    print(f'RecordNet: {ORIGIN}', flush=True)
    print('Solo este equipo.' if bind == '127.0.0.1' else f'Escuchando solo en {bind}: accesible únicamente por la VPN.', flush=True)
    start_reconnection()
    billing_worker.start(LOCAL,snapshot,router_get,router_mutate)
    devices.start(main_get)
    scheduled_tasks.start(SCHED_CTX)
    alerts.start(ALERT_CTX)
    line_assign.start(LINE_CTX)
    service_cuts.start(CUT_CTX)
    notice_page.start(lambda:LOCAL.get('snapshot'),int(os.environ.get('RECORDNET_NOTICE_PORT',8090)))
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
        LOCAL.clear()

if __name__ == '__main__':
    main()
