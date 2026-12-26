"""Monthly invoices, manual payments, and a durable WhatsApp/service-action queue."""
import client_contacts
import calendar
import ipaddress
import unicodedata
from datetime import date,datetime,timedelta
from zoneinfo import ZoneInfo
import json
import re
import time
import plan_catalog as store
import whatsapp_sender as wa
import message_templates as mt

TZ=ZoneInfo('America/Santo_Domingo')
DEFAULTS={'automation_enabled':False,'invoicing_enabled':False,'whatsapp_enabled':False,'notice_days':2,'cut_days':6,'phone_number_id':'','api_version':'v27.0','language':'es','company_name':'RecordNet','daily_limit':200,'templates':mt.defaults(),'schema':2}
class BillingError(Exception):
    def __init__(self,message,status=400):super().__init__(message);self.status=status

def today():return datetime.now(TZ).date()
def setup(con):
    client_contacts.setup(con)
    con.executescript('''CREATE TABLE IF NOT EXISTS billing_settings(id INTEGER PRIMARY KEY CHECK(id=1),payload TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS billing_enrollments(host TEXT NOT NULL,client_id TEXT NOT NULL,username TEXT NOT NULL,due_day INTEGER NOT NULL,enabled INTEGER NOT NULL,zone TEXT NOT NULL,PRIMARY KEY(host,client_id));
    CREATE TABLE IF NOT EXISTS invoices(id INTEGER PRIMARY KEY AUTOINCREMENT,host TEXT NOT NULL,client_id TEXT NOT NULL,username TEXT NOT NULL,customer_name TEXT NOT NULL,phone TEXT NOT NULL,period TEXT NOT NULL,due_date TEXT NOT NULL,cut_date TEXT NOT NULL,notice_date TEXT NOT NULL,amount_cents INTEGER NOT NULL,currency TEXT NOT NULL,plan_id TEXT NOT NULL,plan_name TEXT NOT NULL,status TEXT NOT NULL DEFAULT 'pending',created REAL NOT NULL,UNIQUE(host,client_id,period));
    CREATE TABLE IF NOT EXISTS payments(id INTEGER PRIMARY KEY AUTOINCREMENT,invoice_id INTEGER NOT NULL UNIQUE REFERENCES invoices(id),amount_cents INTEGER NOT NULL,currency TEXT NOT NULL,method TEXT NOT NULL,reference TEXT NOT NULL,paid_date TEXT NOT NULL,created REAL NOT NULL);
    CREATE TABLE IF NOT EXISTS billing_outbox(id INTEGER PRIMARY KEY AUTOINCREMENT,invoice_id INTEGER NOT NULL REFERENCES invoices(id),kind TEXT NOT NULL,status TEXT NOT NULL DEFAULT 'queued',message_id TEXT,error TEXT,updated REAL NOT NULL,UNIQUE(invoice_id,kind));
    CREATE TABLE IF NOT EXISTS billing_actions(id INTEGER PRIMARY KEY AUTOINCREMENT,invoice_id INTEGER NOT NULL REFERENCES invoices(id),kind TEXT NOT NULL,status TEXT NOT NULL DEFAULT 'queued',original_plan_id TEXT,error TEXT,updated REAL NOT NULL,UNIQUE(invoice_id,kind));''')
    if 'source' not in {r[1] for r in con.execute('PRAGMA table_info(billing_enrollments)')}:con.execute("ALTER TABLE billing_enrollments ADD COLUMN source TEXT NOT NULL DEFAULT 'manual'")
    if 'recipient' not in {r[1] for r in con.execute('PRAGMA table_info(billing_outbox)')}:con.execute('ALTER TABLE billing_outbox ADD COLUMN recipient TEXT')
    if 'manual' not in {r[1] for r in con.execute('PRAGMA table_info(billing_actions)')}:con.execute('ALTER TABLE billing_actions ADD COLUMN manual INTEGER NOT NULL DEFAULT 0')
    con.execute('CREATE TABLE IF NOT EXISTS billing_zone_rules(id INTEGER PRIMARY KEY CHECK(id=1),payload TEXT NOT NULL)')
    con.execute('CREATE TABLE IF NOT EXISTS router_records(id INTEGER PRIMARY KEY CHECK(id=1),payload TEXT NOT NULL)')
    con.execute('INSERT OR IGNORE INTO billing_settings VALUES(1,?)',(json.dumps(DEFAULTS),))

def settings():
    with store.db() as con:
        setup(con);stored=json.loads(con.execute('SELECT payload FROM billing_settings WHERE id=1').fetchone()[0])
        cfg={**DEFAULTS,**stored};cfg['templates']=mt.migrate(stored.get('templates'))
        if stored.get('schema',1)<2:
            # Agreed flow: payment reminder 2 days before, cutoff notice 5 days after.
            cfg.update(notice_days=2,cut_days=5,schema=2)
            con.execute('UPDATE billing_settings SET payload=? WHERE id=1',(json.dumps(cfg),))
        if cfg.get('schema',1)<3:
            # Diciembre 2026: el corte pasa a 6 días después del pago (15 -> 21, 30 -> 6); el corte de servicio es a las 6:00 a. m. (service_cuts).
            cfg.update(cut_days=6,schema=3)
            con.execute('UPDATE billing_settings SET payload=? WHERE id=1',(json.dumps(cfg),))
            con.execute("UPDATE invoices SET cut_date=date(due_date,'+6 day') WHERE status='pending'")
        return cfg

def save_settings(body):
    old=settings();new={**old,**{k:body[k] for k in DEFAULTS if k in body and k!='schema'}}
    if any(type(new[k]) is not bool for k in ('automation_enabled','whatsapp_enabled','invoicing_enabled')):raise BillingError('Estado de automatización no válido.')
    if any(type(new[k]) is not int or not 1<=new[k]<=15 for k in ('notice_days','cut_days')):raise BillingError('Los plazos deben estar entre 1 y 15 días.')
    if type(new['daily_limit']) is not int or not 1<=new['daily_limit']<=100000:raise BillingError('El límite diario debe ser un número de clientes mayor que cero.')
    try:new['templates']=mt.validate(new['templates'])
    except mt.TemplateError as exc:raise BillingError(str(exc))
    if not isinstance(new['company_name'],str) or not 1<=len(new['company_name'].strip())<=60 or any(ord(c)<32 for c in new['company_name']):raise BillingError('El nombre de la empresa admite de 1 a 60 caracteres.')
    new['company_name']=new['company_name'].strip()
    if not isinstance(new['language'],str) or not re.fullmatch(r'[a-z]{2}(?:_[A-Z]{2})?',new['language']):raise BillingError('Idioma de plantilla no válido.')
    if not isinstance(new['api_version'],str) or not re.fullmatch(r'v\d{1,3}\.0',new['api_version']):raise BillingError('Versión de API no válida.')
    if not isinstance(new['phone_number_id'],str) or (new['phone_number_id'] and not re.fullmatch(r'\d{5,30}',new['phone_number_id'])):raise BillingError('ID de número de Meta no válido.')
    if new['whatsapp_enabled'] and (not wa.TOKEN or not new['phone_number_id']):raise BillingError('Configura el token y el ID del número antes de habilitar WhatsApp.')
    if new['automation_enabled'] and not new['whatsapp_enabled']:raise BillingError('Configura y habilita WhatsApp antes de activar el flujo automático.')
    with store.db() as con:setup(con);con.execute('UPDATE billing_settings SET payload=? WHERE id=1',(json.dumps(new),))
    return new

def enroll(body,client,host):
    day=body.get('due_day');enabled=body.get('enabled');zone=body.get('zone','')
    if type(day) is not int or not 1<=day<=31 or type(enabled) is not bool or not isinstance(zone,str) or len(zone)>80:raise BillingError('Revisa el día de pago y la zona.')
    plan=client.get('commercial_plan')
    if enabled:
        if not plan or plan.get('binding_kind')=='suspension' or plan.get('price_pending') or plan.get('price_cents') is None:raise BillingError('Asigna un plan con precio confirmado antes de activar el cobro.')
        if plan['price_cents']==0:raise BillingError('Un plan gratuito no necesita cobro automático.')
        if client.get('source')!='PPP Secrets':raise BillingError('La automatización de cortes requiere una cuenta PPPoE local.')
        raw=client.get('contact',{}).get('phone','')
        if raw:
            try:wa.phone(raw)
            except wa.WhatsAppError as exc:raise BillingError(str(exc))
    with store.db() as con:
        setup(con);con.execute("INSERT INTO billing_enrollments(host,client_id,username,due_day,enabled,zone,source) VALUES(?,?,?,?,?,?,'manual') ON CONFLICT(host,client_id) DO UPDATE SET username=excluded.username,due_day=excluded.due_day,enabled=excluded.enabled,zone=excluded.zone,source='manual'",(host,client['id'],client['username'],day,int(enabled),zone))
        if not enabled:
            con.execute("UPDATE billing_outbox SET status='cancelled' WHERE status IN ('queued','failed') AND kind IN ('upcoming','reminder') AND invoice_id IN (SELECT id FROM invoices WHERE host=? AND client_id=?)",(host,client['id']))
            con.execute("UPDATE billing_actions SET status='cancelled' WHERE status='queued' AND kind='cut' AND invoice_id IN (SELECT id FROM invoices WHERE host=? AND client_id=?)",(host,client['id']))


def save_zone_rules(records):
    if not isinstance(records,list) or len(records)>100:raise BillingError('Zonas no válidas.')
    rules=[]
    for r in records:
        if not isinstance(r,dict):raise BillingError('Zona no válida.')
        label=r.get('zone') or r.get('name') or ''
        normalized=unicodedata.normalize('NFKD',label).encode('ascii','ignore').decode().upper()
        match=re.fullmatch(r'PAGO\s+DIA\s+(15|30)',normalized.strip())
        if not match:continue
        host=r.get('endpoint','').lower()
        if not re.fullmatch(r'[a-z0-9][a-z0-9.-]{0,252}',host):raise BillingError('Endpoint de zona no válido.')
        host=store.canonical_host(host)
        try:nets=[str(ipaddress.IPv4Network(v.strip(),strict=False)) for v in re.split(r'[\n,]+',r.get('ranges','')) if v.strip()]
        except (ValueError,TypeError):raise BillingError('Rango de zona no válido.')
        rules.append({'host':host,'zone':label[:80],'due_day':int(match[1]),'ranges':nets})
    with store.db() as con:
        setup(con);con.execute('INSERT INTO billing_zone_rules VALUES(1,?) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload',(json.dumps(rules),))

ROUTER_TEXT={'id':64,'name':80,'address':45,'endpoint':253,'lan':40,'ranges':2000,'zone':80,'notes':500}

def router_records():
    """Router sheets (zones) shared by every browser; 'host' is the current address of the RB for matching."""
    with store.db() as con:
        setup(con);row=con.execute('SELECT payload FROM router_records WHERE id=1').fetchone()
    records=json.loads(row[0]) if row else []
    return {'stored':bool(row),'records':[{**r,'host':store.canonical_host(r['endpoint'])} for r in records]}

def save_router_records(records):
    if not isinstance(records,list) or len(records)>100:raise BillingError('Fichas de router no válidas.')
    clean,ids=[],set()
    for r in records:
        if not isinstance(r,dict):raise BillingError('Ficha de router no válida.')
        item={k:str(r.get(k) or '').strip()[:n] for k,n in ROUTER_TEXT.items()}
        item['endpoint']=item['endpoint'].lower()
        if not item['id'] or item['id'] in ids or not item['name']:raise BillingError('Cada ficha necesita un identificador y un nombre.')
        if not re.fullmatch(r'[a-z0-9][a-z0-9.-]{0,252}',item['endpoint']):raise BillingError('Endpoint de ficha no válido.')
        for k in ('apiPort','wwwPort'):
            try:item[k]=int(r.get(k) or 0)
            except (TypeError,ValueError):raise BillingError('Puerto no válido.')
        try:item['paymentDay']=int(r['paymentDay']) if r.get('paymentDay') not in (None,'') else None
        except (TypeError,ValueError):raise BillingError('Día de pago no válido.')
        ids.add(item['id']);clean.append(item)
    save_zone_rules(clean)
    with store.db() as con:
        setup(con);con.execute('INSERT INTO router_records VALUES(1,?) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload',(json.dumps(clean),))
    return router_records()

def assign_zone(usernames,zone,due_day,snapshot,remove=False):
    """Zona manual para varios clientes. due_day None = sin día de cobro. zone None = volver a la zona automática por IP."""
    if not snapshot:raise BillingError('Conecta la RB primero.',409)
    if not isinstance(usernames,list) or not usernames or len(usernames)>500 or any(not isinstance(u,str) for u in usernames):raise BillingError('Elige al menos un cliente.')
    clients={c['username']:c for c in snapshot.get('clients',[]) if c.get('source')=='PPP Secrets'}
    missing=[u for u in usernames if u not in clients]
    if missing:raise BillingError('No encontré estos clientes: '+', '.join(missing[:5]),404)
    host=snapshot['host']
    with store.db() as con:
        setup(con)
        if remove:
            # Sin zona a mano: no hereda la zona por IP, no tiene día de cobro y nunca se corta automáticamente.
            for u in usernames:con.execute("INSERT INTO billing_enrollments(host,client_id,username,due_day,enabled,zone,source) VALUES(?,?,?,0,0,'','manual') ON CONFLICT(host,client_id) DO UPDATE SET username=excluded.username,due_day=0,zone='',source='manual',enabled=0",(host,clients[u]['id'],u))
        elif zone is None:
            for u in usernames:con.execute("DELETE FROM billing_enrollments WHERE host=? AND client_id=? AND source='manual'",(host,clients[u]['id']))
        else:
            if not isinstance(zone,str) or not 1<=len(zone.strip())<=80 or any(ord(ch)<32 for ch in zone):raise BillingError('Escribe un nombre de zona (hasta 80 caracteres).')
            if due_day is not None and (type(due_day) is not int or not 1<=due_day<=31):raise BillingError('El día de pago debe estar entre 1 y 31.')
            day=due_day or 0
            for u in usernames:
                con.execute("INSERT INTO billing_enrollments(host,client_id,username,due_day,enabled,zone,source) VALUES(?,?,?,?,0,?,'manual') ON CONFLICT(host,client_id) DO UPDATE SET username=excluded.username,due_day=excluded.due_day,zone=excluded.zone,source='manual',enabled=CASE WHEN excluded.due_day=0 THEN 0 ELSE billing_enrollments.enabled END",(host,clients[u]['id'],u,day,zone.strip()))
    sync_zones(snapshot)
    return len(usernames)

def sync_zones(snapshot):
    """Derive cycles from saved router zones, keeping explicit customer overrides."""
    if not snapshot:return
    with store.db() as con:
        setup(con);row=con.execute('SELECT payload FROM billing_zone_rules WHERE id=1').fetchone()
        rules=[r for r in json.loads(row[0]) if r['host']==snapshot['host'].lower()] if row else []
        for c in snapshot.get('clients',[]):
            if c.get('source')!='PPP Secrets':continue
            old=con.execute('SELECT * FROM billing_enrollments WHERE host=? AND client_id=?',(snapshot['host'],c['id'])).fetchone()
            if old and old['source']=='manual':continue
            # Fixed PPP address and dedicated queue survive an offline session.
            # Last seen session IP keeps dynamic-IP customers in their zone while offline.
            raw=[c.get('address',''),c.get('account',{}).get('remote-address',''),c.get('queue_binding',{}).get('target',''),(c.get('last_connection') or {}).get('address','')]
            addresses=[]
            for value in raw:
                for token in re.split(r'[,\s]+',str(value)):
                    try:addresses.append(ipaddress.IPv4Interface(token).ip)
                    except ValueError:pass
            matches={(r['due_day'],r['zone']) for r in rules if any(ip in ipaddress.IPv4Network(net) for ip in addresses for net in r['ranges'])}
            if len(matches)!=1:
                if old and old['enabled']:
                    con.execute('UPDATE billing_enrollments SET enabled=0 WHERE host=? AND client_id=?',(snapshot['host'],c['id']))
                continue
            day,zone=next(iter(matches));enabled=False
            # A suspended billing customer must stay enrolled for payment/restoration.
            if c.get('suspended') and old:enabled=bool(old['enabled'])
            else:
                plan=c.get('commercial_plan') or {}
                # El teléfono ya no es obligatorio para facturar: sin él solo no se envían avisos.
                enabled=bool(plan.get('price_cents') and not plan.get('price_pending') and not plan.get('non_billable'))
            con.execute("INSERT INTO billing_enrollments(host,client_id,username,due_day,enabled,zone,source) VALUES(?,?,?,?,?,?,'auto') ON CONFLICT(host,client_id) DO UPDATE SET username=excluded.username,due_day=excluded.due_day,enabled=excluded.enabled,zone=excluded.zone",(snapshot['host'],c['id'],c['username'],day,int(enabled),zone))
        con.execute("UPDATE billing_outbox SET status='cancelled' WHERE kind IN ('upcoming','reminder') AND status IN ('queued','failed') AND invoice_id IN (SELECT i.id FROM invoices i JOIN billing_enrollments e ON e.host=i.host AND e.client_id=i.client_id WHERE e.enabled=0)")
        con.execute("UPDATE billing_actions SET status='cancelled' WHERE kind='cut' AND status='queued' AND invoice_id IN (SELECT i.id FROM invoices i JOIN billing_enrollments e ON e.host=i.host AND e.client_id=i.client_id WHERE e.enabled=0)")

def number(invoice):return f"RN-{invoice['period'].replace('-','')}-{invoice['id']:05d}"

def generate(snapshot,at=None,manual=False):
    sync_zones(snapshot)
    at=at or today();config=settings();clients={c['id']:c for c in snapshot.get('clients',[])};count=0
    periods=[(at.year,at.month)]
    following=at.replace(day=1)+timedelta(days=32);periods.append((following.year,following.month))
    with store.db() as con:
        setup(con)
        for enrollment in con.execute('SELECT * FROM billing_enrollments WHERE host=? AND enabled=1',(snapshot['host'],)).fetchall():
            c=clients.get(enrollment['client_id']);p=c.get('commercial_plan') if c else None
            if not c or not p or p.get('non_billable') or p.get('price_pending') or not p.get('price_cents'):continue
            try:phone=wa.phone(c.get('contact',{}).get('phone',''))
            except wa.WhatsAppError:phone=''
            for year,month in periods:
                due=date(year,month,min(enrollment['due_day'],calendar.monthrange(year,month)[1]));notice=due-timedelta(days=config['notice_days']);cut=due+timedelta(days=config['cut_days'])
                if (year,month)!=(at.year,at.month) and at<notice:continue
                if not manual and at<notice:continue
                result=con.execute('INSERT OR IGNORE INTO invoices(host,client_id,username,customer_name,phone,period,due_date,cut_date,notice_date,amount_cents,currency,plan_id,plan_name,created) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)',(snapshot['host'],c['id'],c['username'],c.get('comment') or c['username'],phone,f'{year:04d}-{month:02d}',due.isoformat(),cut.isoformat(),notice.isoformat(),p['price_cents'],p['currency'],p['plan_id'],p['name'],time.time()))
                count+=result.rowcount
    return count

def plan_notifications(at=None):
    at=(at or today()).isoformat();tpl=settings()['templates']
    with store.db() as con:
        setup(con)
        for inv in con.execute("SELECT i.* FROM invoices i JOIN billing_enrollments e ON e.host=i.host AND e.client_id=i.client_id AND e.enabled=1 WHERE i.status='pending'").fetchall():
            kind='reminder' if at>=inv['due_date'] else 'upcoming' if at>=inv['notice_date'] else None
            contact=con.execute('SELECT phone FROM client_contacts WHERE host=? AND client_id=?',(inv['host'],inv['client_id'])).fetchone()
            if recipient(contact['phone'] if contact else inv['phone']) is None:continue
            if kind=='reminder' and not tpl['reminder']['enabled']:
                con.execute("UPDATE billing_outbox SET status='cancelled' WHERE invoice_id=? AND kind='upcoming' AND status IN ('queued','failed')",(inv['id'],));continue
            if kind and tpl[kind]['enabled']:
                con.execute("INSERT INTO billing_outbox(invoice_id,kind,updated) VALUES(?,?,?) ON CONFLICT(invoice_id,kind) DO UPDATE SET status='queued',updated=excluded.updated WHERE billing_outbox.status='cancelled'",(inv['id'],kind,time.time()))
                if kind=='reminder':con.execute("UPDATE billing_outbox SET status='cancelled' WHERE invoice_id=? AND kind='upcoming' AND status IN ('queued','failed')",(inv['id'],))

def record_payment(body):
    iid=body.get('invoice_id');method=body.get('method','');reference=body.get('reference','');paid=body.get('paid_date',today().isoformat())
    if type(iid) is not int or method not in ('cash','transfer','card','other') or not isinstance(reference,str) or len(reference)>150:raise BillingError('Revisa la forma de pago y la referencia.')
    try:paid_day=date.fromisoformat(paid)
    except (ValueError,TypeError):raise BillingError('Fecha de pago no válida.')
    if paid_day>today():raise BillingError('El pago no puede tener fecha futura.')
    tpl=settings()['templates']
    with store.db() as con:
        setup(con);invoice=con.execute('SELECT * FROM invoices WHERE id=?',(iid,)).fetchone()
        if not invoice:raise BillingError('Factura no encontrada.',404)
        if invoice['status']=='paid':return False
        con.execute('INSERT INTO payments(invoice_id,amount_cents,currency,method,reference,paid_date,created) VALUES(?,?,?,?,?,?,?)',(iid,invoice['amount_cents'],invoice['currency'],method,reference.strip(),paid,time.time()))
        con.execute("UPDATE invoices SET status='paid' WHERE id=?",(iid,))
        con.execute("UPDATE billing_outbox SET status='cancelled' WHERE invoice_id=? AND kind IN ('upcoming','reminder','cut_notice') AND status IN ('queued','failed')",(iid,))
        for kind in ('receipt','payment_receipt'):
            if tpl[kind]['enabled']:con.execute("INSERT OR IGNORE INTO billing_outbox(invoice_id,kind,updated) VALUES(?,?,?)",(iid,kind,time.time()))
        cut=con.execute("SELECT * FROM billing_actions WHERE invoice_id=? AND kind='cut' AND status IN ('done','unknown','failed')",(iid,)).fetchone()
        if cut:con.execute("INSERT OR IGNORE INTO billing_actions(invoice_id,kind,original_plan_id,updated) VALUES(?,'restore',?,?)",(iid,cut['original_plan_id'],time.time()))
        con.execute("UPDATE billing_actions SET status='queued' WHERE kind='restore' AND status='waiting_payment' AND invoice_id IN (SELECT id FROM invoices WHERE host=? AND client_id=?)",(invoice['host'],invoice['client_id']))
    return True

WINDOW=24*3600
PRIORITY="CASE o.kind WHEN 'receipt' THEN 0 WHEN 'payment_receipt' THEN 1 WHEN 'cut_notice' THEN 2 WHEN 'reminder' THEN 3 ELSE 4 END"

def recipient(raw):
    try:return wa.phone(raw)
    except wa.WhatsAppError:return None

def recent_recipients(con,now=None):
    """Distinct customers contacted by the business in Meta's rolling 24-hour window."""
    since=(now or time.time())-WINDOW
    return {r[0] for r in con.execute("SELECT DISTINCT recipient FROM billing_outbox WHERE recipient IS NOT NULL AND status IN ('sending','sent','unknown') AND updated>?",(since,))}

def usage(con=None,now=None,limit=None):
    if limit is None:limit=settings()['daily_limit']
    def calc(c):
        now_=now or time.time();rows=c.execute("SELECT recipient,MIN(updated) AS first FROM billing_outbox WHERE recipient IS NOT NULL AND status IN ('sending','sent','unknown') AND updated>? GROUP BY recipient ORDER BY first",(now_-WINDOW,)).fetchall()
        waiting=c.execute("SELECT COUNT(*) FROM billing_outbox WHERE status='queued'").fetchone()[0]
        frees=rows[0]['first']+WINDOW if rows and len(rows)>=limit else None
        return {'used':len(rows),'limit':limit,'queued':waiting,'blocked':len(rows)>=limit,'next_slot':frees}
    if con is not None:return calc(con)
    with store.db() as c:setup(c);return calc(c)

def next_message(now=None):
    limit=settings()['daily_limit']
    with store.db() as con:
        setup(con)
        rows=con.execute(f"SELECT o.*,i.host,i.client_id,i.status AS invoice_status,i.username,i.customer_name,i.phone,i.amount_cents,i.currency,i.due_date,i.cut_date,i.period,i.plan_name,p.paid_date,p.method,p.reference FROM billing_outbox o JOIN invoices i ON i.id=o.invoice_id LEFT JOIN payments p ON p.invoice_id=i.id WHERE o.status='queued' ORDER BY {PRIORITY},o.id").fetchall()
        recent=recent_recipients(con,now);day=today().isoformat();job=None
        for row in rows:
            cand=dict(row)
            if (cand['kind'] in mt.PAID_KINDS)!=(cand['invoice_status']=='paid') or (cand['kind']=='upcoming' and day>=cand['due_date']):
                # Paid/unpaid mismatch, or a pre-due notice that is already late: drop it.
                con.execute("UPDATE billing_outbox SET status='cancelled' WHERE id=?",(cand['id'],));continue
            contact=con.execute('SELECT phone FROM client_contacts WHERE host=? AND client_id=?',(cand['host'],cand['client_id'])).fetchone()
            if contact:cand['phone']=contact['phone']
            to=recipient(cand['phone'])
            # A customer already contacted in the window does not count again; new customers wait while the cap is full.
            if to is None or to in recent or len(recent)<limit:
                job=cand;job['recipient']=to;break
        if not job:return None
        con.execute("UPDATE billing_outbox SET status='sending',recipient=?,updated=? WHERE id=? AND status='queued'",(job['recipient'],time.time(),job['id']))
        job['invoice_number']=number({'id':job['invoice_id'],'period':job['period']})
        if job['kind']=='cut_notice':
            cut=con.execute("SELECT updated FROM billing_actions WHERE invoice_id=? AND kind='cut' AND status='done'",(job['invoice_id'],)).fetchone()
            if cut:job['cut_date']=datetime.fromtimestamp(cut['updated'],TZ).date().isoformat()
        job['display_date']=job['paid_date'] if job['kind'] in mt.PAID_KINDS else job['due_date']
        return job

def finish_message(job,status,message_id=None,error=None):
    with store.db() as con:setup(con);con.execute('UPDATE billing_outbox SET status=?,message_id=?,error=?,updated=? WHERE id=?',(status,message_id,error,time.time(),job['id']))

def plan_cuts(at=None):
    moment=at if isinstance(at,datetime) else datetime.combine(at,datetime.min.time(),TZ) if at else datetime.now(TZ)
    cfg=settings()
    with store.db() as con:
        setup(con)
        # Require a reminder accepted by Meta and a full grace period after that event.
        if cfg['templates']['reminder']['enabled']:
            rows=con.execute("SELECT i.*,o.updated AS reminder_time FROM invoices i JOIN billing_outbox o ON o.invoice_id=i.id AND o.kind='reminder' AND o.status='sent' JOIN billing_enrollments e ON e.host=i.host AND e.client_id=i.client_id AND e.enabled=1 WHERE i.status='pending'").fetchall()
        else:
            # Reminder disabled by the operator: the cut date alone governs.
            rows=con.execute("SELECT i.*,NULL AS reminder_time FROM invoices i JOIN billing_enrollments e ON e.host=i.host AND e.client_id=i.client_id AND e.enabled=1 WHERE i.status='pending'").fetchall()
        for inv in rows:
            effective=datetime.combine(date.fromisoformat(inv['cut_date']),datetime.min.time(),TZ)
            if inv['reminder_time'] is not None:effective=max(effective,datetime.fromtimestamp(inv['reminder_time'],TZ)+timedelta(days=cfg['cut_days']))
            if moment>=effective:con.execute("INSERT OR IGNORE INTO billing_actions(invoice_id,kind,original_plan_id,updated) VALUES(?,'cut',?,?)",(inv['id'],inv['plan_id'],time.time()))

def next_action(host,allow_cuts=True):
    with store.db() as con:
        setup(con)
        # Cancel a queued cutoff as soon as this invoice is paid.
        con.execute("UPDATE billing_actions SET status='cancelled' WHERE kind='cut' AND status='queued' AND invoice_id IN (SELECT id FROM invoices WHERE status='paid')")
        row=con.execute("SELECT a.*,i.host,i.client_id,i.username,i.status AS invoice_status FROM billing_actions a JOIN invoices i ON i.id=a.invoice_id WHERE a.status='queued' AND i.host=? AND (a.kind='restore' OR ?=1 OR a.manual=1) ORDER BY CASE WHEN a.kind='restore' THEN 0 ELSE 1 END,a.id LIMIT 1",(host,int(allow_cuts))).fetchone()
        if not row:return None
        con.execute("UPDATE billing_actions SET status='running',updated=? WHERE id=?",(time.time(),row['id']))
        return dict(row)

def request_cut(body,at=None):
    """Corte decidido por el operador (sin depender de WhatsApp): solo facturas pendientes ya vencidas."""
    iid=body.get('invoice_id')
    if type(iid) is not int:raise BillingError('Factura no válida.')
    at=(at or today()).isoformat()
    with store.db() as con:
        setup(con);inv=con.execute('SELECT * FROM invoices WHERE id=?',(iid,)).fetchone()
        if not inv:raise BillingError('Factura no encontrada.',404)
        if inv['status']!='pending':raise BillingError('La factura ya está pagada.',409)
        if inv['due_date']>at:raise BillingError('La factura todavía no ha vencido.',409)
        prev=con.execute("SELECT status FROM billing_actions WHERE invoice_id=? AND kind='cut'",(iid,)).fetchone()
        if prev and prev['status'] in ('queued','running','done'):raise BillingError('El corte de esta factura ya está en curso o aplicado.',409)
        con.execute("INSERT INTO billing_actions(invoice_id,kind,original_plan_id,updated,manual) VALUES(?,'cut',?,?,1) ON CONFLICT(invoice_id,kind) DO UPDATE SET status='queued',error=NULL,manual=1,updated=excluded.updated",(iid,inv['plan_id'],time.time()))

def queue_cut_notice(invoice_id):
    if not settings()['templates']['cut_notice']['enabled']:return
    with store.db() as con:
        setup(con);con.execute("INSERT OR IGNORE INTO billing_outbox(invoice_id,kind,updated) SELECT id,'cut_notice',? FROM invoices WHERE id=? AND status='pending'",(time.time(),invoice_id))

def finish_action(job,status,error=None,original_plan_id=None):
    with store.db() as con:
        setup(con);con.execute('UPDATE billing_actions SET status=?,error=?,original_plan_id=COALESCE(?,original_plan_id),updated=? WHERE id=?',(status,error,original_plan_id,time.time(),job['id']))

def recover_interrupted():
    with store.db() as con:
        setup(con);con.execute("UPDATE billing_outbox SET status='unknown',error='Envío interrumpido. Verifica antes de reintentar.' WHERE status='sending'")
        con.execute("UPDATE billing_actions SET status='unknown',error='Operación interrumpida. Verifica el estado de la RB.' WHERE status='running'")

def view():
    cfg=settings()
    with store.db() as con:
        setup(con)
        invoices=[dict(r) for r in con.execute('SELECT i.*,p.paid_date,p.method,p.reference FROM invoices i LEFT JOIN payments p ON p.invoice_id=i.id ORDER BY i.id DESC LIMIT 500')]
        for inv in invoices:inv['number']=number(inv)
        return {'settings':cfg,'usage':usage(con,limit=cfg['daily_limit']),'template_catalog':mt.catalog(cfg['templates'],cfg['company_name']),'whatsapp_token_ready':bool(wa.TOKEN),'enrollments':[dict(r) for r in con.execute('SELECT * FROM billing_enrollments')],'invoices':invoices,'messages':[dict(r) for r in con.execute('SELECT * FROM billing_outbox ORDER BY id DESC LIMIT 500')],'actions':[dict(r) for r in con.execute('SELECT * FROM billing_actions ORDER BY id DESC LIMIT 500')],'today':today().isoformat()}

def other_overdue(job,at=None):
    at=(at or today()).isoformat()
    with store.db() as con:
        setup(con);return bool(con.execute("SELECT 1 FROM invoices WHERE host=? AND client_id=? AND status='pending' AND due_date<=? LIMIT 1",(job['host'],job['client_id'],at)).fetchone())

def retry(body):
    table='billing_outbox' if body.get('type')=='message' else 'billing_actions' if body.get('type')=='action' else None
    if not table or type(body.get('id')) is not int:raise BillingError('Registro no válido.')
    with store.db() as con:
        setup(con);row=con.execute(f'SELECT * FROM {table} WHERE id=?',(body['id'],)).fetchone()
        if not row or row['status'] not in ('failed','unknown'):raise BillingError('Este registro no admite reintento.',409)
        con.execute(f"UPDATE {table} SET status='queued',error=NULL,updated=? WHERE id=?",(time.time(),body['id']))
