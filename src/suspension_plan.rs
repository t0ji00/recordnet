//! Plan «No Internet»: la cuenta PPPoE sigue habilitada, pero con un perfil restringido.
use crate::router::Rb;
use crate::util::*;
use crate::{client_usage, store};
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub const LIST: &str = "recordnet-no-internet";
pub const PREFIX: &str = "recordnet-ni-";
pub const PLAN_ID: &str = "suspension-no-internet";
const PROFILE_FIELDS: [&str; 4] = [".id", "name", "address-list", "use-ipv6"];
pub const FILTER_FIELDS: [&str; 8] = [".id", "chain", "action", "src-address-list", "dst-address-list", "disabled", "dynamic", "comment"];

pub fn plan(host: &str) -> Value {
    json!({"id": PLAN_ID, "name": "No Internet", "host": host, "profile": "", "binding_kind": "suspension", "price_cents": 0, "currency": "DOP", "active": 1, "revision": 1, "non_billable": true})
}
/// (planes, asignaciones)
pub fn catalog() -> R<(Vec<Value>, Vec<Value>)> {
    store::read(|con| {
        let hosts = store::rows(con, "SELECT host FROM suspension_hosts", [])?;
        let subs = store::rows(con, "SELECT host,client_id,username FROM suspended_clients", [])?;
        Ok((hosts.iter().map(|h| plan(s(h, "host"))).collect(), subs.iter().map(|r| merge(r, &json!({"plan_id": PLAN_ID}))).collect()))
    })
}
pub fn selected(revision: &Value, host: &str) -> R<Value> {
    let known = store::read(|c| store::has(c, "SELECT 1 FROM suspension_hosts WHERE host=?", [host]))?;
    if *revision != json!(1) || !known {
        return err_st(409, "Plan de suspensión no disponible.");
    }
    Ok(plan(host))
}
pub fn variant_name(profile: &str) -> String {
    format!("{PREFIX}{}", &sha256(profile.as_bytes())[..16])
}
/// Las dos primeras reglas activas de forward deben ser las de bloqueo, y no puede haber FastTrack.
pub fn ready(filters: &[Value]) -> bool {
    let on: Vec<&Value> = filters.iter().filter(|r| s(r, "chain") == "forward" && !is_true(r, "disabled") && !is_true(r, "dynamic")).collect();
    if on.len() < 2 || on.iter().any(|r| s(r, "action") == "fasttrack-connection") {
        return false;
    }
    let first = &on[..2];
    let has = |k: &str, c: &str| first.iter().any(|r| s(r, k) == LIST && s(r, "comment") == c);
    first.iter().all(|r| s(r, "action") == "drop") && has("src-address-list", "RecordNet No Internet SRC") && has("dst-address-list", "RecordNet No Internet DST")
}
pub fn original(host: &str, client: &Value) -> R<String> {
    let row = store::read(|c| store::row(c, "SELECT original_profile FROM suspended_clients WHERE host=? AND client_id=?", [host, s(client, "id")]))?;
    Ok(row.map_or(s(client, "profile").to_string(), |r| s(&r, "original_profile").to_string()))
}
/// Devuelve (perfil original, perfil de suspensión), creando este último si falta.
pub fn prepare(rb: &dyn Rb, client: &Value) -> R<(String, String)> {
    if s(client, "source") != "PPP Secrets" || client["enabled"] != json!(true) {
        return err_st(409, "No Internet requiere una cuenta PPPoE local habilitada.");
    }
    if !ready(&rb.get("ip/firewall/filter", &FILTER_FIELDS)?) {
        return err_st(409, "El bloqueo de RecordNet no está listo o se habilitó FastTrack. Revisa las reglas antes de suspender.");
    }
    let base = original(rb.host(), client)?;
    let name = variant_name(&base);
    let find = |rows: &[Value]| rows.iter().find(|p| s(p, "name") == name).cloned();
    let profiles = rb.get("ppp/profile", &PROFILE_FIELDS)?;
    let mut target = find(&profiles);
    if target.is_none() {
        if !profiles.iter().any(|p| s(p, "name") == base) {
            return err_st(409, "El perfil original ya no existe.");
        }
        rb.mutate("PUT", "ppp/profile", Some(&json!({"copy-from": base, "name": name, "address-list": LIST, "use-ipv6": "no"})))?;
        target = find(&rb.get("ppp/profile", &PROFILE_FIELDS)?);
    }
    if !target.is_some_and(|t| s(&t, "address-list") == LIST && matches!(text(&t["use-ipv6"]).as_str(), "no" | "false")) {
        return err_st(502, "No se pudo verificar el perfil de suspensión. No se modificó la cuenta.");
    }
    Ok((base, name))
}
pub fn mark(host: &str, client: &Value, base: &str, name: &str) -> R<()> {
    store::write(|con| {
        con.execute("INSERT INTO suspended_clients VALUES(?,?,?,?,?,?) ON CONFLICT(host,client_id) DO UPDATE SET username=excluded.username,suspension_profile=excluded.suspension_profile",
            params![host, s(client, "id"), s(client, "username"), base, name, now()])?;
        Ok(())
    })
}
pub fn clear(host: &str, client_id: &str) -> R<()> {
    store::write(|con| {
        con.execute("DELETE FROM suspended_clients WHERE host=? AND client_id=?", [host, client_id])?;
        Ok(())
    })
}
/// Cierra las sesiones del cliente para que tome su perfil nuevo. Con `purge` también corta sus conexiones abiertas.
pub fn reconnect(rb: &dyn Rb, username: &str, purge: bool, fixed: &str) -> R<()> {
    let mut addresses: HashSet<String> = ip4(fixed).map(|i| i.to_string()).into_iter().collect();
    for session in rb.get("ppp/active", &[".id", "name", "service", "address"])? {
        let sid = s(&session, ".id");
        if s(&session, "name") == username && s(&session, "service") == "pppoe" && rid(sid) {
            addresses.extend(ip4(s(&session, "address")).map(|i| i.to_string()));
            client_usage::note_action(username, "service");
            rb.mutate("DELETE", &format!("ppp/active/{sid}"), None)?;
        }
    }
    if purge && !addresses.is_empty() {
        const ENDS: [&str; 5] = [".id", "src-address", "dst-address", "reply-src-address", "reply-dst-address"];
        for c in rb.get("ip/firewall/connection", &ENDS)? {
            if rid(s(&c, ".id")) && ENDS[1..].iter().any(|k| addresses.contains(s(&c, k).split(':').next().unwrap_or(""))) {
                rb.mutate("DELETE", &format!("ip/firewall/connection/{}", s(&c, ".id")), None)?;
            }
        }
    }
    Ok(())
}
pub fn enrich(snapshot: &mut Value) -> R<()> {
    let host = s(snapshot, "host").to_string();
    let rows = store::write(|con| {
        con.execute("INSERT OR IGNORE INTO suspension_hosts VALUES(?)", [&host])?;
        store::rows(con, "SELECT * FROM suspended_clients WHERE host=?", [&host])
    })?;
    let rows: HashMap<&str, &Value> = rows.iter().map(|r| (s(r, "client_id"), r)).collect();
    for c in snapshot["clients"].as_array_mut().into_iter().flatten() {
        let Some(row) = rows.get(s(c, "id")) else { continue };
        if c["profile"] == row["suspension_profile"] {
            c["commercial_plan"] = merge(&plan(&host), &json!({"plan_id": PLAN_ID}));
            c["suspended"] = json!(true);
            c["original_profile"] = row["original_profile"].clone();
        } else {
            clear(&host, s(c, "id"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    fn rules() -> Value {
        json!([{"chain": "forward", "action": "drop", "src-address-list": LIST, "comment": "RecordNet No Internet SRC"},
               {"chain": "forward", "action": "drop", "dst-address-list": LIST, "comment": "RecordNet No Internet DST"}])
    }
    #[test]
    fn exige_las_reglas_en_orden_y_sin_fasttrack() {
        let r = arr(&rules()).to_vec();
        assert!(ready(&r));
        assert!(!ready(&r[..1]));
        let with = |x: Value, at: usize| { let mut v = r.clone(); v.insert(at, x); v };
        assert!(!ready(&with(json!({"chain": "forward", "action": "accept"}), 0)));
        assert!(!ready(&with(json!({"chain": "forward", "action": "fasttrack-connection"}), 2)));
        assert!(ready(&with(json!({"chain": "forward", "action": "fasttrack-connection", "disabled": "true"}), 0)));
    }
    #[test]
    fn suspende_y_restaura() {
        let _db = store::test_db();
        let rb = FakeRb::default().with("ip/firewall/filter", rules()).with("ppp/profile", json!([{".id": "*1", "name": "25M"}]))
            .with("ppp/active", json!([{".id": "*A", "name": "ana", "service": "pppoe", "address": "192.168.50.9"}, {".id": "*B", "name": "bea", "service": "pppoe", "address": "192.168.50.10"}]))
            .with("ip/firewall/connection", json!([{".id": "*C1", "src-address": "192.168.50.9:5000"}, {".id": "*C2", "src-address": "192.168.50.90:5000"}]));
        let client = json!({"id": "*1", "username": "ana", "source": "PPP Secrets", "enabled": true, "profile": "25M"});
        let (base, name) = prepare(&rb, &client).unwrap();
        mark("router.example", &client, &base, &name).unwrap();
        reconnect(&rb, "ana", true, "").unwrap();
        let log: Vec<_> = rb.log().into_iter().map(|w| format!("{} {}", w.0, w.1)).collect();
        assert_eq!(log, ["PUT ppp/profile", "DELETE ppp/active/*A", "DELETE ip/firewall/connection/*C1"]);
        let mut snap = json!({"host": "router.example", "clients": [merge(&client, &json!({"profile": name}))]});
        enrich(&mut snap).unwrap();
        assert_eq!(snap["clients"][0]["suspended"], true);
        assert_eq!(original("router.example", &snap["clients"][0]).unwrap(), "25M");
        snap["clients"][0]["profile"] = json!("25M");
        enrich(&mut snap).unwrap();
        assert!(catalog().unwrap().1.is_empty());
    }
}
