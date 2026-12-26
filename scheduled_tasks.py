"""Tareas programadas sobre los equipos: limpieza de ONUs apagadas en la OLT y reinicio de la RB.

Reglas de seguridad:
- Todo se crea desactivado; el operador ve una vista previa antes de activar.
- La limpieza de ONUs nunca borra más de `max_per_run` por ejecución, salta las ONUs enlazadas a una
  cuenta PPPoE existente (salvo que el operador lo cambie) y no actúa con datos de la OLT viejos.
- El reinicio de la RB guarda la siguiente fecha ANTES de reiniciar, para no entrar en bucle.
- Cada ejecución queda en el historial.
"""
import json
import re
import threading
import time
from datetime import datetime, timedelta
from zoneinfo import ZoneInfo

import plan_catalog as store

TZ = ZoneInfo('America/Santo_Domingo')
KINDS = {
    'olt_cleanup': 'Eliminar ONUs fuera de línea',
    'rb_reboot': 'Reiniciar la RB principal',
    'onu_reboot': 'Reiniciar ONUs',
}
AVAILABLE = {'olt_cleanup', 'rb_reboot', 'onu_reboot'}
FREQS = ('daily', 'weekly', 'monthly')
MAX_OLT_AGE = 600  # s: datos de la OLT más viejos que esto no sirven para borrar


class TaskError(Exception):
    def __init__(self, message, status=400):
        super().__init__(message); self.status = status


def setup(con):
    con.executescript('''CREATE TABLE IF NOT EXISTS scheduled_tasks(id INTEGER PRIMARY KEY AUTOINCREMENT,kind TEXT NOT NULL,name TEXT NOT NULL,enabled INTEGER NOT NULL DEFAULT 0,params TEXT NOT NULL,schedule TEXT NOT NULL,next_run REAL,last_run REAL,last_status TEXT,created REAL NOT NULL,updated REAL NOT NULL);
    CREATE TABLE IF NOT EXISTS scheduled_runs(id INTEGER PRIMARY KEY AUTOINCREMENT,task_id INTEGER NOT NULL,started REAL NOT NULL,finished REAL,status TEXT NOT NULL,trigger TEXT NOT NULL,summary TEXT NOT NULL DEFAULT '',details TEXT NOT NULL DEFAULT '[]');
    CREATE TABLE IF NOT EXISTS onu_groups(id INTEGER PRIMARY KEY AUTOINCREMENT,name TEXT NOT NULL UNIQUE,targets TEXT NOT NULL,created REAL NOT NULL,updated REAL NOT NULL);''')


# ---------------------------------------------------------------- validación y horario
def clean_schedule(raw):
    if not isinstance(raw, dict):
        raise TaskError('Horario no válido.')
    freq = raw.get('freq')
    hour, minute = raw.get('hour'), raw.get('minute', 0)
    if freq not in FREQS or type(hour) is not int or type(minute) is not int or not 0 <= hour <= 23 or not 0 <= minute <= 59:
        raise TaskError('Elige frecuencia y hora válidas.')
    out = {'freq': freq, 'hour': hour, 'minute': minute}
    if freq == 'weekly':
        wd = raw.get('weekday')
        if type(wd) is not int or not 0 <= wd <= 6:
            raise TaskError('Elige el día de la semana.')
        out['weekday'] = wd
    if freq == 'monthly':
        day = raw.get('day')
        if type(day) is not int or not 1 <= day <= 28:
            raise TaskError('El día del mes debe estar entre 1 y 28.')
        out['day'] = day
    return out


def clean_params(kind, raw):
    raw = raw if isinstance(raw, dict) else {}
    if kind == 'olt_cleanup':
        days, cap, skip = raw.get('offline_days', 30), raw.get('max_per_run', 10), raw.get('skip_linked', True)
        if type(days) is not int or not 1 <= days <= 365:
            raise TaskError('Los días fuera de línea deben estar entre 1 y 365.')
        if type(cap) is not int or not 1 <= cap <= 50:
            raise TaskError('El máximo por ejecución debe estar entre 1 y 50.')
        if type(skip) is not bool:
            raise TaskError('Opción no válida.')
        return {'offline_days': days, 'max_per_run': cap, 'skip_linked': skip}
    if kind == 'onu_reboot':
        scope, pons, targets, gap = raw.get('scope', 'all'), raw.get('pons', []), raw.get('targets', []), raw.get('spacing', 3)
        group = raw.get('group')
        if scope not in ('all', 'pon', 'list', 'group'):
            raise TaskError('Alcance no válido.')
        if scope == 'group' and (type(group) is not int or group < 1):
            raise TaskError('Elige un grupo de clientes.')
        if not isinstance(pons, list) or any(type(x) is not int or not 1 <= x <= 16 for x in pons):
            raise TaskError('Elige PON válidos.')
        if not isinstance(targets, list) or len(targets) > 300 or any(not isinstance(x, str) or not re.fullmatch(r'[\w.:/@-]{1,64}', x.strip()) for x in targets):
            raise TaskError('La lista tiene ONUs o usuarios no válidos (máximo 300).')
        if scope == 'pon' and not pons:
            raise TaskError('Elige al menos un PON.')
        if scope == 'list' and not targets:
            raise TaskError('Marca al menos una ONU o un cliente.')
        if type(gap) is not int or not 0 <= gap <= 60:
            raise TaskError('La pausa entre reinicios debe estar entre 0 y 60 segundos.')
        out = {'scope': scope, 'pons': sorted(set(pons)), 'targets': list(dict.fromkeys(x.strip() for x in targets)), 'spacing': gap}
        if scope == 'group':
            out['group'] = group
        return out
    return {}


def next_run(schedule, after):
    """Primera fecha programada estrictamente posterior a `after` (epoch)."""
    base = datetime.fromtimestamp(after, TZ)
    cand = base.replace(hour=schedule['hour'], minute=schedule['minute'], second=0, microsecond=0)
    for _ in range(400):
        ok = cand.timestamp() > after
        if schedule['freq'] == 'weekly':
            ok = ok and cand.weekday() == schedule['weekday']
        if schedule['freq'] == 'monthly':
            ok = ok and cand.day == schedule['day']
        if ok:
            return cand.timestamp()
        cand = (cand + timedelta(days=1)).replace(hour=schedule['hour'], minute=schedule['minute'])
    raise TaskError('No se pudo calcular la próxima ejecución.')


# ---------------------------------------------------------------- CRUD
def row_dict(r):
    d = dict(r); d['params'] = json.loads(d['params']); d['schedule'] = json.loads(d['schedule']); d['label'] = KINDS.get(d['kind'], d['kind'])
    return d


def save(body, now=None):
    now = now or time.time()
    kind = body.get('kind')
    if kind not in KINDS:
        raise TaskError('Tipo de tarea no válido.')
    if kind not in AVAILABLE:
        raise TaskError('Esta tarea todavía no está disponible.', 409)
    name = str(body.get('name') or KINDS[kind]).strip()[:80] or KINDS[kind]
    enabled = body.get('enabled', False)
    if type(enabled) is not bool:
        raise TaskError('Estado no válido.')
    schedule = clean_schedule(body.get('schedule'))
    params = clean_params(kind, body.get('params'))
    if params.get('scope') == 'group':
        get_group(params['group'])
    nxt = next_run(schedule, now) if enabled else None
    with store.db() as con:
        setup(con)
        tid = body.get('id')
        if tid is not None:
            if type(tid) is not int or not con.execute('SELECT 1 FROM scheduled_tasks WHERE id=? AND kind=?', (tid, kind)).fetchone():
                raise TaskError('La tarea ya no existe.', 404)
            con.execute('UPDATE scheduled_tasks SET name=?,enabled=?,params=?,schedule=?,next_run=?,updated=? WHERE id=?', (name, int(enabled), json.dumps(params), json.dumps(schedule), nxt, now, tid))
        else:
            con.execute('INSERT INTO scheduled_tasks(kind,name,enabled,params,schedule,next_run,created,updated) VALUES(?,?,?,?,?,?,?,?)', (kind, name, int(enabled), json.dumps(params), json.dumps(schedule), nxt, now, now))


def delete(body):
    tid = body.get('id')
    if type(tid) is not int:
        raise TaskError('Tarea no válida.')
    with store.db() as con:
        setup(con); con.execute('DELETE FROM scheduled_tasks WHERE id=?', (tid,))


def get(tid):
    with store.db() as con:
        setup(con); r = con.execute('SELECT * FROM scheduled_tasks WHERE id=?', (tid,)).fetchone()
    if not r:
        raise TaskError('La tarea ya no existe.', 404)
    return row_dict(r)


# ---------------------------------------------------------------- grupos de clientes (para el reinicio de ONUs)
def group_dict(r):
    d = dict(r); d['targets'] = json.loads(d['targets']); return d


def clean_targets(raw):
    if not isinstance(raw, list) or not raw or len(raw) > 300 or any(not isinstance(x, str) or not re.fullmatch(r'[\w.:/@-]{1,64}', x.strip()) for x in raw):
        raise TaskError('Marca entre 1 y 300 ONUs o clientes válidos.')
    return list(dict.fromkeys(x.strip() for x in raw))


def groups():
    with store.db() as con:
        setup(con)
        return [group_dict(r) for r in con.execute('SELECT * FROM onu_groups ORDER BY name COLLATE NOCASE')]


def get_group(gid):
    with store.db() as con:
        setup(con); r = con.execute('SELECT * FROM onu_groups WHERE id=?', (gid,)).fetchone()
    if not r:
        raise TaskError('El grupo ya no existe.', 404)
    return group_dict(r)


def save_group(body, now=None):
    now = now or time.time()
    name = str(body.get('name') or '').strip()[:60]
    if not name:
        raise TaskError('Escribe un nombre para el grupo.')
    targets = clean_targets(body.get('targets'))
    gid = body.get('id')
    with store.db() as con:
        setup(con)
        clash = con.execute('SELECT id FROM onu_groups WHERE name=? COLLATE NOCASE', (name,)).fetchone()
        if clash and clash['id'] != gid:
            raise TaskError('Ya existe un grupo con ese nombre.', 409)
        if gid is not None:
            if type(gid) is not int or not con.execute('SELECT 1 FROM onu_groups WHERE id=?', (gid,)).fetchone():
                raise TaskError('El grupo ya no existe.', 404)
            con.execute('UPDATE onu_groups SET name=?,targets=?,updated=? WHERE id=?', (name, json.dumps(targets), now, gid))
        else:
            gid = con.execute('INSERT INTO onu_groups(name,targets,created,updated) VALUES(?,?,?,?)', (name, json.dumps(targets), now, now)).lastrowid
    return gid


def delete_group(body):
    gid = body.get('id')
    if type(gid) is not int:
        raise TaskError('Grupo no válido.')
    with store.db() as con:
        setup(con)
        users = [r['name'] for r in con.execute("SELECT name,params FROM scheduled_tasks WHERE kind='onu_reboot'") if json.loads(r['params']).get('scope') == 'group' and json.loads(r['params']).get('group') == gid]
        if users:
            raise TaskError('Lo usan estas tareas: ' + ', '.join(users) + '. Cámbialas antes de eliminar el grupo.', 409)
        con.execute('DELETE FROM onu_groups WHERE id=?', (gid,))


# ---------------------------------------------------------------- lógica de cada tarea
def cleanup_candidates(params, devices, snapshot, now=None):
    """ONUs que la limpieza borraría ahora mismo, más las que se saltan y por qué."""
    now = now or time.time()
    entry = devices.STATE.get('olt') or {}
    data = entry.get('data') or {}
    if not data:
        raise TaskError('La OLT no tiene datos. Conéctala primero.', 409)
    stale = now - (entry.get('updated_at') or 0) > MAX_OLT_AGE
    accounts = {c['username']: c for c in (snapshot or {}).get('clients', [])}
    linked = {}
    for user, link in (devices.load_links() or {}).items():
        if user in accounts and accounts[user].get('enabled') is not False:
            linked.setdefault(link.get('onu'), []).append(user)
    limit = params['offline_days'] * 86400
    ready, skipped, waiting = [], [], []
    for onu in sorted(data.get('onus', []), key=lambda o: (o['pon'], o['onu'])):
        if onu.get('online'):
            continue
        since = devices.offline_since(onu)
        item = {'id': onu['id'], 'mac': onu.get('mac'), 'since': since, 'days': round((now - since) / 86400, 1) if since else None,
                'clients': linked.get(onu['id'], [])}
        if not since or now - since < limit:
            waiting.append(item)
        elif params['skip_linked'] and item['clients']:
            item['reason'] = 'Enlazada a ' + ', '.join(item['clients']); skipped.append(item)
        else:
            ready.append(item)
    return {'ready': ready[:params['max_per_run']], 'over_limit': max(0, len(ready) - params['max_per_run']), 'skipped': skipped,
            'waiting': len(waiting), 'stale': stale, 'tracking_since': min(devices.load_offline().values(), default=None)}


def reboot_targets(params, devices, snapshot):
    """ONUs en línea que el reinicio alcanzaría, y las que no se encontraron o están apagadas."""
    onus = ((devices.STATE.get('olt') or {}).get('data') or {}).get('onus', [])
    by_id = {o['id']: o for o in onus}
    missing, chosen = [], []
    if params['scope'] == 'all':
        chosen = list(onus)
    elif params['scope'] == 'pon':
        chosen = [o for o in onus if o['pon'] in params['pons']]
    else:
        targets = params['targets']
        if params['scope'] == 'group':
            try:
                targets = get_group(params.get('group'))['targets']
            except TaskError:
                return {'ready': [], 'offline': [], 'missing': ['(el grupo ya no existe)']}
        by_user = {c['username'].lower(): (c.get('onu') or {}).get('id') for c in (snapshot or {}).get('clients', [])}
        for t in targets:
            oid = t if t in by_id else by_user.get(t.lower())
            if oid in by_id:
                chosen.append(by_id[oid])
            else:
                missing.append(t)
    seen, ready, offline = set(), [], []
    for o in chosen:
        if o['id'] in seen:
            continue
        seen.add(o['id'])
        (ready if o.get('online') else offline).append({'id': o['id'], 'mac': o.get('mac')})
    return {'ready': ready, 'offline': offline, 'missing': missing}


def run_onu_reboot(task, ctx):
    plan = reboot_targets(task['params'], ctx['devices'], ctx['snapshot']())
    lock = ctx.get('lock') or threading.Lock()
    done, details = 0, []
    for i, item in enumerate(plan['ready']):
        try:
            with lock:
                ctx['devices'].reboot_onu(item['id'])
            done += 1; details.append({'onu': item['id'], 'mac': item['mac'], 'result': 'reiniciada'})
        except Exception as exc:
            details.append({'onu': item['id'], 'mac': item['mac'], 'result': 'error: ' + str(exc)[:200]})
        if i < len(plan['ready']) - 1:
            time.sleep(task['params']['spacing'])
    for item in plan['offline']:
        details.append({'onu': item['id'], 'mac': item['mac'], 'result': 'fuera de línea, no se reinició'})
    for t in plan['missing']:
        details.append({'onu': t, 'result': 'no encontrada'})
    summary = f'{done} ONU(s) reiniciada(s)' + (f", {len(plan['offline'])} apagada(s)" if plan['offline'] else '') + (f", {len(plan['missing'])} no encontrada(s)" if plan['missing'] else '')
    return ('ok' if done == len(plan['ready']) and not plan['missing'] else 'partial' if done else 'error'), summary, details


def run_cleanup(task, devices, snapshot, lock=None):
    preview = cleanup_candidates(task['params'], devices, snapshot)
    if preview['stale']:
        raise TaskError('Los datos de la OLT tienen más de 10 minutos; no se borra nada.', 409)
    done, details = 0, []
    for item in preview['ready']:
        try:
            # Guardar la configuración solo con la última, para no escribir la flash de la OLT en cada una.
            last = item is preview['ready'][-1]
            with (lock or threading.Lock()):
                devices.delete_onu(item['id'], item['id'], save=last)
            done += 1; details.append({'onu': item['id'], 'mac': item['mac'], 'result': 'eliminada'})
        except Exception as exc:
            details.append({'onu': item['id'], 'mac': item['mac'], 'result': 'error: ' + str(exc)[:200]})
    summary = f"{done} ONU(s) eliminada(s)" + (f", {len(preview['skipped'])} enlazada(s) a clientes se saltaron" if preview['skipped'] else '') + (f", {preview['over_limit']} quedan para la próxima" if preview['over_limit'] else '')
    return ('ok' if done == len(preview['ready']) else 'partial'), summary, details


def run_reboot(mutate):
    if not mutate:
        raise TaskError('La RB principal no está conectada.', 409)
    mutate('POST', 'system/reboot', {})
    return 'ok', 'Orden de reinicio enviada a la RB.', []


def execute(task, trigger, ctx, now=None):
    """Ejecuta una tarea y la registra. `ctx`: devices, snapshot(), mutate."""
    now = now or time.time()
    with store.db() as con:
        setup(con)
        nxt = next_run(task['schedule'], now) if task['enabled'] else None
        # La fecha siguiente se guarda antes de actuar (crítico para el reinicio de la RB).
        con.execute('UPDATE scheduled_tasks SET last_run=?,next_run=?,last_status=? WHERE id=?', (now, nxt, 'running', task['id']))
        run_id = con.execute('INSERT INTO scheduled_runs(task_id,started,status,trigger) VALUES(?,?,?,?)', (task['id'], now, 'running', trigger)).lastrowid
    try:
        if task['kind'] == 'olt_cleanup':
            status, summary, details = run_cleanup(task, ctx['devices'], ctx['snapshot'](), ctx.get('lock'))
        elif task['kind'] == 'onu_reboot':
            status, summary, details = run_onu_reboot(task, ctx)
        elif task['kind'] == 'rb_reboot':
            status, summary, details = run_reboot(ctx.get('mutate'))
        else:
            raise TaskError('Tarea no disponible.')
    except Exception as exc:
        status, summary, details = 'error', str(exc)[:300] or 'Error al ejecutar la tarea.', []
    with store.db() as con:
        setup(con)
        con.execute('UPDATE scheduled_runs SET finished=?,status=?,summary=?,details=? WHERE id=?', (time.time(), status, summary, json.dumps(details, ensure_ascii=False), run_id))
        con.execute('UPDATE scheduled_tasks SET last_status=? WHERE id=?', (status, task['id']))
    return {'status': status, 'summary': summary, 'details': details}


def due(now=None):
    now = now or time.time()
    with store.db() as con:
        setup(con)
        return [row_dict(r) for r in con.execute('SELECT * FROM scheduled_tasks WHERE enabled=1 AND next_run IS NOT NULL AND next_run<=? ORDER BY next_run', (now,))]


def view(ctx=None):
    with store.db() as con:
        setup(con)
        tasks = [row_dict(r) for r in con.execute('SELECT * FROM scheduled_tasks ORDER BY id')]
        runs = [dict(r) for r in con.execute('SELECT * FROM scheduled_runs ORDER BY id DESC LIMIT 100')]
    for r in runs:
        r['details'] = json.loads(r['details'] or '[]')
    for t in tasks:
        if t['kind'] == 'olt_cleanup' and ctx:
            try:
                t['preview'] = cleanup_candidates(t['params'], ctx['devices'], ctx['snapshot']())
            except TaskError as exc:
                t['preview'] = {'error': str(exc)}
        if t['kind'] == 'onu_reboot' and ctx:
            try:
                t['preview'] = reboot_targets(t['params'], ctx['devices'], ctx['snapshot']())
            except Exception:
                t['preview'] = {'error': 'Sin datos de la OLT.'}
    return {'tasks': tasks, 'runs': runs, 'groups': groups(), 'kinds': [{'kind': k, 'label': v, 'available': k in AVAILABLE} for k, v in KINDS.items()], 'now': time.time()}


RUNNING = set()


def run_async(task, trigger, ctx):
    """Ejecuta en segundo plano (los reinicios en serie pueden tardar minutos)."""
    if task['id'] in RUNNING:
        raise TaskError('Esta tarea ya se está ejecutando.', 409)
    RUNNING.add(task['id'])
    def work():
        try:
            execute(task, trigger, ctx)
        finally:
            RUNNING.discard(task['id'])
    threading.Thread(target=work, daemon=True, name=f'recordnet-task-{task["id"]}').start()


def start(ctx, lock=None):
    def loop():
        while True:
            try:
                for task in due():
                    if task['id'] not in RUNNING:
                        run_async(task, 'programada', ctx)
            except Exception:
                pass
            time.sleep(30)
    threading.Thread(target=loop, daemon=True, name='recordnet-scheduled').start()
