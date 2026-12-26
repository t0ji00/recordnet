"""No Internet plan: keep PPP account enabled; use a dedicated restricted profile."""
import client_usage
import ipaddress
import hashlib
import re
import time
import plan_catalog as store

LIST='recordnet-no-internet'
PREFIX='recordnet-ni-'
PLAN_ID='suspension-no-internet'
PROFILE_FIELDS=['.id','name','address-list','use-ipv6']
FILTER_FIELDS=['.id','chain','action','src-address-list','dst-address-list','disabled','dynamic','comment']

def setup(con):
    con.executescript('''CREATE TABLE IF NOT EXISTS suspension_hosts(host TEXT PRIMARY KEY);
    CREATE TABLE IF NOT EXISTS suspended_clients(host TEXT NOT NULL,client_id TEXT NOT NULL,username TEXT NOT NULL,original_profile TEXT NOT NULL,suspension_profile TEXT NOT NULL,created REAL NOT NULL,PRIMARY KEY(host,client_id));''')

def plan(host):return {'id':PLAN_ID,'name':'No Internet','host':host,'profile':'','binding_kind':'suspension','price_cents':0,'currency':'DOP','active':1,'revision':1,'non_billable':True}

def catalog():
    with store.db() as con:
        setup(con);hosts=[r['host'] for r in con.execute('SELECT * FROM suspension_hosts')];subs=[dict(r) for r in con.execute('SELECT * FROM suspended_clients')]
    return {'plans':[plan(h) for h in hosts],'subscriptions':[{'host':r['host'],'client_id':r['client_id'],'username':r['username'],'plan_id':PLAN_ID} for r in subs]}

def selected(pid,revision,host):
    with store.db() as con:
        setup(con);known=con.execute('SELECT 1 FROM suspension_hosts WHERE host=?',(host,)).fetchone()
    if pid!=PLAN_ID or revision!=1 or not known:raise store.PlanError('Plan de suspensión no disponible.',409)
    return plan(host)

def variant_name(profile):return PREFIX+hashlib.sha256(profile.encode()).hexdigest()[:16]

def ready(filters):
    enabled=[r for r in filters if r.get('chain')=='forward' and str(r.get('disabled','false'))!='true' and str(r.get('dynamic','false'))!='true']
    if any(r.get('action')=='fasttrack-connection' for r in enabled):return False
    if len(enabled)<2:return False
    first=enabled[:2]
    return all(r.get('action')=='drop' for r in first) and any(r.get('src-address-list')==LIST and r.get('comment')=='RecordNet No Internet SRC' for r in first) and any(r.get('dst-address-list')==LIST and r.get('comment')=='RecordNet No Internet DST' for r in first)

def original(host,client):
    with store.db() as con:
        setup(con);row=con.execute('SELECT * FROM suspended_clients WHERE host=? AND client_id=?',(host,client['id'])).fetchone()
    return row['original_profile'] if row else client['profile']

def prepare(config,client,read,mutate):
    if client.get('source')!='PPP Secrets' or client.get('enabled') is not True:raise store.PlanError('No Internet requiere una cuenta PPPoE local habilitada.',409)
    if not ready(read(config,'ip/firewall/filter',FILTER_FIELDS)):raise store.PlanError('El bloqueo de RecordNet no está listo o se habilitó FastTrack. Revisa las reglas antes de suspender.',409)
    base=original(config['host'],client);name=variant_name(base)
    profiles=read(config,'ppp/profile',PROFILE_FIELDS)
    target=next((p for p in profiles if p.get('name')==name),None)
    if not target:
        if not any(p.get('name')==base for p in profiles):raise store.PlanError('El perfil original ya no existe.',409)
        mutate(config,'PUT','ppp/profile',{'copy-from':base,'name':name,'address-list':LIST,'use-ipv6':'no'})
        target=next((p for p in read(config,'ppp/profile',PROFILE_FIELDS) if p.get('name')==name),None)
    if not target or target.get('address-list')!=LIST or str(target.get('use-ipv6')) not in ('no','false'):raise store.PlanError('No se pudo verificar el perfil de suspensión. No se modificó la cuenta.',502)
    return base,name

def mark(host,client,base,name):
    with store.db() as con:
        setup(con);con.execute('INSERT INTO suspended_clients VALUES(?,?,?,?,?,?) ON CONFLICT(host,client_id) DO UPDATE SET username=excluded.username,suspension_profile=excluded.suspension_profile',(host,client['id'],client['username'],base,name,time.time()))

def clear(host,client_id):
    with store.db() as con:
        setup(con);con.execute('DELETE FROM suspended_clients WHERE host=? AND client_id=?',(host,client_id))

def reconnect(config,username,read,mutate,purge=False,fixed=None):
    addresses=set()
    if fixed:
        try:addresses.add(str(ipaddress.IPv4Address(fixed)))
        except ValueError:pass
    for session in read(config,'ppp/active',['.id','name','service','address']):
        sid=session.get('.id','')
        if session.get('name')==username and session.get('service')=='pppoe' and re.fullmatch(r'\*[0-9A-Fa-f]+',sid):
            try:addresses.add(str(ipaddress.IPv4Address(session.get('address',''))))
            except ValueError:pass
            client_usage.note_action(username,'service')
            mutate(config,'DELETE','ppp/active/'+sid)
    if purge and addresses:
        for connection in read(config,'ip/firewall/connection',['.id','src-address','dst-address','reply-src-address','reply-dst-address']):
            cid=connection.get('.id','')
            if re.fullmatch(r'\*[0-9A-Fa-f]+',cid) and any(str(connection.get(k,'')).split(':')[0] in addresses for k in ('src-address','dst-address','reply-src-address','reply-dst-address')):
                mutate(config,'DELETE','ip/firewall/connection/'+cid)

def enrich(snapshot):
    with store.db() as con:
        setup(con);con.execute('INSERT OR IGNORE INTO suspension_hosts VALUES(?)',(snapshot['host'],));rows={r['client_id']:dict(r) for r in con.execute('SELECT * FROM suspended_clients WHERE host=?',(snapshot['host'],))}
    for client in snapshot['clients']:
        row=rows.get(client['id'])
        if row and client['profile']==row['suspension_profile']:
            client['commercial_plan']={**plan(snapshot['host']),'plan_id':PLAN_ID};client['suspended']=True;client['original_profile']=row['original_profile']
        elif row:clear(snapshot['host'],client['id'])
    return snapshot
