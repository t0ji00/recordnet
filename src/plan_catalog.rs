//! Planes comerciales y qué cliente tiene cada uno. Nunca guarda contraseñas.
use crate::store::{read, row, rows, write};
use crate::util::*;
use crate::{queue_plans, suspension_plan};
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// Dirección actual de una RB que antes se conectó con otra (alias guardado con `recordnet unificar-host`).
pub fn canonical_host(host: &str) -> R<String> {
    let r = read(|c| row(c, "SELECT host FROM host_aliases WHERE alias=?", [host.to_lowercase()]))?;
    Ok(r.map_or(host.to_string(), |r| s(&r, "host").to_string()))
}
pub fn catalog() -> R<Value> {
    let (mut plans, mut subs) = read(|c| Ok((rows(c, "SELECT * FROM plans ORDER BY name COLLATE NOCASE", [])?, rows(c, "SELECT * FROM subscriptions", [])?)))?;
    let (qp, qs) = queue_plans::catalog()?;
    let (sp, ss) = suspension_plan::catalog()?;
    let cut: HashSet<(&str, &str)> = ss.iter().map(|r| (s(r, "host"), s(r, "client_id"))).collect();
    subs.extend(qs);
    subs.retain(|r| !cut.contains(&(s(r, "host"), s(r, "client_id"))));
    subs.extend(ss.iter().cloned());
    plans.extend(qp);
    plans.extend(sp);
    Ok(json!({"plans": plans, "subscriptions": subs}))
}
pub fn valid_price(v: &Value) -> Option<i64> {
    int(v).filter(|p| (0..=100_000_000).contains(p))
}
pub fn valid_name(v: &Value) -> Option<&str> {
    v.as_str().filter(|n| n.chars().count() <= 100).map(|n| n.trim()).filter(|n| !n.is_empty())
}
pub fn save(body: &Value, host: Option<&str>, profiles: &HashSet<String>) -> R<Value> {
    let v = &body["plan"];
    if !v.is_object() {
        return err("Datos de plan no válidos.");
    }
    let Some(name) = valid_name(&v["name"]) else { return err("Escribe un nombre de hasta 100 caracteres.") };
    let Some(price) = valid_price(&v["price_cents"]) else { return err("El precio debe ser un importe positivo o cero, con hasta dos decimales.") };
    let (currency, active) = (s(v, "currency"), v["active"].as_bool());
    let (Some(active), "DOP" | "USD") = (active, currency) else { return err("Moneda o estado no válido.") };
    let Some(host) = host else { return err_st(409, "Conecta una RB para vincular el plan a uno de sus perfiles.") };
    let (id, profile) = (s(v, "id"), s(v, "profile"));
    write(|con| {
        let prev = row(con, "SELECT * FROM plans WHERE id=?", [id])?;
        if !id.is_empty() && prev.is_none() {
            return err_st(409, "El plan ya no existe.");
        }
        if prev.as_ref().is_some_and(|p| s(p, "host") != host || p["revision"] != v["revision"]) {
            return err_st(409, "El plan o la conexión cambió. Actualiza antes de editar.");
        }
        let same = prev.as_ref().is_some_and(|p| s(p, "profile") == profile);
        if !profiles.contains(profile) && (!same || active) {
            return err_st(409, "Selecciona un perfil existente de la RB conectada.");
        }
        if prev.is_some() && !same && row(con, "SELECT 1 FROM subscriptions WHERE plan_id=?", [id])?.is_some() {
            return err_st(409, "Este plan tiene clientes asignados. Crea otro plan para cambiar su perfil de RB.");
        }
        if row(con, "SELECT 1 FROM plans WHERE host=? AND lower(name)=lower(?) AND id!=?", [host, name, id])?.is_some() {
            return err_st(409, "Ya existe un plan con ese nombre en esta RB.");
        }
        let pid = if prev.is_some() { id.to_string() } else { uuid4() };
        let revision = prev.map_or(0, |p| num(&p, "revision")) + 1;
        con.execute("INSERT INTO plans VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,profile=excluded.profile,price_cents=excluded.price_cents,currency=excluded.currency,active=excluded.active,revision=excluded.revision,updated=excluded.updated",
            params![pid, name, host, profile, price, currency, active, revision, now()])?;
        Ok(())
    })?;
    catalog()
}
/// El plan elegido, si no cambió desde que se mostró.
pub fn selected(pid: &str, revision: &Value, host: &str) -> R<Value> {
    if pid == suspension_plan::PLAN_ID {
        return suspension_plan::selected(revision, host);
    }
    if pid.starts_with("queue-") {
        return queue_plans::selected(pid, revision, host);
    }
    match read(|c| row(c, "SELECT * FROM plans WHERE id=?", [pid]))? {
        Some(p) if num(&p, "active") != 0 && s(&p, "host") == host && p["revision"] == *revision => Ok(p),
        _ => err_st(409, "El plan cambió, está inactivo o pertenece a otra RB. Actualiza y vuelve a elegirlo."),
    }
}
pub fn assign(host: &str, client_id: &str, username: &str, plan: &Value) -> R<()> {
    let (pid, price, currency) = (s(plan, "id"), num(plan, "price_cents"), s(plan, "currency"));
    write(|con| {
        con.execute("INSERT OR REPLACE INTO subscriptions VALUES(?,?,?,?,?,?,?,?)", params![host, client_id, username, pid, s(plan, "profile"), price, currency, now()])?;
        con.execute("INSERT INTO subscription_events(host,client_id,username,plan_id,price_cents,currency,created,event) VALUES(?,?,?,?,?,?,?,'assigned')", params![host, client_id, username, pid, price, currency, now()])?;
        Ok(())
    })
}
fn drop_sub(con: &rusqlite::Connection, r: &Value, event: &str) -> R<()> {
    con.execute("DELETE FROM subscriptions WHERE host=? AND client_id=?", [s(r, "host"), s(r, "client_id")])?;
    con.execute("INSERT INTO subscription_events(host,client_id,username,created,event) VALUES(?,?,?,?,?)", params![s(r, "host"), s(r, "client_id"), s(r, "username"), now(), event])?;
    Ok(())
}
pub fn unassign(host: &str, client_id: &str) -> R<()> {
    write(|con| match row(con, "SELECT * FROM subscriptions WHERE host=? AND client_id=?", [host, client_id])? {
        Some(r) => drop_sub(con, &r, "unassigned"),
        None => Ok(()),
    })
}
/// Si el perfil se cambió fuera de RecordNet, la asignación deja de valer: nunca se inventa un precio.
fn reconcile(host: &str, clients: &[Value]) -> R<()> {
    let by_id: HashMap<&str, &Value> = clients.iter().map(|c| (s(c, "id"), c)).collect();
    write(|con| {
        for r in rows(con, "SELECT * FROM subscriptions WHERE host=?", [host])? {
            match by_id.get(s(&r, "client_id")) {
                Some(c) if c["profile"] == r["profile"] => {
                    if c["username"] != r["username"] {
                        con.execute("UPDATE subscriptions SET username=? WHERE host=? AND client_id=?", [s(c, "username"), host, s(&r, "client_id")])?;
                    }
                }
                _ => drop_sub(con, &r, "removed_or_profile_changed")?,
            }
        }
        Ok(())
    })
}
/// Pone a cada cliente su plan comercial, su cola y si está suspendido.
pub fn enrich(snapshot: &mut Value) -> R<()> {
    let host = s(snapshot, "host").to_string();
    reconcile(&host, arr(&snapshot["clients"]))?;
    let all = catalog()?;
    let plans: HashMap<&str, &Value> = arr(&all["plans"]).iter().map(|p| (s(p, "id"), p)).collect();
    let subs: HashMap<&str, &Value> = arr(&all["subscriptions"])
        .iter()
        .filter(|r| s(r, "host") == host && !r["profile"].is_null() && s(r, "plan_id") != suspension_plan::PLAN_ID)
        .map(|r| (s(r, "client_id"), r))
        .collect();
    for c in snapshot["clients"].as_array_mut().into_iter().flatten() {
        let sub = subs.get(s(c, "id")).and_then(|r| Some((r, plans.get(s(r, "plan_id"))?)));
        c["commercial_plan"] = sub.map_or(Value::Null, |(r, p)| merge(r, &json!({"name": p["name"]})));
    }
    queue_plans::enrich(snapshot)?;
    suspension_plan::enrich(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_db;
    fn profiles() -> HashSet<String> {
        ["30M".to_string(), "50M".to_string()].into()
    }
    #[test]
    fn ciclo_de_un_plan() {
        let _db = test_db();
        let plan = |v: Value| json!({"plan": merge(&json!({"name": "Hogar", "profile": "30M", "price_cents": 150000, "currency": "DOP", "active": true}), &v)});
        let cat = save(&plan(json!({})), Some("rb.example"), &profiles()).unwrap();
        let p = cat["plans"][0].clone();
        assert_eq!((num(&p, "revision"), num(&p, "price_cents")), (1, 150000));
        assert!(save(&plan(json!({"name": "HOGAR"})), Some("rb.example"), &profiles()).is_err());
        assert!(save(&plan(json!({"name": "X", "profile": "nada"})), Some("rb.example"), &profiles()).is_err());
        assert!(save(&plan(json!({"name": "X", "price_cents": 1.5})), Some("rb.example"), &profiles()).is_err());
        let id = s(&p, "id");
        assign("rb.example", "*1", "ana", &selected(id, &json!(1), "rb.example").unwrap()).unwrap();
        assert!(selected(id, &json!(2), "rb.example").is_err() && selected(id, &json!(1), "otra").is_err());
        assert!(save(&plan(json!({"id": id, "revision": 1, "profile": "50M"})), Some("rb.example"), &profiles()).unwrap_err().msg.contains("clientes asignados"));
        let mut snap = json!({"host": "rb.example", "clients": [{"id": "*1", "username": "ana2", "profile": "30M"}]});
        enrich(&mut snap).unwrap();
        assert_eq!(snap["clients"][0]["commercial_plan"]["name"], "Hogar");
        assert_eq!(snap["clients"][0]["commercial_plan"]["price_cents"], 150000);
        snap["clients"][0]["profile"] = json!("50M");
        enrich(&mut snap).unwrap();
        assert!(snap["clients"][0]["commercial_plan"].is_null());
        assert_eq!(catalog().unwrap()["subscriptions"], json!([]));
    }
}
