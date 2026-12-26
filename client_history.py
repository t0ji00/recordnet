"""Last observed PPP session metadata; never used to authorize router writes."""
import json
import plan_catalog as store

FIELDS=('address','caller_id','uptime','rx_bytes','tx_bytes')

def enrich(snapshot):
    with store.db() as con:
        con.execute('CREATE TABLE IF NOT EXISTS client_session_history(host TEXT NOT NULL,client_id TEXT NOT NULL,username TEXT NOT NULL,payload TEXT NOT NULL,PRIMARY KEY(host,client_id))')
        rows={r['client_id']:dict(r) for r in con.execute('SELECT * FROM client_session_history WHERE host=?',(snapshot['host'],))}
        for c in snapshot['clients']:
            if c.get('source')!='PPP Secrets':continue
            saved=rows.get(c['id'])
            last=json.loads(saved['payload']) if saved and saved['username']==c['username'] else None
            if c.get('online'):
                last={k:c.get(k) for k in FIELDS};last['observed_at']=snapshot['updated_at']
                con.execute('INSERT INTO client_session_history VALUES(?,?,?,?) ON CONFLICT(host,client_id) DO UPDATE SET username=excluded.username,payload=excluded.payload',(snapshot['host'],c['id'],c['username'],json.dumps(last)))
            c['last_connection']=last
    return snapshot
