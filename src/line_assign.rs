//! Línea de salida de cada cliente (Dedicado, Claro blanca, Claro negra…).
//!
//! En la RB, cada regla de mangle `mark-routing src-address-list=<LISTA>` manda esa lista a su tabla de ruteo;
//! quien no está en ninguna sale por `main`. Cambiar de línea es mover la IP del cliente entre esas listas.
//! RecordNet guarda la elección por usuario y la vuelve a aplicar si el cliente se reconecta con otra IP.
use crate::router::Rb;
use crate::store::{read, rows, write};
use crate::util::*;
use crate::{devices, server};
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const COMMENT: &str = "RecordNet línea: ";
const MAX_CLIENTS: usize = 200;
pub const ENTRY: [&str; 6] = [".id", "list", "address", "comment", "dynamic", "disabled"];

/// usuario -> lista elegida
pub fn assignments() -> R<BTreeMap<String, String>> {
    Ok(read(|c| rows(c, "SELECT username,list FROM client_lines", []))?.iter().map(|r| (s(r, "username").into(), s(r, "list").into())).collect())
}
pub fn save_assignment(username: &str, list: Option<&str>) -> R<()> {
    write(|con| {
        match list {
            Some(l) => con.execute("INSERT INTO client_lines(username,list,updated) VALUES(?,?,?) ON CONFLICT(username) DO UPDATE SET list=excluded.list,updated=excluded.updated", params![username, l, now()])?,
            None => con.execute("DELETE FROM client_lines WHERE username=?", [username])?,
        };
        Ok(())
    })
}

// ---------------------------------------------------------------- qué líneas se pueden elegir
/// Lista de direcciones -> tabla de ruteo, según las reglas mark-routing activas.
pub fn mark_lists(rb: &dyn Rb) -> R<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for m in rb.get("ip/firewall/mangle", &["action", "chain", "src-address-list", "new-routing-mark", "disabled"])? {
        let (list, table) = (s(&m, "src-address-list"), s(&m, "new-routing-mark"));
        if s(&m, "action") == "mark-routing" && !list.is_empty() && !table.is_empty() && !is_true(&m, "disabled") {
            out.entry(list.to_string()).or_insert(table.to_string());
        }
    }
    Ok(out)
}
/// Tabla -> gateways de sus rutas por defecto; el primero es el preferido (menor distancia).
pub fn table_order(rb: &dyn Rb) -> R<HashMap<String, Vec<String>>> {
    let mut routes = rb.get("ip/route", &["dst-address", "gateway", "routing-table", "distance", "disabled"])?;
    routes.retain(|r| s(r, "dst-address") == "0.0.0.0/0" && !is_true(r, "disabled"));
    routes.sort_by_key(|r| to_int(&r["distance"]).filter(|d| *d != 0).unwrap_or(1));
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for r in &routes {
        let table = Some(s(r, "routing-table")).filter(|t| !t.is_empty()).unwrap_or("main");
        let gws = out.entry(table.to_string()).or_default();
        let gw = s(r, "gateway").to_string();
        if !gws.contains(&gw) {
            gws.push(gw);
        }
    }
    Ok(out)
}
/// Opciones del panel: la principal (sin lista) y una por cada lista con tabla propia.
pub fn options(lines: &[Value], table_line: &HashMap<String, String>, marks: &BTreeMap<String, String>, order: &HashMap<String, Vec<String>>) -> Vec<Value> {
    let by_id: HashMap<&str, &Value> = lines.iter().map(|l| (s(l, "id"), l)).collect();
    let name = |id: &str| by_id.get(id).map(|l| s(l, "name")).filter(|n| !n.is_empty()).unwrap_or(id).to_string();
    let main = [("main", None, "main")];
    main.into_iter()
        .chain(marks.iter().map(|(l, t)| (l.as_str(), Some(l), t.as_str())))
        .filter_map(|(key, list, table)| {
            let gws: Vec<&str> = order.get(table)?.iter().map(|g| g.as_str()).filter(|g| by_id.contains_key(g)).collect();
            let preferred = *gws.first()?;
            let current = table_line.get(table);
            Some(json!({"key": key, "list": list, "table": table, "line_id": preferred, "name": name(preferred), "line_active": !empty(&by_id[preferred]["active"]),
                "current_line_id": current, "current_name": current.map(|c| name(c)), "fallback": gws[1..].iter().map(|g| name(g)).collect::<Vec<_>>(), "default": key == "main"}))
        })
        .collect()
}

// ---------------------------------------------------------------- qué hay que tocar en la RB
pub fn valid_ip(t: &str) -> Option<String> {
    ip4(t.trim().split('/').next()?).map(|i| i.to_string())
}
/// IP fija de la cuenta si la tiene (true); si no, las de sus sesiones activas.
pub fn client_ips(client: &Value) -> (Vec<String>, bool) {
    match valid_ip(s(&client["account"], "remote-address")) {
        Some(ip) => (vec![ip], true),
        None => (s(client, "address").split(',').filter_map(valid_ip).collect(), false),
    }
}
pub enum Op {
    Delete(String),
    Add(Value),
}
/// Operaciones para dejar al cliente solo en `target` (None = línea principal).
fn plan(username: &str, ips: &[String], target: Option<&str>, lists: &HashSet<&str>, entries: &[Value]) -> Vec<Op> {
    let tag = format!("{COMMENT}{username}");
    let (mut ops, mut keep) = (vec![], HashSet::new());
    for e in entries.iter().filter(|e| lists.contains(s(e, "list")) && !is_true(e, "dynamic")) {
        let addr = valid_ip(s(e, "address")).unwrap_or_default();
        let here = ips.contains(&addr);
        if !here && s(e, "comment") != tag {
            continue;
        }
        if Some(s(e, "list")) == target && here && !is_true(e, "disabled") {
            keep.insert(addr);
        } else {
            ops.push(Op::Delete(s(e, ".id").to_string()));
        }
    }
    if let Some(list) = target {
        ops.extend(ips.iter().filter(|ip| !keep.contains(*ip)).map(|ip| Op::Add(json!({"list": list, "address": ip, "comment": tag}))));
    }
    ops
}
pub fn run(rb: &dyn Rb, ops: &[Op]) -> R<()> {
    for op in ops {
        match op {
            Op::Delete(id) => rb.mutate("DELETE", &format!("ip/firewall/address-list/{id}"), None)?,
            Op::Add(body) => rb.mutate("PUT", "ip/firewall/address-list", Some(body))?,
        }
    }
    Ok(())
}
pub fn by_username(snapshot: &Value) -> HashMap<&str, &Value> {
    arr(&snapshot["clients"]).iter().map(|c| (s(c, "username"), c)).collect()
}
pub fn apply(rb: &dyn Rb, snapshot: &Value, opts: &[Value], usernames: &Value, option: &Value) -> R<Value> {
    let mut users: Vec<&str> = arr(usernames).iter().filter_map(|u| u.as_str()).collect();
    if users.is_empty() || users.len() > MAX_CLIENTS || users.len() != arr(usernames).len() {
        return err(format!("Elige entre 1 y {MAX_CLIENTS} clientes."));
    }
    let Some(opt) = opts.iter().find(|o| o["key"] == *option) else { return err("Esa línea no existe en la RB.") };
    let target = opt["list"].as_str();
    let lists: HashSet<&str> = opts.iter().filter_map(|o| o["list"].as_str()).collect();
    let clients = by_username(snapshot);
    let missing: Vec<&str> = users.iter().filter(|u| !clients.contains_key(*u)).copied().take(5).collect();
    if !missing.is_empty() {
        return err_st(404, format!("No encontré estos clientes: {}", missing.join(", ")));
    }
    let mut seen = HashSet::new();
    users.retain(|u| seen.insert(*u));
    let entries = rb.get("ip/firewall/address-list", &ENTRY)?;
    let mut results = vec![];
    for u in users {
        let (ips, fixed) = client_ips(clients[u]);
        let ops = plan(u, &ips, target, &lists, &entries);
        run(rb, &ops)?;
        save_assignment(u, target)?;
        devices::set_ip_table(&ips, target.map(|_| s(opt, "table")));
        results.push(json!({"username": u, "ips": ips, "static": fixed, "changes": ops.len(), "pending": ips.is_empty()}));
    }
    Ok(json!({"option": option, "name": opt["name"], "results": results}))
}
/// Vuelve a aplicar lo guardado (IP dinámica que cambió, entrada borrada a mano…). Devuelve cuántos clientes corrigió.
pub fn sync(rb: &dyn Rb, snapshot: &Value, opts: &[Value]) -> R<usize> {
    let saved = assignments()?;
    let lists: HashSet<&str> = opts.iter().filter_map(|o| o["list"].as_str()).collect();
    let clients = by_username(snapshot);
    if saved.is_empty() || lists.is_empty() || clients.is_empty() {
        return Ok(0);
    }
    let entries = rb.get("ip/firewall/address-list", &ENTRY)?;
    let mut fixed = 0;
    for (u, list) in &saved {
        let Some(c) = clients.get(u.as_str()).filter(|_| lists.contains(list.as_str())) else { continue };
        let ips = client_ips(c).0;
        if ips.is_empty() {
            continue;
        }
        let ops = plan(u, &ips, Some(list), &lists, &entries);
        run(rb, &ops)?;
        fixed += !ops.is_empty() as usize;
    }
    Ok(fixed)
}
pub fn start() {
    every(90.0, |_| 60.0, || {
        if let (Some(rb), Some(snap)) = (server::rb(), server::snapshot()) {
            let _ = sync(&*rb, &snap, &devices::line_options());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    use crate::store::test_db;
    #[test]
    fn mueve_y_mantiene_la_linea() {
        let _db = test_db();
        let rb = FakeRb::default()
            .with("ip/firewall/mangle", json!([{"action": "mark-routing", "src-address-list": "CLARO", "new-routing-mark": "to-claro"}, {"action": "accept", "src-address-list": "X", "new-routing-mark": "y"}]))
            .with("ip/route", json!([{"dst-address": "0.0.0.0/0", "gateway": "g2", "distance": "2"}, {"dst-address": "0.0.0.0/0", "gateway": "g1", "distance": "1"}, {"dst-address": "0.0.0.0/0", "gateway": "g2", "routing-table": "to-claro"}]))
            .with("ip/firewall/address-list", json!([{".id": "*1", "list": "otra", "address": "192.168.50.10"}]));
        let lines = [json!({"id": "g1", "name": "Dedicado", "active": true}), json!({"id": "g2", "name": "Claro", "active": false})];
        let opts = options(&lines, &[("main".to_string(), "g1".to_string())].into(), &mark_lists(&rb).unwrap(), &table_order(&rb).unwrap());
        assert_eq!(opts.len(), 2);
        assert_eq!((opts[0]["name"].as_str(), &opts[0]["fallback"]), (Some("Dedicado"), &json!(["Claro"])));
        let snap = json!({"clients": [{"username": "ana", "address": "192.168.50.10"}]});
        let r = apply(&rb, &snap, &opts, &json!(["ana", "ana"]), &json!("CLARO")).unwrap();
        assert_eq!(r["results"], json!([{"username": "ana", "ips": ["192.168.50.10"], "static": false, "changes": 1, "pending": false}]));
        assert_eq!(sync(&rb, &snap, &opts).unwrap(), 0);
        let moved = json!({"clients": [{"username": "ana", "address": "192.168.50.77"}]});
        assert_eq!(sync(&rb, &moved, &opts).unwrap(), 1);
        let list = rb.get("ip/firewall/address-list", &[]).unwrap();
        assert_eq!(list.iter().filter(|e| s(e, "list") == "CLARO").map(|e| s(e, "address")).collect::<Vec<_>>(), ["192.168.50.77"]);
        apply(&rb, &moved, &opts, &json!(["ana"]), &json!("main")).unwrap();
        assert_eq!(rb.get("ip/firewall/address-list", &[]).unwrap().len(), 1);
        assert!(assignments().unwrap().is_empty());
        assert!(apply(&rb, &snap, &opts, &json!(["ana"]), &json!("nada")).is_err());
    }
}
