//! Cortes por falta de pago, sin facturas: Pago, Prórroga, Suspender/Reactivar y corte automático.
//!
//! Un cliente suspendido tiene sus IP en la lista `morosos` de la RB; las reglas «RecordNet Morosos - sin internet»
//! le cortan la salida sin tocar su PPPoE y su tráfico web (puerto 80) va a la página de aviso.
//! Las entradas de RecordNet llevan el comentario «RecordNet corte: <usuario>». Si el cliente reconecta con otra IP,
//! el sincronizador mueve la entrada en menos de 1 minuto.
//!
//! Ciclo (día de pago D, según su zona): vence el día D; si no ha pagado, se suspende el día D+6 a las 6:00 a. m.
//! (zona 15 → día 21; zona 30 → día 6 del mes siguiente). Una prórroga añade los días elegidos (por defecto 5).
//! Los ciclos que vencieron antes de activar el corte automático no cuentan.
use crate::line_assign::{self, client_ips, run, valid_ip, Op, ENTRY};
use crate::router::Rb;
use crate::store::{has, payload, read, rows, write};
use crate::util::*;
use crate::{config, server};
use chrono::{Datelike, Days, NaiveDate};
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

pub const LIST: &str = "morosos";
pub const COMMENT: &str = "RecordNet corte: ";
const MAX_CLIENTS: usize = 300;
const MAX_EXTENSION_DAYS: i64 = 60;

pub fn defaults() -> Value {
    json!({"auto_enabled": false, "start_date": null, "cut_days": 6, "cut_hour": 6, "extension_days": 5, "imported": false, "schema": 3,
        "notice_accounts": config::default_accounts(), "notice_title": "Servicio suspendido",
        "notice_text": "Tu servicio de internet está suspendido por falta de pago. Realiza tu pago y comunícate con nosotros para reactivarlo de inmediato.",
        "notice_phone": "", "company_name": "RecordNet"})
}
fn reason_label(reason: &str) -> Option<&'static str> {
    match reason {
        "manual" => Some("Suspendido a mano"),
        "auto" => Some("Corte automático por falta de pago"),
        "importado" => Some("Ya estaba en morosos"),
        _ => None,
    }
}

// ---------------------------------------------------------------- ajustes
pub fn settings() -> R<Value> {
    let stored = read(|c| payload(c, "cut_settings"))?.unwrap_or(json!({}));
    let mut cfg = merge(&defaults(), &stored);
    if to_int(&stored["schema"]).unwrap_or(1) < 3 {
        // Diciembre 2026: se corta 6 días después del día de pago a las 6:00 a. m.
        cfg = merge(&cfg, &json!({"cut_days": 6, "cut_hour": 6, "schema": 3}));
        if empty(&stored["notice_accounts"]) {
            cfg["notice_accounts"] = config::default_accounts();
        }
        store_settings(&cfg)?;
    }
    Ok(cfg)
}
fn store_settings(cfg: &Value) -> R<()> {
    write(|c| {
        c.execute("UPDATE cut_settings SET payload=? WHERE id=1", [cfg.to_string()])?;
        Ok(())
    })
}
pub fn save_settings(body: &Value) -> R<Value> {
    let mut cfg = settings()?;
    if let Some(v) = body.get("auto_enabled") {
        let Some(on) = v.as_bool() else { return err("Valor no válido para el corte automático.") };
        if on && !is_true(&cfg, "auto_enabled") {
            // Solo cuentan los ciclos que venzan desde hoy: nadie se corta por meses anteriores sin registrar.
            cfg["start_date"] = json!(today().to_string());
        }
        cfg["auto_enabled"] = json!(on);
    }
    if let Some(v) = body.get("extension_days") {
        cfg["extension_days"] = json!(clean_days(v)?);
    }
    if let Some(v) = body.get("notice_accounts") {
        cfg["notice_accounts"] = clean_accounts(v)?;
    }
    for (key, limit) in [("notice_title", 80), ("notice_text", 600), ("notice_phone", 40), ("company_name", 60)] {
        if let Some(v) = body.get(key) {
            let Some(t) = v.as_str().filter(|t| t.trim().chars().count() <= limit && !has_ctrl(t, "\n")) else { return err("Revisa el texto de la página de aviso.") };
            cfg[key] = json!(t.trim());
        }
    }
    store_settings(&cfg)?;
    Ok(cfg)
}
fn clean_days(v: &Value) -> R<i64> {
    int(v).filter(|d| (1..=MAX_EXTENSION_DAYS).contains(d)).ok_or_else(|| Fail::new(format!("Los días de prórroga van de 1 a {MAX_EXTENSION_DAYS}.")))
}
/// Cuentas de la página de aviso: [{bank, number}], máximo 6.
fn clean_accounts(v: &Value) -> R<Value> {
    let Some(list) = v.as_array().filter(|a| a.len() <= 6) else { return err("Máximo 6 cuentas de banco.") };
    let mut out = vec![];
    for item in list {
        if !item.is_object() {
            return err("Revisa las cuentas de banco.");
        }
        let (bank, number) = (text(&item["bank"]).trim().to_string(), text(&item["number"]).trim().to_string());
        if bank.is_empty() && number.is_empty() {
            continue;
        }
        if [&bank, &number].iter().any(|t| t.is_empty() || t.chars().count() > 40 || has_ctrl(t, "")) {
            return err("Cada cuenta necesita el banco y el número.");
        }
        out.push(json!({"bank": bank, "number": number}));
    }
    Ok(json!(out))
}
fn log(con: &Connection, user: &str, action: &str, detail: &str) -> R<()> {
    con.execute("INSERT INTO cut_log(at, username, action, detail) VALUES(?,?,?,?)", params![now(), user, action, detail])?;
    Ok(())
}

// ---------------------------------------------------------------- ciclo de cada cliente
fn plus(d: NaiveDate, days: i64) -> NaiveDate {
    d + Days::new(days.max(0) as u64)
}
fn current_cycle(day: u32, at: NaiveDate) -> NaiveDate {
    let d = due_in(at.year(), at.month(), day);
    if d <= at {
        return d;
    }
    let (y, m) = shift_month(at.year(), at.month(), -1);
    due_in(y, m, day)
}
fn next_cycle(cycle: NaiveDate, day: u32) -> NaiveDate {
    let (y, m) = next_month(cycle);
    due_in(y, m, day)
}
fn cut_moment(day: NaiveDate, cfg: &Value) -> f64 {
    moment(day, num(cfg, "cut_hour").clamp(0, 23) as u32, 0)
}
#[derive(Default)]
struct Tables {
    paid: HashSet<(String, String)>,
    extensions: HashMap<(String, String), String>,
    suspended: HashMap<String, Value>,
}
fn tables() -> R<Tables> {
    let key = |r: &Value| (s(r, "username").to_string(), s(r, "cycle").to_string());
    read(|c| {
        Ok(Tables {
            paid: rows(c, "SELECT username, cycle FROM cut_payments", [])?.iter().map(key).collect(),
            extensions: rows(c, "SELECT username, cycle, until FROM cut_extensions", [])?.iter().map(|r| (key(r), s(r, "until").to_string())).collect(),
            suspended: rows(c, "SELECT * FROM cut_suspensions", [])?.into_iter().map(|r| (s(&r, "username").to_string(), r)).collect(),
        })
    })
}
/// `day` 0 = sin día de cobro (nunca se corta automáticamente). `at` = instante en que se evalúa.
fn status_for(user: &str, day: u32, cfg: &Value, t: &Tables, today: NaiveDate, at: f64) -> Value {
    let susp = t.suspended.get(user);
    let reason = susp.map(|x| s(x, "reason"));
    let mut out = json!({"due_day": day, "suspended": susp.is_some(), "reason": reason, "reason_label": reason.and_then(reason_label), "since": susp.map(|x| x["since"].clone())});
    if day == 0 {
        out["state"] = json!("sin_dia");
        return out;
    }
    let (cut_days, ext_days) = (num(cfg, "cut_days"), num(cfg, "extension_days"));
    let cycle = current_cycle(day, today);
    let next = next_cycle(cycle, day);
    let key = |c: NaiveDate| (user.to_string(), c.to_string());
    let counts = date(s(cfg, "start_date")).is_some_and(|d| cycle >= d);
    let paid = t.paid.contains(&key(cycle));
    let ext = t.extensions.get(&key(cycle));
    let suspend_on = ext.and_then(|e| date(e)).unwrap_or(plus(cycle, cut_days));
    // Una prórroga nueva se aplica al ciclo actual si está por cobrar; si ya está saldado, al siguiente.
    let target = if paid || !counts { next } else { cycle };
    let target_ext = t.extensions.get(&key(target));
    let state = if paid {
        "pagado"
    } else if !counts {
        "sin_registro" // ciclo anterior a la activación del corte automático
    } else if at >= cut_moment(suspend_on, cfg) {
        "vencido"
    } else {
        "pendiente"
    };
    let or_date = |e: Option<&String>, d: NaiveDate| e.cloned().unwrap_or(d.to_string());
    merge(&out, &json!({
        "cycle": cycle.to_string(), "next_cycle": next.to_string(), "suspend_on": suspend_on.to_string(), "extended": ext.is_some(), "paid": paid, "paid_next": t.paid.contains(&key(next)),
        "extension_until": plus(cycle, cut_days + ext_days).to_string(), "ext_cycle": target.to_string(), "ext_until": or_date(target_ext, plus(target, cut_days + ext_days)),
        "ext_set": target_ext.is_some(), "next_suspend_on": or_date(t.extensions.get(&key(next)), plus(next, cut_days)), "state": state,
    }))
}
/// (hoy, ahora). Con la fecha fijada para pruebas, `hour`:`min` de ese día.
fn clock(hour: u32, min: u32) -> (NaiveDate, f64) {
    let (day, at) = (today(), now());
    (day, if at_tz(at).date_naive() == day { at } else { moment(day, hour, min) })
}
fn local_clients(snapshot: &Value) -> impl Iterator<Item = &Value> {
    arr(&snapshot["clients"]).iter().filter(|c| s(c, "source") == "PPP Secrets")
}
fn statuses(snapshot: &Value, clock: (NaiveDate, f64)) -> R<Map<String, Value>> {
    let (cfg, t) = (settings()?, tables()?);
    let zones = read(|c| rows(c, "SELECT username, due_day, zone FROM billing_enrollments WHERE host=?", [s(snapshot, "host")]))?;
    let zones: HashMap<&str, &Value> = zones.iter().map(|r| (s(r, "username"), r)).collect();
    Ok(local_clients(snapshot)
        .map(|c| {
            let (user, zone) = (s(c, "username"), zones.get(s(c, "username")));
            let mut st = status_for(user, zone.map_or(0, |z| num(z, "due_day") as u32), &cfg, &t, clock.0, clock.1);
            st["zone"] = json!(zone.map_or("", |z| s(z, "zone")));
            (user.to_string(), st)
        })
        .collect())
}
fn status_now(snapshot: &Value, user: &str) -> R<Option<Value>> {
    Ok(statuses(snapshot, clock(23, 59))?.remove(user))
}
pub fn view(snapshot: Option<&Value>) -> R<Value> {
    let st = statuses(snapshot.unwrap_or(&Value::Null), clock(23, 59))?;
    let entries = read(|c| rows(c, "SELECT * FROM cut_log ORDER BY id DESC LIMIT 200", []))?;
    let count = |state: &str| st.values().filter(|v| s(v, "state") == state).count();
    let summary = json!({"suspended": st.values().filter(|v| is_true(v, "suspended")).count(), "overdue": count("vencido"), "pending": count("pendiente"), "paid": count("pagado"), "no_day": count("sin_dia")});
    Ok(json!({"settings": settings()?, "today": today().to_string(), "clients": st, "log": entries, "summary": summary}))
}

// ---------------------------------------------------------------- lista morosos de la RB
/// Operaciones para dejar al cliente suspendido (sus IP en la lista) o libre.
fn plan(user: &str, ips: &[String], suspended: bool, entries: &[Value]) -> Vec<Op> {
    let tag = format!("{COMMENT}{user}");
    let (mut ops, mut keep) = (vec![], HashSet::new());
    for e in entries.iter().filter(|e| s(e, "list") == LIST && !is_true(e, "dynamic")) {
        let addr = valid_ip(s(e, "address")).unwrap_or_default();
        let here = ips.contains(&addr);
        if !here && s(e, "comment") != tag {
            continue;
        }
        if suspended && here && !is_true(e, "disabled") {
            keep.insert(addr);
        } else {
            ops.push(Op::Delete(s(e, ".id").to_string()));
        }
    }
    if suspended {
        ops.extend(ips.iter().filter(|ip| !keep.contains(*ip)).map(|ip| Op::Add(json!({"list": LIST, "address": ip, "comment": tag}))));
    }
    ops
}
fn entries(rb: &dyn Rb) -> R<Vec<Value>> {
    rb.get("ip/firewall/address-list", &ENTRY)
}
pub fn set_suspended(rb: &dyn Rb, snapshot: &Value, usernames: &Value, suspended: bool, reason: &str) -> R<Value> {
    let users: Vec<&str> = arr(usernames).iter().filter_map(|u| u.as_str()).collect();
    if users.is_empty() || users.len() > MAX_CLIENTS || users.len() != arr(usernames).len() {
        return err(format!("Elige entre 1 y {MAX_CLIENTS} clientes."));
    }
    suspend(rb, snapshot, &users, suspended, reason, None)
}
fn suspend(rb: &dyn Rb, snapshot: &Value, users: &[&str], suspended: bool, reason: &str, cycle: Option<&str>) -> R<Value> {
    let clients: HashMap<&str, &Value> = local_clients(snapshot).map(|c| (s(c, "username"), c)).collect();
    let missing: Vec<&str> = users.iter().filter(|u| !clients.contains_key(*u)).copied().take(5).collect();
    if !missing.is_empty() {
        return err_st(404, format!("No encontré estos clientes: {}", missing.join(", ")));
    }
    let entries = entries(rb)?;
    let (mut seen, mut results) = (HashSet::new(), vec![]);
    for u in users.iter().filter(|u| seen.insert(**u)) {
        let ips = client_ips(clients[u]).0;
        let ops = plan(u, &ips, suspended, &entries);
        // Primero la RB: solo queda registrado lo que de verdad se aplicó.
        run(rb, &ops)?;
        write(|con| {
            if suspended {
                con.execute("INSERT INTO cut_suspensions(username, since, reason, cycle) VALUES(?,?,?,?) ON CONFLICT(username) DO UPDATE SET reason=excluded.reason, cycle=excluded.cycle", params![u, now(), reason, cycle])?;
                log(con, u, "suspender", reason_label(reason).unwrap_or(reason))
            } else {
                con.execute("DELETE FROM cut_suspensions WHERE username=?", [u])?;
                log(con, u, "reactivar", reason)
            }
        })?;
        results.push(json!({"username": u, "ips": ips, "changes": ops.len(), "pending": suspended && ips.is_empty()}));
    }
    Ok(json!(results))
}

// ---------------------------------------------------------------- pago y prórroga
fn payable(snapshot: &Value, user: &str, no_day: &str) -> R<Value> {
    let Some(st) = status_now(snapshot, user)? else { return err_st(404, "No encontré ese cliente.") };
    if s(&st, "state") == "sin_dia" {
        return err(no_day);
    }
    Ok(st)
}
fn cycle_date(st: &Value, k: &str) -> R<NaiveDate> {
    date(s(st, k)).ok_or_else(|| Fail::internal("ciclo"))
}
pub fn pay(rb: &dyn Rb, snapshot: &Value, user: &str, undo: bool) -> R<Value> {
    let st = payable(snapshot, user, "Este cliente no tiene día de pago. Asígnale una zona con día de pago primero.")?;
    let ahead = matches!(s(&st, "state"), "pagado" | "sin_registro");
    // Si el ciclo actual ya está pagado (o es anterior a la activación), el pago adelanta el siguiente.
    let mut cycle = cycle_date(&st, if ahead { "next_cycle" } else { "cycle" })?;
    let cycle = write(|con| {
        let paid = rows(con, "SELECT cycle FROM cut_payments WHERE username=? ORDER BY cycle", [user])?;
        if undo {
            let Some(last) = paid.last().map(|r| s(r, "cycle").to_string()) else { return err("Este cliente no tiene pagos registrados.") };
            con.execute("DELETE FROM cut_payments WHERE username=? AND cycle=?", [user, &last])?;
            log(con, user, "pago deshecho", &last)?;
            return Ok(last);
        }
        for _ in 0..24 {
            if !paid.iter().any(|r| s(r, "cycle") == cycle.to_string()) {
                break;
            }
            cycle = next_cycle(cycle, num(&st, "due_day") as u32);
        }
        let cycle = cycle.to_string();
        con.execute("INSERT OR IGNORE INTO cut_payments(username, cycle, paid_at) VALUES(?,?,?)", params![user, cycle, now()])?;
        log(con, user, "pago", &cycle)?;
        Ok(cycle)
    })?;
    let reactivated = !undo && is_true(&st, "suspended");
    if reactivated {
        suspend(rb, snapshot, &[user], false, "pago registrado", None)?;
    }
    Ok(json!({"cycle": cycle, "reactivated": reactivated, "status": status_now(snapshot, user)?}))
}
pub fn extend(rb: &dyn Rb, snapshot: &Value, user: &str, undo: bool, days: &Value) -> R<Value> {
    let st = payable(snapshot, user, "Este cliente no tiene día de pago.")?;
    let (cfg, cycle) = (settings()?, s(&st, "ext_cycle"));
    let mut reactivated = false;
    let mut until = s(&st, "ext_until").to_string();
    if undo {
        write(|con| {
            con.execute("DELETE FROM cut_extensions WHERE username=? AND cycle=?", [user, cycle])?;
            log(con, user, "prórroga quitada", cycle)
        })?;
    } else {
        let days = if days.is_null() { num(&cfg, "extension_days") } else { clean_days(days)? };
        let end = plus(cycle_date(&st, "ext_cycle")?, num(&cfg, "cut_days") + days);
        until = end.to_string();
        write(|con| {
            con.execute("INSERT INTO cut_extensions(username, cycle, until, created) VALUES(?,?,?,?) ON CONFLICT(username, cycle) DO UPDATE SET until=excluded.until", params![user, cycle, until, now()])?;
            log(con, user, "prórroga", &format!("{days} día{} · hasta {until}", if days == 1 { "" } else { "s" }))
        })?;
        reactivated = is_true(&st, "suspended") && s(&st, "reason") == "auto" && clock(12, 0).1 < cut_moment(end, &cfg);
        if reactivated {
            suspend(rb, snapshot, &[user], false, "prórroga", None)?;
        }
    }
    Ok(json!({"until": until, "reactivated": reactivated, "status": status_now(snapshot, user)?}))
}

// ---------------------------------------------------------------- sincronización
/// Una vez: los clientes cuya IP ya estaba en `morosos` quedan registrados como suspendidos.
fn import_existing(snapshot: &Value, entries: &[Value]) -> R<()> {
    let by_ip: HashMap<String, &str> = local_clients(snapshot).flat_map(|c| client_ips(c).0.into_iter().map(move |ip| (ip, s(c, "username")))).collect();
    let listed = entries.iter().filter(|e| s(e, "list") == LIST && !is_true(e, "disabled"));
    let found: HashSet<&str> = listed.filter_map(|e| by_ip.get(&valid_ip(s(e, "address"))?).copied()).collect();
    write(|con| {
        for u in found {
            if !has(con, "SELECT 1 FROM cut_suspensions WHERE username=?", [u])? {
                con.execute("INSERT INTO cut_suspensions(username, since, reason, cycle) VALUES(?,?,'importado',NULL)", params![u, now()])?;
                log(con, u, "suspender", "Ya estaba en morosos")?;
            }
        }
        Ok(())
    })
}
/// Corte automático (si está activo) y lista morosos al día con las IP actuales. Devuelve (cortados, restaurados, corregidos).
fn sync(rb: &dyn Rb, snapshot: &Value, clock: (NaiveDate, f64)) -> R<(Vec<String>, Vec<String>, usize)> {
    if arr(&snapshot["clients"]).is_empty() {
        return Ok(Default::default());
    }
    let mut cfg = settings()?;
    let mut list = entries(rb)?;
    if !is_true(&cfg, "imported") {
        import_existing(snapshot, &list)?;
        cfg["imported"] = json!(true);
        store_settings(&cfg)?;
    }
    let (mut cut, mut restored) = (vec![], vec![]);
    if is_true(&cfg, "auto_enabled") {
        let st = statuses(snapshot, clock)?;
        for (u, x) in &st {
            let (state, suspended) = (s(x, "state"), is_true(x, "suspended"));
            if state == "vencido" && !suspended {
                cut.push(u.clone());
            } else if suspended && s(x, "reason") == "auto" && matches!(state, "pagado" | "pendiente" | "sin_dia") {
                restored.push(u.clone());
            }
        }
        for u in &cut {
            suspend(rb, snapshot, &[u], true, "auto", Some(s(&st[u], "cycle")))?;
        }
        if !restored.is_empty() {
            suspend(rb, snapshot, &restored.iter().map(|u| u.as_str()).collect::<Vec<_>>(), false, "al día", None)?;
        }
        if !cut.is_empty() || !restored.is_empty() {
            list = entries(rb)?;
        }
    }
    let suspended = tables()?.suspended;
    let mut fixed = 0;
    for c in local_clients(snapshot).filter(|c| suspended.contains_key(s(c, "username"))) {
        let ips = client_ips(c).0;
        if !ips.is_empty() {
            let ops = plan(s(c, "username"), &ips, true, &list);
            run(rb, &ops)?;
            fixed += !ops.is_empty() as usize;
        }
    }
    Ok((cut, restored, fixed))
}
pub fn start() {
    every(120.0, |_| 60.0, || {
        if let (Some(rb), Some(snap)) = (server::rb(), server::snapshot()) {
            let _ = sync(&*rb, &snap, clock(23, 59));
        }
    });
}
pub fn client_by_ip<'a>(snapshot: &'a Value, ip: &str) -> Option<&'a Value> {
    arr(&snapshot["clients"]).iter().find(|c| line_assign::client_ips(c).0.iter().any(|i| i == ip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    use crate::store::test_db;
    fn at(d: &str, h: u32) -> (NaiveDate, f64) {
        let d = date(d).unwrap();
        (d, moment(d, h, 0))
    }
    fn snap() -> Value {
        json!({"host": "h", "clients": [
            {"id": "*1", "source": "PPP Secrets", "username": "ana", "account": {"remote-address": "192.168.50.10"}},
            {"id": "*2", "source": "PPP Secrets", "username": "bea", "address": "192.168.50.11"},
            {"id": "*3", "source": "PPP Secrets", "username": "sin", "address": ""}]})
    }
    fn enroll(user: &str, day: i64) {
        write(|c| Ok(c.execute("INSERT INTO billing_enrollments(host,client_id,username,due_day,enabled,zone) VALUES('h',?1,?1,?2,0,'Z')", params![user, day])?)).unwrap();
    }
    fn configure(start: &str) {
        store_settings(&merge(&defaults(), &json!({"auto_enabled": true, "start_date": start, "imported": true}))).unwrap();
    }
    fn state(user: &str, clock: (NaiveDate, f64)) -> Value {
        statuses(&snap(), clock).unwrap().remove(user).unwrap()
    }
    #[test]
    fn ciclos_y_estados() {
        let _db = test_db();
        enroll("ana", 15);
        enroll("bea", 30);
        configure("2026-12-01");
        assert_eq!(s(&state("ana", at("2026-12-14", 12)), "state"), "sin_registro");
        assert_eq!(s(&state("ana", at("2026-12-15", 12)), "state"), "pendiente");
        assert_eq!(s(&state("ana", at("2026-12-21", 5)), "state"), "pendiente");
        assert_eq!(s(&state("ana", at("2026-12-21", 6)), "state"), "vencido");
        let b = state("bea", at("2027-01-05", 12));
        assert_eq!((s(&b, "cycle"), s(&b, "suspend_on"), s(&b, "extension_until"), s(&b, "state")), ("2026-12-30", "2027-01-05", "2027-01-10", "vencido"));
        assert_eq!(s(&state("bea", at("2027-03-01", 12)), "cycle"), "2027-02-28");
        assert_eq!(s(&state("sin", at("2027-03-01", 12)), "state"), "sin_dia");
    }
    #[test]
    fn corta_restaura_y_sigue_la_ip() {
        let _db = test_db();
        enroll("ana", 15);
        enroll("bea", 15);
        configure("2026-12-01");
        let rb = FakeRb::default().with("ip/firewall/address-list", json!([{".id": "*9", "list": "morosos", "address": "192.168.50.99", "comment": "a mano"}]));
        write(|c| Ok(c.execute("INSERT INTO cut_payments VALUES('ana','2026-12-15',1)", [])?)).unwrap();
        let t = at("2026-12-22", 12);
        assert_eq!(sync(&rb, &snap(), t).unwrap(), (vec!["bea".into()], vec![], 0));
        assert_eq!(rb.log().len(), 1);
        assert_eq!(rb.log()[0].2, json!({"list": "morosos", "address": "192.168.50.11", "comment": "RecordNet corte: bea"}));
        let mut moved = snap();
        moved["clients"][1]["address"] = json!("192.168.50.50");
        assert_eq!(sync(&rb, &moved, t).unwrap().2, 1);
        assert_eq!(sync(&rb, &moved, t).unwrap(), (vec![], vec![], 0));
        write(|c| Ok(c.execute("INSERT INTO cut_payments VALUES('bea','2026-12-15',1)", [])?)).unwrap();
        assert_eq!(sync(&rb, &moved, t).unwrap().1, ["bea"]);
        let left = rb.tables.lock()["ip/firewall/address-list"].clone();
        assert_eq!(left.iter().map(|e| s(e, ".id")).collect::<Vec<_>>(), ["*9"]);
    }
    #[test]
    fn pago_prorroga_y_suspension_a_mano() {
        let _db = test_db();
        let day = today();
        enroll("ana", day.day() as i64);
        configure(&day.to_string());
        let (rb, snap) = (FakeRb::default(), snap());
        set_suspended(&rb, &snap, &json!(["ana", "ana"]), true, "manual").unwrap();
        assert_eq!(view(Some(&snap)).unwrap()["summary"]["suspended"], 1);
        let p = pay(&rb, &snap, "ana", false).unwrap();
        assert_eq!((s(&p, "cycle"), &p["reactivated"], s(&p["status"], "state")), (day.to_string().as_str(), &json!(true), "pagado"));
        let second = pay(&rb, &snap, "ana", false).unwrap();
        assert_eq!(second["cycle"], p["status"]["next_cycle"]);
        assert_eq!(pay(&rb, &snap, "ana", true).unwrap()["cycle"], second["cycle"]);
        let e = extend(&rb, &snap, "ana", false, &json!(3)).unwrap();
        assert_eq!((e["until"].as_str().unwrap(), &e["status"]["ext_set"]), (plus(date(s(&p["status"], "next_cycle")).unwrap(), 9).to_string().as_str(), &json!(true)));
        extend(&rb, &snap, "ana", true, &Value::Null).unwrap();
        assert!(extend(&rb, &snap, "ana", false, &json!(61)).is_err() && pay(&rb, &snap, "bea", false).is_err() && pay(&rb, &snap, "x", false).is_err());
        assert!(set_suspended(&rb, &snap, &json!([]), true, "manual").is_err());
        assert!(rb.tables.lock()["ip/firewall/address-list"].is_empty());
    }
    #[test]
    fn importa_los_que_ya_estaban() {
        let _db = test_db();
        let rb = FakeRb::default().with("ip/firewall/address-list", json!([{".id": "*1", "list": "morosos", "address": "192.168.50.10"}]));
        sync(&rb, &snap(), at("2026-12-22", 12)).unwrap();
        assert_eq!(tables().unwrap().suspended["ana"]["reason"], "importado");
        assert!(rb.log().is_empty());
    }
    #[test]
    fn valida_los_ajustes() {
        let _db = test_db();
        assert!(save_settings(&json!({"auto_enabled": 1})).is_err() && save_settings(&json!({"notice_title": "a\tb"})).is_err());
        assert!(save_settings(&json!({"notice_accounts": [{"bank": "BHD"}]})).is_err());
        let c = save_settings(&json!({"auto_enabled": true, "notice_accounts": [{"bank": " BHD ", "number": "12"}, {}], "notice_text": " a\nb "})).unwrap();
        assert_eq!((s(&c, "start_date"), &c["notice_accounts"], s(&c, "notice_text")), (today().to_string().as_str(), &json!([{"bank": "BHD", "number": "12"}]), "a\nb"));
    }
}
