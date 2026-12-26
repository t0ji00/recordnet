"""Customer contact details kept in RecordNet, independently from RouterOS."""
import time
import plan_catalog as store

class ContactError(Exception):
    def __init__(self,message,status=400):super().__init__(message);self.status=status

def setup(con):
    con.execute('CREATE TABLE IF NOT EXISTS client_contacts(host TEXT NOT NULL,client_id TEXT NOT NULL,phone TEXT NOT NULL,address TEXT NOT NULL,revision INTEGER NOT NULL,updated REAL NOT NULL,PRIMARY KEY(host,client_id))')
    cols={r[1] for r in con.execute('PRAGMA table_info(client_contacts)')}
    for name in ('lat','lng'):
        if name not in cols:con.execute(f'ALTER TABLE client_contacts ADD COLUMN {name} REAL')

def enrich(snapshot):
    with store.db() as con:
        setup(con);rows={r['client_id']:dict(r) for r in con.execute('SELECT * FROM client_contacts WHERE host=?',(snapshot['host'],))}
    for client in snapshot['clients']:
        row=rows.get(client['id'])
        client['contact']={'phone':row['phone'],'address':row['address'],'revision':row['revision']} if row else {'phone':'','address':'','revision':0}
        client['location']={'lat':row['lat'],'lng':row['lng']} if row and row.get('lat') is not None and row.get('lng') is not None else None
    return snapshot

def parse_location(body):
    """Valida lat/lng (grados decimales). Devuelve (lat,lng) o (None,None) para quitar la ubicación."""
    if body.get('clear') is True:return None,None
    try:lat,lng=float(body.get('lat')),float(body.get('lng'))
    except (TypeError,ValueError):raise ContactError('Las coordenadas deben ser números, por ejemplo 18.48611, -69.93121.')
    if lat!=lat or lng!=lng or not -90<=lat<=90 or not -180<=lng<=180:raise ContactError('Coordenadas fuera de rango: la latitud va de -90 a 90 y la longitud de -180 a 180.')
    return round(lat,6),round(lng,6)

def set_location(host,client_id,body):
    """Guarda o quita la ubicación sin tocar teléfono, dirección ni la revisión del contacto."""
    lat,lng=parse_location(body)
    with store.db() as con:
        setup(con)
        con.execute("INSERT INTO client_contacts(host,client_id,phone,address,revision,updated,lat,lng) VALUES(?,?,'','',0,?,?,?) ON CONFLICT(host,client_id) DO UPDATE SET lat=excluded.lat,lng=excluded.lng,updated=excluded.updated",(host,client_id,time.time(),lat,lng))
    return {'lat':lat,'lng':lng} if lat is not None else None

def save(host,client_id,body):
    phone,address=body.get('phone'),body.get('address')
    if not isinstance(phone,str) or len(phone)>40 or any(ord(c)<32 for c in phone):raise ContactError('El teléfono admite hasta 40 caracteres en una línea.')
    if not isinstance(address,str) or len(address)>600 or any(ord(c)<32 and c not in '\n\t' for c in address):raise ContactError('La dirección admite hasta 600 caracteres.')
    with store.db() as con:
        setup(con)
        row=con.execute('SELECT * FROM client_contacts WHERE host=? AND client_id=?',(host,client_id)).fetchone()
        revision=row['revision'] if row else 0
        if body.get('revision')!=revision:raise ContactError('Los datos de contacto cambiaron. Cierra y vuelve a abrir la ficha antes de guardar.',409)
        con.execute('INSERT INTO client_contacts(host,client_id,phone,address,revision,updated) VALUES(?,?,?,?,?,?) ON CONFLICT(host,client_id) DO UPDATE SET phone=excluded.phone,address=excluded.address,revision=excluded.revision,updated=excluded.updated',(host,client_id,phone.strip(),address.strip(),revision+1,time.time()))
    return {'phone':phone.strip(),'address':address.strip(),'revision':revision+1}
