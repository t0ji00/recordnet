//! Planes tomados de las colas simples dedicadas de la RB; solo se cambia su velocidad.
use crate::plan_catalog::{valid_name, valid_price};
use crate::router::Rb;
use crate::store::{read, row, rows, write};
use crate::util::*;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub const FIELDS: [&str; 7] = [".id", "name", "target", "max-limit", "dynamic", "disabled", "parent"];
/// Perfil sin límite de velocidad: la velocidad la pone la cola del plan.
pub const PLAN_PROFILE: &str = "RecordNet-planes";
pub const QUEUE_COMMENT: &str = "RecordNet plan";
/// El mismo tipo que el resto de colas (menos paquetes perdidos).
pub const QUEUE_TYPE: &str = "fq-codel-rn/fq-codel-rn";
pub const PROFILE_COPY: [&str; 8] = ["local-address", "remote-address", "dns-server", "change-tcp-mss", "only-one", "address-list", "use-encryption", "use-compression"];

fn rate_number(t: &str) -> R<i64> {
    let Some(m) = re!(r"\A([0-9]+(?:\.[0-9]+)?)([kKmMgG]?)\z").captures(t) else { return err("Velocidad no válida.") };
    let unit = match m[2].to_lowercase().as_str() {
        "k" => 1e3,
        "m" => 1e6,
        "g" => 1e9,
        _ => 1.0,
    };
    let n = m[1].parse::<f64>().unwrap_or(f64::MAX) * unit;
    if n > 1e12 || n.fract() != 0.0 {
        return err("Velocidad fuera de rango.");
    }
    Ok(n as i64)
}
/// «10M/30M» -> «10000000/30000000»
pub fn rate_pair(t: &str) -> R<String> {
    match t.split('/').collect::<Vec<_>>()[..] {
        [a, b] => Ok(format!("{}/{}", rate_number(a)?, rate_number(b)?)),
        _ => err("Usa velocidad subida/descarga."),
    }
}
fn rate_name(rate: &str) -> String {
    let (up, down) = rate.split_once('/').unwrap_or(("0", "0"));
    let mb = |t: &str| fmt_g(t.parse::<f64>().unwrap_or(0.0) / 1e6);
    if up == down { format!("{} Mbps", mb(down)) } else { format!("{} Mbps ↓ / {} Mbps ↑", mb(down), mb(up)) }
}
pub fn version(q: &Value) -> String {
    fingerprint(q, &FIELDS)
}
/// IP del destino si la cola es de una sola dirección.
pub fn single_target(q: &Value) -> Option<String> {
    let (ip, net) = Net::interface(s(q, "target"))?;
    (net.prefix == 32).then(|| ip.to_string())
}
fn is_static(q: &Value) -> bool {
    !is_true(q, "dynamic")
}
/// IP conocidas de un cliente: las de sus sesiones y la fija de su cuenta.
fn client_ips(c: &Value) -> HashSet<String> {
    let mut ips: HashSet<String> = s(c, "address").split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    ips.extend(Some(s(&c["account"], "remote-address").to_string()).filter(|t| !t.is_empty()));
    ips
}
/// Vincula cada cliente con su cola, solo si es única, dedicada y estática.
fn discover(host: &str, clients: &[Value], queues: &[Value]) -> R<()> {
    let eligible: Vec<(&Value, String)> = queues.iter().filter(|q| is_static(q)).filter_map(|q| Some((q, single_target(q)?))).collect();
    let mut owners: HashMap<String, Vec<&str>> = HashMap::new();
    for c in clients {
        for ip in client_ips(c) {
            owners.entry(ip).or_default().push(s(c, "id"));
        }
    }
    let mut matches = vec![];
    for c in clients.iter().filter(|c| s(c, "source") == "PPP Secrets") {
        let (ips, id) = (client_ips(c), s(c, "id"));
        let mut found: Vec<_> = eligible.iter().filter(|(q, ip)| q["name"] == c["username"] && (ips.is_empty() || ips.contains(ip))).collect();
        if found.len() != 1 {
            found = eligible.iter().filter(|(_, ip)| ips.contains(ip)).collect();
        }
        let [(q, ip)] = found[..] else { continue };
        // La misma IP no puede ser también de otra cuenta.
        if owners.get(ip).is_some_and(|o| o.iter().any(|x| *x != id)) {
            continue;
        }
        if let Ok(rate) = rate_pair(s(q, "max-limit")) {
            matches.push((c, *q, rate));
        }
    }
    write(|con| {
        let previous = rows(con, "SELECT b.*,p.rate_limit FROM queue_bindings b JOIN queue_plans p ON p.id=b.plan_id WHERE b.host=?", [host])?;
        let previous: HashMap<&str, &Value> = previous.iter().map(|r| (s(r, "client_id"), r)).collect();
        con.execute("DELETE FROM queue_bindings WHERE host=?", [host])?;
        for (c, q, rate) in &matches {
            let old = previous.get(s(c, "id")).filter(|o| s(o, "queue_id") == s(q, ".id") && o["target"] == q["target"] && o["queue_name"] == q["name"] && s(o, "rate_limit") == rate);
            let pid = match old {
                Some(o) => s(o, "plan_id").to_string(),
                None => {
                    let same = rows(con, "SELECT id FROM queue_plans WHERE host=? AND rate_limit=? AND active=1", [host, rate])?;
                    if let [one] = &same[..] {
                        s(one, "id").to_string()
                    } else {
                        let pid = format!("queue-{}", uuid4());
                        con.execute("INSERT INTO queue_plans(id,name,host,rate_limit,updated) VALUES(?,?,?,?,?)", params![pid, rate_name(rate), host, rate, now()])?;
                        pid
                    }
                }
            };
            con.execute("INSERT INTO queue_bindings VALUES(?,?,?,?,?,?,?)", [host, s(c, "id"), s(c, "username"), s(q, ".id"), s(q, "name"), s(q, "target"), &pid])?;
        }
        Ok(())
    })
}
fn as_plan(p: &Value) -> Value {
    merge(p, &json!({"binding_kind": "queue", "profile": "", "price_pending": p["price_cents"].is_null()}))
}
/// (planes, asignaciones)
pub fn catalog() -> R<(Vec<Value>, Vec<Value>)> {
    read(|con| {
        let plans = rows(con, "SELECT * FROM queue_plans ORDER BY name", [])?;
        Ok((plans.iter().map(as_plan).collect(), rows(con, "SELECT host,client_id,username,plan_id FROM queue_bindings", [])?))
    })
}
pub fn enrich(snapshot: &mut Value) -> R<()> {
    let Some(queues) = snapshot["simple_queues"].as_array().cloned() else { return Ok(()) };
    let host = s(snapshot, "host").to_string();
    discover(&host, arr(&snapshot["clients"]), &queues)?;
    let bound = read(|c| rows(c, "SELECT b.*,p.name,p.rate_limit,p.price_cents,p.currency,p.revision,p.active FROM queue_bindings b JOIN queue_plans p ON b.plan_id=p.id WHERE b.host=?", [&host]))?;
    let bound: HashMap<&str, &Value> = bound.iter().map(|r| (s(r, "client_id"), r)).collect();
    let queues: HashMap<&str, &Value> = queues.iter().map(|q| (s(q, ".id"), q)).collect();
    for c in snapshot["clients"].as_array_mut().into_iter().flatten() {
        let Some((b, q)) = bound.get(s(c, "id")).and_then(|b| Some((b, queues.get(s(b, "queue_id"))?))) else { continue };
        c["queue_binding"] = json!({"id": b["queue_id"], "version": version(q), "rate_limit": b["rate_limit"], "target": b["target"]});
        c["commercial_plan"] = merge(b, &json!({"profile": c["profile"], "price_pending": b["price_cents"].is_null(), "binding_kind": "queue"}));
    }
    Ok(())
}
pub fn selected(pid: &str, revision: &Value, host: &str) -> R<Value> {
    match read(|c| row(c, "SELECT * FROM queue_plans WHERE id=?", [pid]))? {
        Some(p) if s(&p, "host") == host && num(&p, "active") != 0 && p["revision"] == *revision => Ok(as_plan(&p)),
        _ => err_st(409, "El plan cambió o está inactivo. Actualiza antes de continuar."),
    }
}
/// La cola debe seguir siendo la misma que se vinculó.
pub fn check_queue<'a>(q: Option<&'a Value>, b: &Value) -> R<&'a Value> {
    q.filter(|q| q["name"] == b["queue_name"] && q["target"] == b["target"] && is_static(q)).ok_or_else(|| Fail::st(409, "La cola cambió en la RB. Actualiza antes de guardar."))
}
pub fn save(rb: &dyn Rb, v: &Value) -> R<Value> {
    let id = s(v, "id");
    let (plan, bindings) = read(|c| Ok((row(c, "SELECT * FROM queue_plans WHERE id=?", [id])?, rows(c, "SELECT * FROM queue_bindings WHERE plan_id=?", [id])?)))?;
    let Some(p) = plan.filter(|p| s(p, "host") == rb.host() && p["revision"] == v["revision"]) else { return err_st(409, "El plan cambió. Actualiza antes de editar.") };
    let Some(name) = valid_name(&v["name"]) else { return err("Nombre de plan no válido.") };
    let price = valid_price(&v["price_cents"]);
    if price.is_none() && !v["price_cents"].is_null() {
        return err("Precio no válido.");
    }
    let (Some(active), currency @ ("DOP" | "USD")) = (v["active"].as_bool(), s(v, "currency")) else { return err("Moneda o estado no válido.") };
    let before = s(&p, "rate_limit");
    let rate = rate_pair(&text(v.get("rate_limit").unwrap_or(&p["rate_limit"])))?;
    let event = |con: &rusqlite::Connection, event: &str, details: Value| con.execute("INSERT INTO queue_plan_events(plan_id,created,event,details) VALUES(?,?,?,?)", params![id, now(), event, details.to_string()]);
    let mut changed: Vec<&str> = vec![];
    if rate != before {
        if !rb.write_enabled() {
            return err_st(403, "Habilita la gestión de la RB para cambiar velocidades.");
        }
        if v["confirm"] != p["name"] {
            return err("Confirma el nombre exacto del plan para actualizar sus clientes.");
        }
        let queues = rb.get("queue/simple", &FIELDS)?;
        for b in &bindings {
            let q = check_queue(queues.iter().find(|q| s(q, ".id") == s(b, "queue_id")), b)?;
            if rate_pair(s(q, "max-limit"))? != before {
                return err_st(409, "Una velocidad cambió fuera de RecordNet. Actualiza antes de guardar.");
            }
        }
        for b in &bindings {
            if rb.mutate("PATCH", &format!("queue/simple/{}", s(b, "queue_id")), Some(&json!({"max-limit": rate}))).is_err() {
                write(|con| Ok(event(con, "partial_or_unknown", json!({"confirmed_ids": changed, "requested_rate": rate}))?))?;
                return err_st(502, "No se confirmó la actualización completa. Algunas colas pueden haber cambiado. Actualiza los datos antes de reintentar.");
            }
            changed.push(s(b, "queue_id"));
        }
    }
    write(|con| {
        con.execute("UPDATE queue_plans SET name=?,rate_limit=?,price_cents=?,currency=?,active=?,revision=revision+1,updated=? WHERE id=?", params![name, rate, price, currency, active, now(), id])?;
        event(con, "updated", json!({"rate_before": before, "rate_after": rate, "queues_changed": changed.len()}))?;
        Ok(())
    })?;
    crate::plan_catalog::catalog()
}
/// Cambia la velocidad de la cola del cliente a la del plan.
pub fn apply_to_client(rb: &dyn Rb, client: &Value, plan: &Value) -> R<()> {
    let key = [rb.host(), s(client, "id")];
    let Some(b) = read(|c| row(c, "SELECT * FROM queue_bindings WHERE host=? AND client_id=?", key))? else {
        return err_st(409, "Este cliente no tiene una cola dedicada vinculada. No se cambiará su velocidad.");
    };
    let queues = rb.get("queue/simple", &FIELDS)?;
    // Se comprueba que sea la misma cola; que su velocidad haya cambiado no impide cambiar el plan.
    check_queue(queues.iter().find(|q| s(q, ".id") == s(&b, "queue_id")), &b)?;
    rb.mutate("PATCH", &format!("queue/simple/{}", s(&b, "queue_id")), Some(&json!({"max-limit": plan["rate_limit"]})))?;
    write(|con| {
        con.execute("UPDATE queue_bindings SET plan_id=? WHERE host=? AND client_id=?", [s(plan, "id"), key[0], key[1]])?;
        Ok(())
    })
}
pub fn fixed_ip(client: &Value) -> Option<String> {
    ip4(s(&client["account"], "remote-address").trim()).map(|i| i.to_string())
}
/// Perfil igual al del cliente pero sin límite, para que no haya una cola dinámica que pise la del plan.
pub fn ensure_plan_profile(rb: &dyn Rb, client: &Value) -> R<&'static str> {
    let mut fields = vec![".id", "name", "rate-limit"];
    fields.extend(PROFILE_COPY);
    let profiles = rb.get("ppp/profile", &fields)?;
    let find = |name: &str| profiles.iter().find(|p| s(p, "name") == name);
    if find(PLAN_PROFILE).is_none() {
        let mut body = json!({"name": PLAN_PROFILE});
        if let Some(src) = find(s(client, "profile")).or(find("default")) {
            for k in PROFILE_COPY.iter().filter(|k| !text(&src[**k]).is_empty()) {
                body[*k] = json!(text(&src[*k]));
            }
        }
        rb.mutate("PUT", "ppp/profile", Some(&body))?;
    }
    Ok(PLAN_PROFILE)
}
/// Cola dedicada para un cliente con IP fija que aún no tenía cola propia.
pub fn create_queue(rb: &dyn Rb, client: &Value, plan: &Value) -> R<()> {
    let Some(ip) = fixed_ip(client) else { return err_st(409, "Este cliente no tiene IP fija: ponle una IP fija para poder asignarle un plan.") };
    let (user, rate, target) = (&client["username"], &plan["rate_limit"], format!("{ip}/32"));
    let mut queues = rb.get("queue/simple", &FIELDS)?;
    queues.retain(is_static);
    let by_name = queues.iter().find(|q| q["name"] == *user);
    if let Some(q) = queues.iter().find(|q| single_target(q).as_ref() == Some(&ip)) {
        // Ya hay una cola para esa IP (por ejemplo, de un cliente anterior): se adopta.
        let mut body = json!({"max-limit": rate});
        if q["name"] != *user && by_name.is_none() {
            body["name"] = user.clone();
        }
        return rb.mutate("PATCH", &format!("queue/simple/{}", s(q, ".id")), Some(&body));
    }
    if let Some(q) = by_name {
        // Su cola apunta a una IP vieja: se mueve a la actual.
        return rb.mutate("PATCH", &format!("queue/simple/{}", s(q, ".id")), Some(&json!({"target": target, "max-limit": rate})));
    }
    rb.mutate("PUT", "queue/simple", Some(&json!({"name": user, "target": target, "max-limit": rate, "comment": QUEUE_COMMENT, "queue": QUEUE_TYPE})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    use crate::store::test_db;
    #[test]
    fn velocidades() {
        assert_eq!(rate_pair("10M/30M").unwrap(), "10000000/30000000");
        assert_eq!(rate_pair("512k/1.5m").unwrap(), "512000/1500000");
        assert!(rate_pair("10M").is_err() && rate_pair("a/b").is_err() && rate_pair("0.5/1").is_err() && rate_pair("2000G/1").is_err());
        assert_eq!(rate_name("10000000/30000000"), "30 Mbps ↓ / 10 Mbps ↑");
        assert_eq!(rate_name("30000000/30000000"), "30 Mbps");
    }
    fn queue(id: &str, name: &str, ip: &str) -> Value {
        json!({".id": id, "name": name, "target": format!("{ip}/32"), "max-limit": "10000000/30000000", "dynamic": "false"})
    }
    #[test]
    fn descubre_y_edita() {
        let _db = test_db();
        let queues = json!([queue("*1", "ana", "192.168.50.10"), queue("*2", "bea", "192.168.50.11"), {".id": "*3", "name": "red", "target": "192.168.50.0/24", "max-limit": "1M/1M"}]);
        let mut snap = json!({"host": "router.example", "simple_queues": queues, "clients": [
            {"id": "*A", "username": "ana", "source": "PPP Secrets", "address": "192.168.50.10", "profile": "p"},
            {"id": "*B", "username": "beatriz", "source": "PPP Secrets", "account": {"remote-address": "192.168.50.11"}, "profile": "p"},
            {"id": "*C", "username": "carlos", "source": "PPP Secrets", "address": "192.168.50.12", "profile": "p"}]});
        enrich(&mut snap).unwrap();
        let c = &snap["clients"];
        assert_eq!(c[0]["commercial_plan"]["plan_id"], c[1]["commercial_plan"]["plan_id"]);
        assert!(c[2].get("commercial_plan").is_none());
        let (plans, subs) = catalog().unwrap();
        assert_eq!((plans.len(), subs.len()), (1, 2));
        let rb = FakeRb::default().with("queue/simple", queues.clone());
        let mut edit = json!({"id": plans[0]["id"], "revision": 1, "name": "Hogar", "price_cents": 150000, "currency": "DOP", "active": true, "rate_limit": "20M/40M"});
        assert!(save(&rb, &edit).unwrap_err().msg.contains("nombre exacto"));
        edit["confirm"] = plans[0]["name"].clone();
        save(&rb, &edit).unwrap();
        assert_eq!(rb.log().len(), 2);
        assert_eq!(catalog().unwrap().0[0]["rate_limit"], "20000000/40000000");
    }
    #[test]
    fn crea_adopta_o_mueve_la_cola() {
        let client = json!({"username": "ana", "account": {"remote-address": "192.168.50.10"}});
        let plan = json!({"rate_limit": "1000/2000"});
        for (queues, want) in [
            (json!([]), ("PUT", "queue/simple", json!({"name": "ana", "target": "192.168.50.10/32", "max-limit": "1000/2000", "comment": QUEUE_COMMENT, "queue": QUEUE_TYPE}))),
            (json!([queue("*1", "viejo", "192.168.50.10")]), ("PATCH", "queue/simple/*1", json!({"max-limit": "1000/2000", "name": "ana"}))),
            (json!([queue("*1", "ana", "192.168.50.99")]), ("PATCH", "queue/simple/*1", json!({"target": "192.168.50.10/32", "max-limit": "1000/2000"}))),
        ] {
            let rb = FakeRb::default().with("queue/simple", queues);
            create_queue(&rb, &client, &plan).unwrap();
            assert_eq!(rb.log(), [(want.0.to_string(), want.1.to_string(), want.2)]);
        }
        assert!(create_queue(&FakeRb::default(), &json!({"username": "x"}), &plan).is_err());
    }
}
