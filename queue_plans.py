"""Plans discovered from dedicated static simple queues, with narrow rate updates."""
import hashlib
import ipaddress
import json
import re
import time
import uuid
import plan_catalog as store

FIELDS=['.id','name','target','max-limit','dynamic','disabled','parent']
PLAN_PROFILE='RecordNet-planes'   # perfil sin límite de velocidad: la velocidad la pone la cola del plan
QUEUE_COMMENT='RecordNet plan'
QUEUE_TYPE='fq-codel-rn/fq-codel-rn'   # mismo tipo que el resto de colas (menos paquetes perdidos)
PROFILE_COPY=['local-address','remote-address','dns-server','change-tcp-mss','only-one','address-list','use-encryption','use-compression']

def setup(con):
    con.executescript('''CREATE TABLE IF NOT EXISTS queue_plans(id TEXT PRIMARY KEY,name TEXT NOT NULL,host TEXT NOT NULL,rate_limit TEXT NOT NULL,price_cents INTEGER,currency TEXT NOT NULL DEFAULT 'DOP',active INTEGER NOT NULL DEFAULT 1,revision INTEGER NOT NULL DEFAULT 1,updated REAL NOT NULL);
    CREATE TABLE IF NOT EXISTS queue_bindings(host TEXT NOT NULL,client_id TEXT NOT NULL,username TEXT NOT NULL,queue_id TEXT NOT NULL,queue_name TEXT NOT NULL,target TEXT NOT NULL,plan_id TEXT NOT NULL REFERENCES queue_plans(id),PRIMARY KEY(host,client_id),UNIQUE(host,queue_id));
    CREATE TABLE IF NOT EXISTS queue_plan_events(id INTEGER PRIMARY KEY,plan_id TEXT NOT NULL,created REAL NOT NULL,event TEXT NOT NULL,details TEXT NOT NULL);''')

def rate_number(s):
    match=re.fullmatch(r'(\d+(?:\.\d+)?)([kKmMgG]?)',str(s))
    if not match:raise store.PlanError('Velocidad no válida.')
    n=float(match[1])*{'':1,'k':1000,'m':1000000,'g':1000000000}[match[2].lower()]
    if n<0 or n>10**12 or not n.is_integer():raise store.PlanError('Velocidad fuera de rango.')
    return int(n)

def rate_pair(s):
    parts=str(s).split('/')
    if len(parts)!=2:raise store.PlanError('Usa velocidad subida/descarga.')
    return '/'.join(str(rate_number(p)) for p in parts)

def rate_name(rate):
    up,down=[int(v)/1e6 for v in rate.split('/')]
    return f'{down:g} Mbps' if up==down else f'{down:g} Mbps ↓ / {up:g} Mbps ↑'

def fingerprint(q):return hashlib.sha256(json.dumps({k:q.get(k,'') for k in FIELDS},sort_keys=True).encode()).hexdigest()

def single_target(q):
    try:
        value=str(q.get('target',''))
        if ',' in value:return None
        network=ipaddress.ip_network(value if '/' in value else value+'/32')
        return str(network.network_address) if network.version==4 and network.prefixlen==32 else None
    except ValueError:return None

def discover(host,clients,queues):
    # Only a unique, dedicated, static queue is eligible; shared/dynamic queues stay untouched.
    eligible=[q for q in queues if str(q.get('dynamic','false')).lower()!='true' and single_target(q)]
    matches=[]
    for client in clients:
        if client.get('source')!='PPP Secrets':continue
        ips={s.strip() for s in str(client.get('address','')).split(',') if s.strip()}
        fixed=client.get('account',{}).get('remote-address','')
        if fixed:ips.add(fixed)
        candidates=[q for q in eligible if q.get('name')==client['username'] and (not ips or single_target(q) in ips)]
        if len(candidates)!=1:candidates=[q for q in eligible if single_target(q) in ips]
        if len(candidates)!=1:continue
        q=candidates[0]
        # Avoid binding a queue target also used by another account.
        if any(c['id']!=client['id'] and single_target(q) in {c.get('account',{}).get('remote-address',''),*str(c.get('address','')).replace(' ','').split(',')} for c in clients):continue
        try:rate=rate_pair(q.get('max-limit',''))
        except store.PlanError:continue
        matches.append((client,q,rate))
    with store.db() as con:
        setup(con)
        previous={r['client_id']:dict(r) for r in con.execute('SELECT b.*,p.rate_limit FROM queue_bindings b JOIN queue_plans p ON p.id=b.plan_id WHERE b.host=?',(host,))}
        con.execute('DELETE FROM queue_bindings WHERE host=?',(host,))
        for client,q,rate in matches:
            old=previous.get(client['id'])
            if old and old['queue_id']==q['.id'] and old['target']==str(q['target']) and old['queue_name']==q['name'] and old['rate_limit']==rate:
                pid=old['plan_id']
            else:
                plans=con.execute('SELECT * FROM queue_plans WHERE host=? AND rate_limit=? AND active=1',(host,rate)).fetchall()
                if len(plans)==1:pid=plans[0]['id']
                else:
                    pid='queue-'+str(uuid.uuid4())
                    con.execute('INSERT INTO queue_plans(id,name,host,rate_limit,updated) VALUES(?,?,?,?,?)',(pid,rate_name(rate),host,rate,time.time()))
            con.execute('INSERT INTO queue_bindings VALUES(?,?,?,?,?,?,?)',(host,client['id'],client['username'],q['.id'],q['name'],str(q['target']),pid))
    return catalog()

def catalog():
    with store.db() as con:
        setup(con)
        plans=[{**dict(p),'binding_kind':'queue','profile':'','price_pending':p['price_cents'] is None} for p in con.execute('SELECT * FROM queue_plans ORDER BY name')]
        bindings=[dict(r) for r in con.execute('SELECT * FROM queue_bindings')]
    return {'plans':plans,'subscriptions':[{'host':b['host'],'client_id':b['client_id'],'username':b['username'],'plan_id':b['plan_id']} for b in bindings]}

def enrich(snapshot):
    queues=snapshot.get('simple_queues')
    if queues is None:return snapshot
    discover(snapshot['host'],snapshot['clients'],queues)
    with store.db() as con:
        setup(con)
        rows=con.execute('SELECT b.*,p.name,p.rate_limit,p.price_cents,p.currency,p.revision,p.active FROM queue_bindings b JOIN queue_plans p ON b.plan_id=p.id WHERE b.host=?',(snapshot['host'],)).fetchall()
    indexed={r['client_id']:dict(r) for r in rows}
    qs={q['.id']:q for q in queues}
    for client in snapshot['clients']:
        b=indexed.get(client['id'])
        if not b:continue
        q=qs.get(b['queue_id'])
        if not q:continue
        client['queue_binding']={'id':b['queue_id'],'version':fingerprint(q),'rate_limit':b['rate_limit'],'target':b['target']}
        client['commercial_plan']={**b,'profile':client['profile'],'price_pending':b['price_cents'] is None,'binding_kind':'queue'}
    return snapshot

def selected(pid,revision,host):
    with store.db() as con:
        setup(con);p=con.execute('SELECT * FROM queue_plans WHERE id=?',(pid,)).fetchone()
    if not p or p['host']!=host or not p['active'] or p['revision']!=revision:raise store.PlanError('El plan cambió o está inactivo. Actualiza antes de continuar.',409)
    return {**dict(p),'binding_kind':'queue','price_pending':p['price_cents'] is None,'profile':''}

def validate_queue(q,b):
    if not q or q.get('name')!=b['queue_name'] or str(q.get('target',''))!=b['target'] or str(q.get('dynamic','false'))=='true':raise store.PlanError('La cola cambió en la RB. Actualiza antes de guardar.',409)

def save(config,values,read,mutate):
    with store.db() as con:
        setup(con);p=con.execute('SELECT * FROM queue_plans WHERE id=?',(values.get('id',''),)).fetchone()
        bindings=[dict(b) for b in con.execute('SELECT * FROM queue_bindings WHERE plan_id=?',(values.get('id',''),))]
    if not p or p['host']!=config['host'] or p['revision']!=values.get('revision'):raise store.PlanError('El plan cambió. Actualiza antes de editar.',409)
    name=values.get('name','');price=values.get('price_cents');currency=values.get('currency');active=values.get('active')
    if not isinstance(name,str) or not name.strip() or len(name)>100:raise store.PlanError('Nombre de plan no válido.')
    if price is not None and (type(price) is not int or not 0<=price<=100_000_000):raise store.PlanError('Precio no válido.')
    if currency not in ('DOP','USD') or type(active) is not bool:raise store.PlanError('Moneda o estado no válido.')
    rate=rate_pair(values.get('rate_limit',p['rate_limit']))
    changed=[]
    if rate!=p['rate_limit']:
        if not config.get('write_enabled'):raise store.PlanError('Habilita la gestión de la RB para cambiar velocidades.',403)
        if values.get('confirm')!=p['name']:raise store.PlanError('Confirma el nombre exacto del plan para actualizar sus clientes.')
        queues={q['.id']:q for q in read(config,'queue/simple',FIELDS)}
        for b in bindings:
            q=queues.get(b['queue_id']);validate_queue(q,b)
            if rate_pair(q.get('max-limit',''))!=p['rate_limit']:raise store.PlanError('Una velocidad cambió fuera de RecordNet. Actualiza antes de guardar.',409)
        try:
            for b in bindings:
                mutate(config,'PATCH','queue/simple/'+b['queue_id'],{'max-limit':rate})
                changed.append(b['queue_id'])
        except Exception:
            with store.db() as con:
                setup(con);con.execute('INSERT INTO queue_plan_events(plan_id,created,event,details) VALUES(?,?,?,?)',(p['id'],time.time(),'partial_or_unknown',json.dumps({'confirmed_ids':changed,'requested_rate':rate})))
            raise store.PlanError('No se confirmó la actualización completa. Algunas colas pueden haber cambiado. Actualiza los datos antes de reintentar.',502)
    with store.db() as con:
        setup(con)
        con.execute('UPDATE queue_plans SET name=?,rate_limit=?,price_cents=?,currency=?,active=?,revision=revision+1,updated=? WHERE id=?',(name.strip(),rate,price,currency,int(active),time.time(),p['id']))
        con.execute('INSERT INTO queue_plan_events(plan_id,created,event,details) VALUES(?,?,?,?)',(p['id'],time.time(),'updated',json.dumps({'rate_before':p['rate_limit'],'rate_after':rate,'queues_changed':len(changed)})))
    return catalog()

def apply_to_client(config,client,plan,expected,read,mutate):
    with store.db() as con:
        setup(con);b=con.execute('SELECT * FROM queue_bindings WHERE host=? AND client_id=?',(config['host'],client['id'])).fetchone()
    if not b:raise store.PlanError('Este cliente no tiene una cola dedicada vinculada. No se cambiará su velocidad.',409)
    q=next((q for q in read(config,'queue/simple',FIELDS) if q['.id']==b['queue_id']),None)
    validate_queue(q,b)
    # La identidad de la cola (nombre, destino, no dinámica) ya se comprobó; un cambio de velocidad hecho
    # desde RecordNet no debe impedir cambiar el plan.
    mutate(config,'PATCH','queue/simple/'+b['queue_id'],{'max-limit':plan['rate_limit']})
    with store.db() as con:
        setup(con);con.execute('UPDATE queue_bindings SET plan_id=? WHERE host=? AND client_id=?',(plan['id'],config['host'],client['id']))


def fixed_ip(client):
    try:return str(ipaddress.IPv4Address(str(client.get('account',{}).get('remote-address','')).strip()))
    except ValueError:return None

def ensure_plan_profile(config,client,read,mutate):
    """Perfil igual al del cliente pero sin rate-limit, para que no haya una cola dinámica que pise la del plan."""
    profiles=read(config,'ppp/profile',['.id','name','rate-limit']+PROFILE_COPY)
    if any(p.get('name')==PLAN_PROFILE for p in profiles):return PLAN_PROFILE
    src=next((p for p in profiles if p.get('name')==client.get('profile')),None) or next((p for p in profiles if p.get('name')=='default'),{})
    body={'name':PLAN_PROFILE,**{k:str(src[k]) for k in PROFILE_COPY if src.get(k) not in (None,'')}}
    mutate(config,'PUT','ppp/profile',body)
    return PLAN_PROFILE

def create_queue(config,client,plan,read,mutate):
    """Cola dedicada nueva para un cliente con IP fija que aún no tenía cola propia."""
    ip=fixed_ip(client)
    if not ip:raise store.PlanError('Este cliente no tiene IP fija: ponle una IP fija para poder asignarle un plan.',409)
    static=[q for q in read(config,'queue/simple',FIELDS) if str(q.get('dynamic','false')).lower()!='true']
    for q in static:
        if single_target(q)==ip:
            # Ya hay una cola para esa IP (p. ej. con el nombre de un cliente anterior): se adopta.
            body={'max-limit':plan['rate_limit']}
            if q.get('name')!=client['username'] and not any(o.get('name')==client['username'] for o in static):body['name']=client['username']
            mutate(config,'PATCH','queue/simple/'+q['.id'],body)
            return
    for q in static:
        if q.get('name')==client['username']:
            # Su cola existe pero apunta a una IP vieja: se mueve a la IP actual.
            mutate(config,'PATCH','queue/simple/'+q['.id'],{'target':ip+'/32','max-limit':plan['rate_limit']})
            return
    mutate(config,'PUT','queue/simple',{'name':client['username'],'target':ip+'/32','max-limit':plan['rate_limit'],'comment':QUEUE_COMMENT,'queue':QUEUE_TYPE})
