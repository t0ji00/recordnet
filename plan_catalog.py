"""Persistent commercial plans and client subscriptions; never stores credentials."""
from contextlib import contextmanager
import sqlite3
import time
import uuid
from pathlib import Path

DB_PATH=Path(__file__).resolve().parent/'.local'/'recordnet.sqlite3'
class PlanError(Exception):
    def __init__(self,message,status=400):super().__init__(message);self.status=status

@contextmanager
def db():
    DB_PATH.parent.mkdir(parents=True,exist_ok=True)
    con=sqlite3.connect(DB_PATH,timeout=10)
    con.row_factory=sqlite3.Row
    con.execute('PRAGMA foreign_keys=ON')
    con.executescript('''CREATE TABLE IF NOT EXISTS plans(id TEXT PRIMARY KEY,name TEXT NOT NULL,host TEXT NOT NULL,profile TEXT NOT NULL,price_cents INTEGER NOT NULL,currency TEXT NOT NULL,active INTEGER NOT NULL,revision INTEGER NOT NULL,updated REAL NOT NULL);
    CREATE TABLE IF NOT EXISTS subscriptions(host TEXT NOT NULL,client_id TEXT NOT NULL,username TEXT NOT NULL,plan_id TEXT NOT NULL REFERENCES plans(id),profile TEXT NOT NULL,price_cents INTEGER NOT NULL,currency TEXT NOT NULL,assigned REAL NOT NULL,PRIMARY KEY(host,client_id));
    CREATE TABLE IF NOT EXISTS subscription_events(id INTEGER PRIMARY KEY,host TEXT NOT NULL,client_id TEXT NOT NULL,username TEXT NOT NULL,plan_id TEXT,price_cents INTEGER,currency TEXT,created REAL NOT NULL,event TEXT NOT NULL);''')
    try:
        yield con
        con.commit()
    except Exception:
        con.rollback()
        raise
    finally:
        con.close()

def canonical_host(host):
    """Dirección actual de una RB que antes se conectó con otra (alias guardado por tools/unificar_host.py)."""
    if not host:return host
    with db() as con:
        con.execute('CREATE TABLE IF NOT EXISTS host_aliases(alias TEXT PRIMARY KEY,host TEXT NOT NULL,created REAL NOT NULL)')
        row=con.execute('SELECT host FROM host_aliases WHERE alias=?',(host.lower(),)).fetchone()
    return row['host'] if row else host

def catalog():
    with db() as con:result={'plans':[dict(r) for r in con.execute('SELECT * FROM plans ORDER BY name COLLATE NOCASE')],'subscriptions':[dict(r) for r in con.execute('SELECT * FROM subscriptions')]}
    import queue_plans
    queues=queue_plans.catalog()
    import suspension_plan
    suspended=suspension_plan.catalog();keys={(r['host'],r['client_id']) for r in suspended['subscriptions']}
    return {'plans':result['plans']+queues['plans']+suspended['plans'],'subscriptions':[r for r in result['subscriptions']+queues['subscriptions'] if (r['host'],r['client_id']) not in keys]+suspended['subscriptions']}

def save(body,host,profiles):
    values=body.get('plan')
    if not isinstance(values,dict):raise PlanError('Datos de plan no válidos.')
    name=values.get('name','');profile=values.get('profile','');price=values.get('price_cents');currency=values.get('currency');active=values.get('active')
    if not isinstance(name,str) or not name.strip() or len(name)>100:raise PlanError('Escribe un nombre de hasta 100 caracteres.')
    if type(price) is not int or not 0<=price<=100_000_000:raise PlanError('El precio debe ser un importe positivo o cero, con hasta dos decimales.')
    if currency not in ('DOP','USD') or type(active) is not bool:raise PlanError('Moneda o estado no válido.')
    if not host:raise PlanError('Conecta una RB para vincular el plan a uno de sus perfiles.',409)
    with db() as con:
        previous=con.execute('SELECT * FROM plans WHERE id=?',(values.get('id',''),)).fetchone()
        if values.get('id') and not previous:raise PlanError('El plan ya no existe.',409)
        if previous and (previous['host']!=host or previous['revision']!=values.get('revision')):raise PlanError('El plan o la conexión cambió. Actualiza antes de editar.',409)
        if profile not in profiles and (not previous or profile!=previous['profile'] or active):raise PlanError('Selecciona un perfil existente de la RB conectada.',409)
        if previous and profile!=previous['profile'] and con.execute('SELECT 1 FROM subscriptions WHERE plan_id=?',(previous['id'],)).fetchone():raise PlanError('Este plan tiene clientes asignados. Crea otro plan para cambiar su perfil de RB.',409)
        if con.execute('SELECT 1 FROM plans WHERE host=? AND lower(name)=lower(?) AND id!=?',(host,name.strip(),values.get('id',''))).fetchone():raise PlanError('Ya existe un plan con ese nombre en esta RB.',409)
        pid=previous['id'] if previous else str(uuid.uuid4());revision=previous['revision']+1 if previous else 1
        con.execute('INSERT INTO plans VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,profile=excluded.profile,price_cents=excluded.price_cents,currency=excluded.currency,active=excluded.active,revision=excluded.revision,updated=excluded.updated',(pid,name.strip(),host,profile,price,currency,int(active),revision,time.time()))
    return catalog()

def selected_plan(pid,revision,host):
    if pid=='suspension-no-internet':
        import suspension_plan
        return suspension_plan.selected(pid,revision,host)
    if isinstance(pid,str) and pid.startswith('queue-'):
        import queue_plans
        return queue_plans.selected(pid,revision,host)
    with db() as con:row=con.execute('SELECT * FROM plans WHERE id=?',(pid,)).fetchone()
    if not row or not row['active'] or row['host']!=host or row['revision']!=revision:raise PlanError('El plan cambió, está inactivo o pertenece a otra RB. Actualiza y vuelve a elegirlo.',409)
    return dict(row)

def assign(host,client_id,username,plan):
    with db() as con:
        con.execute('INSERT OR REPLACE INTO subscriptions VALUES(?,?,?,?,?,?,?,?)',(host,client_id,username,plan['id'],plan['profile'],plan['price_cents'],plan['currency'],time.time()))
        con.execute('INSERT INTO subscription_events(host,client_id,username,plan_id,price_cents,currency,created,event) VALUES(?,?,?,?,?,?,?,?)',(host,client_id,username,plan['id'],plan['price_cents'],plan['currency'],time.time(),'assigned'))

def reconcile(host,clients):
    # External profile changes invalidate the commercial assignment; never invent a price.
    indexed={c['id']:c for c in clients}
    with db() as con:
        for row in con.execute('SELECT * FROM subscriptions WHERE host=?',(host,)).fetchall():
            client=indexed.get(row['client_id'])
            if not client or client['profile']!=row['profile']:
                con.execute('DELETE FROM subscriptions WHERE host=? AND client_id=?',(host,row['client_id']))
                con.execute('INSERT INTO subscription_events(host,client_id,username,created,event) VALUES(?,?,?,?,?)',(host,row['client_id'],row['username'],time.time(),'removed_or_profile_changed'))
            elif client['username']!=row['username']:
                con.execute('UPDATE subscriptions SET username=? WHERE host=? AND client_id=?',(client['username'],host,row['client_id']))

def enrich(snapshot):
    reconcile(snapshot['host'],snapshot['clients'])
    records=catalog();plans={p['id']:p for p in records['plans']}
    subscriptions={r['client_id']:r for r in records['subscriptions'] if r['host']==snapshot['host'] and r.get('profile') is not None and r.get('plan_id')!='suspension-no-internet'}
    for client in snapshot['clients']:
        sub=subscriptions.get(client['id']);plan=plans.get(sub['plan_id']) if sub else None
        client['commercial_plan']={**sub,'name':plan['name']} if sub and plan else None
    import queue_plans
    import suspension_plan
    return suspension_plan.enrich(queue_plans.enrich(snapshot))

def unassign(host,client_id):
    with db() as con:
        row=con.execute('SELECT * FROM subscriptions WHERE host=? AND client_id=?',(host,client_id)).fetchone()
        if row:
            con.execute('DELETE FROM subscriptions WHERE host=? AND client_id=?',(host,client_id))
            con.execute('INSERT INTO subscription_events(host,client_id,username,created,event) VALUES(?,?,?,?,?)',(host,client_id,row['username'],time.time(),'unassigned'))
