//! Facturas mensuales, pagos manuales y la cola persistente de mensajes de WhatsApp y cortes.
use crate::message_templates as mt;
use crate::plan_catalog::{self, canonical_host};
use crate::router::Rb;
use crate::store::{has, payload, read, row, rows, write};
use crate::util::*;
use crate::{client_management, queue_plans, suspension_plan, whatsapp_sender as wa};
use chrono::{Datelike, Days, NaiveDate};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use unicode_normalization::UnicodeNormalization;

pub fn defaults() -> Value {
    json!({"automation_enabled": false, "invoicing_enabled": false, "whatsapp_enabled": false, "notice_days": 2, "cut_days": 6, "phone_number_id": "", "api_version": "v27.0",
        "language": "es", "company_name": "RecordNet", "daily_limit": 200, "templates": mt::defaults(), "schema": 2})
}
fn store_settings(con: &Connection, cfg: &Value) -> R<()> {
    con.execute("UPDATE billing_settings SET payload=? WHERE id=1", [cfg.to_string()])?;
    Ok(())
}
pub fn settings() -> R<Value> {
    let stored = read(|c| payload(c, "billing_settings"))?.unwrap_or(json!({}));
    let mut cfg = merge(&defaults(), &stored);
    cfg["templates"] = mt::migrate(&stored["templates"]);
    if stored.get("schema").map_or(1, |v| v.as_i64().unwrap_or(1)) < 2 {
        cfg = merge(&cfg, &json!({"notice_days": 2, "cut_days": 5, "schema": 2}));
    }
    if num(&cfg, "schema") < 3 {
        // Desde diciembre de 2026 el corte es 6 días después del pago (15 -> 21, 30 -> 6).
        cfg = merge(&cfg, &json!({"cut_days": 6, "schema": 3}));
        write(|con| {
            store_settings(con, &cfg)?;
            con.execute("UPDATE invoices SET cut_date=date(due_date,'+6 day') WHERE status='pending'", [])?;
            Ok(())
        })?;
    }
    Ok(cfg)
}
pub fn save_settings(body: &Value) -> R<Value> {
    let mut new = settings()?;
    for (k, _) in defaults().as_object().into_iter().flatten().filter(|(k, _)| *k != "schema") {
        if let Some(v) = body.get(k) {
            new[k] = v.clone();
        }
    }
    if ["automation_enabled", "whatsapp_enabled", "invoicing_enabled"].iter().any(|k| !new[*k].is_boolean()) {
        return err("Estado de automatización no válido.");
    }
    if ["notice_days", "cut_days"].iter().any(|k| !int(&new[*k]).is_some_and(|n| (1..=15).contains(&n))) {
        return err("Los plazos deben estar entre 1 y 15 días.");
    }
    if !int(&new["daily_limit"]).is_some_and(|n| (1..=100_000).contains(&n)) {
        return err("El límite diario debe ser un número de clientes mayor que cero.");
    }
    new["templates"] = mt::validate(&new["templates"])?;
    let company = s(&new, "company_name").trim().to_string();
    if company.is_empty() || company.chars().count() > 60 || has_ctrl(s(&new, "company_name"), "") {
        return err("El nombre de la empresa admite de 1 a 60 caracteres.");
    }
    new["company_name"] = json!(company);
    if !full(re!(r"[a-z]{2}(?:_[A-Z]{2})?"), s(&new, "language")) {
        return err("Idioma de plantilla no válido.");
    }
    if !full(re!(r"v[0-9]{1,3}\.0"), s(&new, "api_version")) {
        return err("Versión de API no válida.");
    }
    let Some(number) = new["phone_number_id"].as_str().filter(|n| n.is_empty() || full(re!(r"[0-9]{5,30}"), n)) else { return err("ID de número de Meta no válido.") };
    let whatsapp = new["whatsapp_enabled"] == json!(true);
    if whatsapp && (!wa::ready() || number.is_empty()) {
        return err("Configura el token y el ID del número antes de habilitar WhatsApp.");
    }
    if new["automation_enabled"] == json!(true) && !whatsapp {
        return err("Configura y habilita WhatsApp antes de activar el flujo automático.");
    }
    write(|con| store_settings(con, &new))?;
    Ok(new)
}

// ---------------------------------------------------------------- inscripciones y zonas
pub fn enroll(body: &Value, client: &Value, host: &str) -> R<()> {
    let zone = body.get("zone").map_or(Some(""), |z| z.as_str()).filter(|z| z.chars().count() <= 80);
    let (Some(day), Some(enabled), Some(zone)) = (int(&body["due_day"]).filter(|d| (1..=31).contains(d)), body["enabled"].as_bool(), zone) else { return err("Revisa el día de pago y la zona.") };
    if enabled {
        let plan = &client["commercial_plan"];
        if empty(plan) || s(plan, "binding_kind") == "suspension" || !empty(&plan["price_pending"]) || plan["price_cents"].is_null() {
            return err("Asigna un plan con precio confirmado antes de activar el cobro.");
        }
        if num(plan, "price_cents") == 0 {
            return err("Un plan gratuito no necesita cobro automático.");
        }
        if s(client, "source") != "PPP Secrets" {
            return err("La automatización de cortes requiere una cuenta PPPoE local.");
        }
        let phone = s(&client["contact"], "phone");
        if !phone.is_empty() {
            wa::phone(phone)?;
        }
    }
    let id = s(client, "id");
    write(|con| {
        con.execute("INSERT INTO billing_enrollments(host,client_id,username,due_day,enabled,zone,source) VALUES(?,?,?,?,?,?,'manual') ON CONFLICT(host,client_id) DO UPDATE SET username=excluded.username,due_day=excluded.due_day,enabled=excluded.enabled,zone=excluded.zone,source='manual'",
            params![host, id, s(client, "username"), day, enabled, zone])?;
        if !enabled {
            con.execute("UPDATE billing_outbox SET status='cancelled' WHERE status IN ('queued','failed') AND kind IN ('upcoming','reminder') AND invoice_id IN (SELECT id FROM invoices WHERE host=? AND client_id=?)", [host, id])?;
            con.execute("UPDATE billing_actions SET status='cancelled' WHERE status='queued' AND kind='cut' AND invoice_id IN (SELECT id FROM invoices WHERE host=? AND client_id=?)", [host, id])?;
        }
        Ok(())
    })
}
fn valid_endpoint(host: &str) -> bool {
    full(re!(r"[a-z0-9][a-z0-9.-]{0,252}"), host)
}
/// Reglas de cobro según el nombre de la zona («PAGO DIA 15», «PAGO DÍA 30»).
pub fn save_zone_rules(records: &Value) -> R<()> {
    let Some(records) = records.as_array().filter(|r| r.len() <= 100) else { return err("Zonas no válidas.") };
    let mut rules = vec![];
    for r in records {
        if !r.is_object() {
            return err("Zona no válida.");
        }
        let label = if s(r, "zone").is_empty() { s(r, "name") } else { s(r, "zone") };
        let plain: String = label.nfkd().filter(|c| c.is_ascii()).collect::<String>().to_uppercase();
        let Some(m) = re!(r"\APAGO\s+DIA\s+(15|30)\z").captures(plain.trim()) else { continue };
        let host = s(r, "endpoint").to_lowercase();
        if !valid_endpoint(&host) {
            return err("Endpoint de zona no válido.");
        }
        let mut nets = vec![];
        for part in s(r, "ranges").split(['\n', ',']).map(|p| p.trim()).filter(|p| !p.is_empty()) {
            let Some(net) = Net::parse(part) else { return err("Rango de zona no válido.") };
            nets.push(net.to_string());
        }
        rules.push(json!({"host": canonical_host(&host)?, "zone": cut(label, 80), "due_day": m[1].parse::<i64>().unwrap_or(0), "ranges": nets}));
    }
    write(|con| {
        con.execute("INSERT INTO billing_zone_rules VALUES(1,?) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload", [Value::Array(rules).to_string()])?;
        Ok(())
    })
}
const ROUTER_TEXT: [(&str, usize); 8] = [("id", 64), ("name", 80), ("address", 45), ("endpoint", 253), ("lan", 40), ("ranges", 2000), ("zone", 80), ("notes", 500)];

/// Fichas de router (zonas), compartidas por todos los navegadores. `host` es la dirección actual de la RB.
pub fn router_records() -> R<Value> {
    let stored = read(|c| payload(c, "router_records"))?;
    let mut records = vec![];
    for r in arr(stored.as_ref().unwrap_or(&Value::Null)) {
        records.push(merge(r, &json!({"host": canonical_host(s(r, "endpoint"))?})));
    }
    Ok(json!({"stored": stored.is_some(), "records": records}))
}
pub fn save_router_records(records: &Value) -> R<Value> {
    let Some(list) = records.as_array().filter(|r| r.len() <= 100) else { return err("Fichas de router no válidas.") };
    let (mut clean, mut ids) = (vec![], HashSet::new());
    for r in list {
        if !r.is_object() {
            return err("Ficha de router no válida.");
        }
        let mut item = json!({});
        for (k, n) in ROUTER_TEXT {
            item[k] = json!(if empty(&r[k]) { String::new() } else { cut(text(&r[k]).trim(), n) });
        }
        item["endpoint"] = json!(s(&item, "endpoint").to_lowercase());
        if s(&item, "id").is_empty() || s(&item, "name").is_empty() || !ids.insert(s(&item, "id").to_string()) {
            return err("Cada ficha necesita un identificador y un nombre.");
        }
        if !valid_endpoint(s(&item, "endpoint")) {
            return err("Endpoint de ficha no válido.");
        }
        for k in ["apiPort", "wwwPort"] {
            let Some(p) = (if empty(&r[k]) { Some(0) } else { to_int(&r[k]) }) else { return err("Puerto no válido.") };
            item[k] = json!(p);
        }
        item["paymentDay"] = match &r["paymentDay"] {
            Value::Null => Value::Null,
            Value::String(t) if t.is_empty() => Value::Null,
            v => match to_int(v) {
                Some(d) => json!(d),
                None => return err("Día de pago no válido."),
            },
        };
        clean.push(item);
    }
    let clean = Value::Array(clean);
    save_zone_rules(&clean)?;
    write(|con| {
        con.execute("INSERT INTO router_records VALUES(1,?) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload", [clean.to_string()])?;
        Ok(())
    })?;
    router_records()
}
/// Qué hacer con la zona de unos clientes elegidos a mano.
pub enum Zone<'a> {
    /// Volver a la zona automática por IP.
    Automatic,
    /// Sin zona: no hereda la de su IP, no tiene día de cobro y nunca se corta automáticamente.
    Removed,
    /// Zona con su día de cobro (nulo = sin día).
    Set(&'a Value, &'a Value),
}
pub fn assign_zone(usernames: &Value, zone: Zone, snapshot: Option<&Value>) -> R<usize> {
    let Some(snapshot) = snapshot else { return err_st(409, "Conecta la RB primero.") };
    let users: Vec<&str> = arr(usernames).iter().filter_map(|u| u.as_str()).collect();
    if users.is_empty() || users.len() > 500 || users.len() != arr(usernames).len() {
        return err("Elige al menos un cliente.");
    }
    let clients: HashMap<&str, &Value> = arr(&snapshot["clients"]).iter().filter(|c| s(c, "source") == "PPP Secrets").map(|c| (s(c, "username"), c)).collect();
    let missing: Vec<&str> = users.iter().filter(|u| !clients.contains_key(*u)).copied().take(5).collect();
    if !missing.is_empty() {
        return err_st(404, format!("No encontré estos clientes: {}", missing.join(", ")));
    }
    let host = s(snapshot, "host");
    let target = match zone {
        Zone::Automatic => None,
        Zone::Removed => Some((0, "")),
        Zone::Set(name, day) => {
            let Some(name) = name.as_str().filter(|n| !has_ctrl(n, "")).map(|n| n.trim()).filter(|n| (1..=80).contains(&n.chars().count())) else { return err("Escribe un nombre de zona (hasta 80 caracteres).") };
            let day = if day.is_null() { Some(0) } else { int(day).filter(|d| (1..=31).contains(d)) };
            let Some(day) = day else { return err("El día de pago debe estar entre 1 y 31.") };
            Some((day, name))
        }
    };
    write(|con| {
        for u in &users {
            let id = s(clients[u], "id");
            match target {
                None => con.execute("DELETE FROM billing_enrollments WHERE host=? AND client_id=? AND source='manual'", [host, id])?,
                Some((day, name)) => con.execute("INSERT INTO billing_enrollments(host,client_id,username,due_day,enabled,zone,source) VALUES(?,?,?,?,0,?,'manual') ON CONFLICT(host,client_id) DO UPDATE SET username=excluded.username,due_day=excluded.due_day,zone=excluded.zone,source='manual',enabled=CASE WHEN excluded.due_day=0 THEN 0 ELSE billing_enrollments.enabled END",
                    params![host, id, u, day, name])?,
            };
        }
        Ok(())
    })?;
    sync_zones(Some(snapshot))?;
    Ok(users.len())
}
/// Deduce el día de cobro de cada cliente por su IP, sin tocar lo elegido a mano.
pub fn sync_zones(snapshot: Option<&Value>) -> R<()> {
    let Some(snapshot) = snapshot else { return Ok(()) };
    let host = s(snapshot, "host");
    write(|con| {
        let rules: Vec<(i64, String, Vec<Net>)> = arr(&payload(con, "billing_zone_rules")?.unwrap_or_default())
            .iter()
            .filter(|r| s(r, "host") == host.to_lowercase())
            .map(|r| (num(r, "due_day"), s(r, "zone").to_string(), arr(&r["ranges"]).iter().filter_map(|n| Net::parse(n.as_str()?)).collect()))
            .collect();
        let have = rows(con, "SELECT * FROM billing_enrollments WHERE host=?", [host])?;
        let have: HashMap<&str, &Value> = have.iter().map(|r| (s(r, "client_id"), r)).collect();
        for c in arr(&snapshot["clients"]).iter().filter(|c| s(c, "source") == "PPP Secrets") {
            let old = have.get(s(c, "id"));
            if old.is_some_and(|o| s(o, "source") == "manual") {
                continue;
            }
            // La IP fija, la de su cola y la última vista mantienen en su zona a quien está desconectado.
            let known = [s(c, "address"), s(&c["account"], "remote-address"), s(&c["queue_binding"], "target"), s(&c["last_connection"], "address")];
            let ips: Vec<_> = known.iter().flat_map(|t| t.split(|ch: char| ch == ',' || ch.is_whitespace())).filter_map(|t| Net::interface(t).map(|x| x.0)).collect();
            let found: HashSet<(i64, &str)> = rules.iter().filter(|(_, _, nets)| nets.iter().any(|n| ips.iter().any(|ip| n.has(*ip)))).map(|(d, z, _)| (*d, z.as_str())).collect();
            let Some((day, zone)) = found.iter().next().filter(|_| found.len() == 1) else {
                if old.is_some_and(|o| num(o, "enabled") != 0) {
                    con.execute("UPDATE billing_enrollments SET enabled=0 WHERE host=? AND client_id=?", [host, s(c, "id")])?;
                }
                continue;
            };
            let plan = &c["commercial_plan"];
            let enabled = match old {
                // Un cliente suspendido sigue inscrito para poder cobrarle y restaurarlo.
                Some(o) if !empty(&c["suspended"]) => num(o, "enabled") != 0,
                // Sin teléfono también se factura; solo que no recibe avisos.
                _ => billable(plan),
            };
            con.execute("INSERT INTO billing_enrollments(host,client_id,username,due_day,enabled,zone,source) VALUES(?,?,?,?,?,?,'auto') ON CONFLICT(host,client_id) DO UPDATE SET username=excluded.username,due_day=excluded.due_day,enabled=excluded.enabled,zone=excluded.zone",
                params![host, s(c, "id"), s(c, "username"), day, enabled, zone])?;
        }
        const OFF: &str = "invoice_id IN (SELECT i.id FROM invoices i JOIN billing_enrollments e ON e.host=i.host AND e.client_id=i.client_id WHERE e.enabled=0)";
        con.execute(&format!("UPDATE billing_outbox SET status='cancelled' WHERE kind IN ('upcoming','reminder') AND status IN ('queued','failed') AND {OFF}"), [])?;
        con.execute(&format!("UPDATE billing_actions SET status='cancelled' WHERE kind='cut' AND status='queued' AND {OFF}"), [])?;
        Ok(())
    })
}
fn billable(plan: &Value) -> bool {
    num(plan, "price_cents") > 0 && empty(&plan["price_pending"]) && empty(&plan["non_billable"])
}

// ---------------------------------------------------------------- facturas y pagos
pub fn number_of(id: i64, period: &str) -> String {
    format!("RN-{}-{id:05}", period.replace('-', ""))
}
fn days(d: NaiveDate, n: i64) -> NaiveDate {
    if n < 0 { d.checked_sub_days(Days::new(-n as u64)) } else { d.checked_add_days(Days::new(n as u64)) }.unwrap_or(d)
}
/// Crea las facturas que toquen este mes y el siguiente. `manual` = también las que aún no llegan a su aviso.
pub fn generate(snapshot: &Value, at: NaiveDate, manual: bool) -> R<usize> {
    sync_zones(Some(snapshot))?;
    let cfg = settings()?;
    let host = s(snapshot, "host");
    let clients: HashMap<&str, &Value> = arr(&snapshot["clients"]).iter().map(|c| (s(c, "id"), c)).collect();
    let this = (at.year(), at.month());
    let mut count = 0;
    write(|con| {
        for e in rows(con, "SELECT * FROM billing_enrollments WHERE host=? AND enabled=1", [host])? {
            let Some(c) = clients.get(s(&e, "client_id")).filter(|c| billable(&c["commercial_plan"])) else { continue };
            let p = &c["commercial_plan"];
            let phone = wa::phone(s(&c["contact"], "phone")).unwrap_or_default();
            for (y, m) in [this, next_month(at)] {
                let due = due_in(y, m, num(&e, "due_day") as u32);
                let (notice, cut) = (days(due, -num(&cfg, "notice_days")), days(due, num(&cfg, "cut_days")));
                if at < notice && ((y, m) != this || !manual) {
                    continue;
                }
                let name = Some(s(c, "comment")).filter(|t| !t.is_empty()).unwrap_or(s(c, "username"));
                count += con.execute("INSERT OR IGNORE INTO invoices(host,client_id,username,customer_name,phone,period,due_date,cut_date,notice_date,amount_cents,currency,plan_id,plan_name,created) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                    params![host, s(c, "id"), s(c, "username"), name, phone, format!("{y:04}-{m:02}"), due.to_string(), cut.to_string(), notice.to_string(), num(p, "price_cents"), s(p, "currency"), s(p, "plan_id"), s(p, "name"), now()])?;
            }
        }
        Ok(())
    })?;
    Ok(count)
}
fn enabled(templates: &Value, kind: &str) -> bool {
    !empty(&templates[kind]["enabled"])
}
fn current_phone(con: &Connection, host: &str, id: &str) -> R<Option<String>> {
    Ok(row(con, "SELECT phone FROM client_contacts WHERE host=? AND client_id=?", [host, id])?.map(|r| s(&r, "phone").to_string()))
}
/// Pone en cola el aviso previo o el recordatorio de cada factura pendiente.
pub fn plan_notifications(at: NaiveDate) -> R<()> {
    let at = at.to_string();
    let tpl = settings()?["templates"].clone();
    write(|con| {
        for inv in rows(con, "SELECT i.* FROM invoices i JOIN billing_enrollments e ON e.host=i.host AND e.client_id=i.client_id AND e.enabled=1 WHERE i.status='pending'", [])? {
            let kind = if at.as_str() >= s(&inv, "due_date") { "reminder" } else if at.as_str() >= s(&inv, "notice_date") { "upcoming" } else { continue };
            let id = num(&inv, "id");
            let phone = current_phone(con, s(&inv, "host"), s(&inv, "client_id"))?.unwrap_or(s(&inv, "phone").to_string());
            if wa::phone(&phone).is_err() {
                continue;
            }
            if enabled(&tpl, kind) {
                con.execute("INSERT INTO billing_outbox(invoice_id,kind,updated) VALUES(?,?,?) ON CONFLICT(invoice_id,kind) DO UPDATE SET status='queued',updated=excluded.updated WHERE billing_outbox.status='cancelled'", params![id, kind, now()])?;
            }
            if kind == "reminder" {
                con.execute("UPDATE billing_outbox SET status='cancelled' WHERE invoice_id=? AND kind='upcoming' AND status IN ('queued','failed')", [id])?;
            }
        }
        Ok(())
    })
}
/// Registra el pago de una factura. Devuelve false si ya estaba pagada.
pub fn record_payment(body: &Value) -> R<bool> {
    let (method, reference) = (s(body, "method"), body.get("reference").map_or(Some(""), |r| r.as_str()));
    let (Some(id), "cash" | "transfer" | "card" | "other", Some(reference)) = (int(&body["invoice_id"]), method, reference.filter(|r| r.chars().count() <= 150)) else {
        return err("Revisa la forma de pago y la referencia.");
    };
    let paid = match body.get("paid_date") {
        None => Some(today()),
        Some(v) => date(v.as_str().unwrap_or("")),
    };
    let Some(paid) = paid else { return err("Fecha de pago no válida.") };
    if paid > today() {
        return err("El pago no puede tener fecha futura.");
    }
    let tpl = settings()?["templates"].clone();
    write(|con| {
        let Some(inv) = row(con, "SELECT * FROM invoices WHERE id=?", [id])? else { return err_st(404, "Factura no encontrada.") };
        if s(&inv, "status") == "paid" {
            return Ok(false);
        }
        con.execute("INSERT INTO payments(invoice_id,amount_cents,currency,method,reference,paid_date,created) VALUES(?,?,?,?,?,?,?)",
            params![id, num(&inv, "amount_cents"), s(&inv, "currency"), method, reference.trim(), paid.to_string(), now()])?;
        con.execute("UPDATE invoices SET status='paid' WHERE id=?", [id])?;
        con.execute("UPDATE billing_outbox SET status='cancelled' WHERE invoice_id=? AND kind IN ('upcoming','reminder','cut_notice') AND status IN ('queued','failed')", [id])?;
        for kind in ["receipt", "payment_receipt"].iter().filter(|k| enabled(&tpl, k)) {
            con.execute("INSERT OR IGNORE INTO billing_outbox(invoice_id,kind,updated) VALUES(?,?,?)", params![id, kind, now()])?;
        }
        if let Some(cut) = row(con, "SELECT * FROM billing_actions WHERE invoice_id=? AND kind='cut' AND status IN ('done','unknown','failed')", [id])? {
            con.execute("INSERT OR IGNORE INTO billing_actions(invoice_id,kind,original_plan_id,updated) VALUES(?,'restore',?,?)", params![id, cut["original_plan_id"].as_str(), now()])?;
        }
        con.execute("UPDATE billing_actions SET status='queued' WHERE kind='restore' AND status='waiting_payment' AND invoice_id IN (SELECT id FROM invoices WHERE host=? AND client_id=?)", [s(&inv, "host"), s(&inv, "client_id")])?;
        Ok(true)
    })
}

// ---------------------------------------------------------------- mensajes
const WINDOW: f64 = 24.0 * 3600.0;
const CONTACTED: &str = "FROM billing_outbox WHERE recipient IS NOT NULL AND status IN ('sending','sent','unknown') AND updated>?";

/// Clientes distintos contactados en las últimas 24 horas (así cuenta Meta su límite).
fn usage(con: &Connection, limit: i64, at: f64) -> R<Value> {
    let used = rows(con, &format!("SELECT recipient,MIN(updated) AS first {CONTACTED} GROUP BY recipient ORDER BY first"), [at - WINDOW])?;
    let queued: i64 = con.query_row("SELECT COUNT(*) FROM billing_outbox WHERE status='queued'", [], |r| r.get(0))?;
    let blocked = used.len() as i64 >= limit;
    let next = used.first().filter(|_| blocked).and_then(|r| r["first"].as_f64()).map(|t| t + WINDOW);
    Ok(json!({"used": used.len(), "limit": limit, "queued": queued, "blocked": blocked, "next_slot": next}))
}
/// Toma el siguiente mensaje de la cola y lo marca como «enviando».
pub fn next_message(at: f64) -> R<Option<Value>> {
    let limit = num(&settings()?, "daily_limit") as usize;
    let day = today().to_string();
    write(|con| {
        let recent: HashSet<String> = rows(con, &format!("SELECT DISTINCT recipient {CONTACTED}"), [at - WINDOW])?.iter().map(|r| s(r, "recipient").to_string()).collect();
        let queue = rows(con, "SELECT o.*,i.host,i.client_id,i.status AS invoice_status,i.username,i.customer_name,i.phone,i.amount_cents,i.currency,i.due_date,i.cut_date,i.period,i.plan_name,p.paid_date,p.method,p.reference FROM billing_outbox o JOIN invoices i ON i.id=o.invoice_id LEFT JOIN payments p ON p.invoice_id=i.id WHERE o.status='queued' ORDER BY CASE o.kind WHEN 'receipt' THEN 0 WHEN 'payment_receipt' THEN 1 WHEN 'cut_notice' THEN 2 WHEN 'reminder' THEN 3 ELSE 4 END,o.id", [])?;
        for mut job in queue {
            let (id, kind) = (num(&job, "id"), s(&job, "kind").to_string());
            let paid = mt::paid_kind(&kind);
            if paid != (s(&job, "invoice_status") == "paid") || kind == "upcoming" && day.as_str() >= s(&job, "due_date") {
                // Ya no corresponde: se pagó, o el aviso previo llegó tarde.
                con.execute("UPDATE billing_outbox SET status='cancelled' WHERE id=?", [id])?;
                continue;
            }
            if let Some(phone) = current_phone(con, s(&job, "host"), s(&job, "client_id"))? {
                job["phone"] = json!(phone);
            }
            let to = wa::phone(s(&job, "phone")).ok();
            // Quien ya fue contactado no gasta cupo; los demás esperan si el cupo está lleno.
            if to.as_ref().is_some_and(|t| !recent.contains(t)) && recent.len() >= limit {
                continue;
            }
            con.execute("UPDATE billing_outbox SET status='sending',recipient=?,updated=? WHERE id=? AND status='queued'", params![to, now(), id])?;
            job["recipient"] = json!(to);
            job["invoice_number"] = json!(number_of(num(&job, "invoice_id"), s(&job, "period")));
            if kind == "cut_notice" {
                if let Some(c) = row(con, "SELECT updated FROM billing_actions WHERE invoice_id=? AND kind='cut' AND status='done'", [num(&job, "invoice_id")])? {
                    job["cut_date"] = json!(at_tz(c["updated"].as_f64().unwrap_or(0.0)).date_naive().to_string());
                }
            }
            job["display_date"] = job[if paid { "paid_date" } else { "due_date" }].clone();
            return Ok(Some(job));
        }
        Ok(None)
    })
}
pub fn finish_message(job: &Value, status: &str, message_id: Option<&str>, error: Option<&str>) -> R<()> {
    write(|con| {
        con.execute("UPDATE billing_outbox SET status=?,message_id=?,error=?,updated=? WHERE id=?", params![status, message_id, error, now(), num(job, "id")])?;
        Ok(())
    })
}

// ---------------------------------------------------------------- cortes y restauraciones
/// Pone en cola los cortes que tocan: hace falta el recordatorio enviado y el plazo completo después de él.
pub fn plan_cuts(at: f64) -> R<()> {
    let cfg = settings()?;
    let on = "JOIN billing_enrollments e ON e.host=i.host AND e.client_id=i.client_id AND e.enabled=1 WHERE i.status='pending'";
    let sql = if enabled(&cfg["templates"], "reminder") {
        format!("SELECT i.*,o.updated AS reminder_time FROM invoices i JOIN billing_outbox o ON o.invoice_id=i.id AND o.kind='reminder' AND o.status='sent' {on}")
    } else {
        // Con el recordatorio apagado manda solo la fecha de corte.
        format!("SELECT i.*,NULL AS reminder_time FROM invoices i {on}")
    };
    write(|con| {
        for inv in rows(con, &sql, [])? {
            let Some(day) = date(s(&inv, "cut_date")) else { return Err(Fail::internal("fecha de corte no válida")) };
            let grace = inv["reminder_time"].as_f64().map_or(0.0, |t| t + 86400.0 * num(&cfg, "cut_days") as f64);
            if at >= moment(day, 0, 0).max(grace) {
                con.execute("INSERT OR IGNORE INTO billing_actions(invoice_id,kind,original_plan_id,updated) VALUES(?,'cut',?,?)", params![num(&inv, "id"), s(&inv, "plan_id"), now()])?;
            }
        }
        Ok(())
    })
}
/// Toma la siguiente acción sobre la RB y la marca «en curso».
pub fn next_action(host: &str, allow_cuts: bool) -> R<Option<Value>> {
    write(|con| {
        con.execute("UPDATE billing_actions SET status='cancelled' WHERE kind='cut' AND status='queued' AND invoice_id IN (SELECT id FROM invoices WHERE status='paid')", [])?;
        let job = row(con, "SELECT a.*,i.host,i.client_id,i.username,i.status AS invoice_status FROM billing_actions a JOIN invoices i ON i.id=a.invoice_id WHERE a.status='queued' AND i.host=? AND (a.kind='restore' OR ?=1 OR a.manual=1) ORDER BY CASE WHEN a.kind='restore' THEN 0 ELSE 1 END,a.id LIMIT 1", params![host, allow_cuts])?;
        if let Some(j) = &job {
            con.execute("UPDATE billing_actions SET status='running',updated=? WHERE id=?", params![now(), num(j, "id")])?;
        }
        Ok(job)
    })
}
/// Corte decidido por el operador: solo facturas pendientes ya vencidas.
pub fn request_cut(body: &Value) -> R<()> {
    let Some(id) = int(&body["invoice_id"]) else { return err("Factura no válida.") };
    write(|con| {
        let Some(inv) = row(con, "SELECT * FROM invoices WHERE id=?", [id])? else { return err_st(404, "Factura no encontrada.") };
        if s(&inv, "status") != "pending" {
            return err_st(409, "La factura ya está pagada.");
        }
        if s(&inv, "due_date") > today().to_string().as_str() {
            return err_st(409, "La factura todavía no ha vencido.");
        }
        if has(con, "SELECT 1 FROM billing_actions WHERE invoice_id=? AND kind='cut' AND status IN ('queued','running','done')", [id])? {
            return err_st(409, "El corte de esta factura ya está en curso o aplicado.");
        }
        con.execute("INSERT INTO billing_actions(invoice_id,kind,original_plan_id,updated,manual) VALUES(?,'cut',?,?,1) ON CONFLICT(invoice_id,kind) DO UPDATE SET status='queued',error=NULL,manual=1,updated=excluded.updated", params![id, s(&inv, "plan_id"), now()])?;
        Ok(())
    })
}
pub fn queue_cut_notice(invoice_id: i64) -> R<()> {
    if !enabled(&settings()?["templates"], "cut_notice") {
        return Ok(());
    }
    write(|con| {
        con.execute("INSERT OR IGNORE INTO billing_outbox(invoice_id,kind,updated) SELECT id,'cut_notice',? FROM invoices WHERE id=? AND status='pending'", params![now(), invoice_id])?;
        Ok(())
    })
}
pub fn finish_action(job: &Value, status: &str, error: Option<&str>, original_plan_id: Option<&str>) -> R<()> {
    write(|con| {
        con.execute("UPDATE billing_actions SET status=?,error=?,original_plan_id=COALESCE(?,original_plan_id),updated=? WHERE id=?", params![status, error, original_plan_id, now(), num(job, "id")])?;
        Ok(())
    })
}
/// Al arrancar: lo que quedó a medias pasa a «sin confirmar».
pub fn recover_interrupted() -> R<()> {
    write(|con| {
        con.execute("UPDATE billing_outbox SET status='unknown',error='Envío interrumpido. Verifica antes de reintentar.' WHERE status='sending'", [])?;
        con.execute("UPDATE billing_actions SET status='unknown',error='Operación interrumpida. Verifica el estado de la RB.' WHERE status='running'", [])?;
        Ok(())
    })
}
pub fn other_overdue(job: &Value) -> R<bool> {
    let day = today().to_string();
    read(|c| has(c, "SELECT 1 FROM invoices WHERE host=? AND client_id=? AND status='pending' AND due_date<=?", [s(job, "host"), s(job, "client_id"), &day]))
}
pub fn retry(body: &Value) -> R<()> {
    let table = match s(body, "type") {
        "message" => "billing_outbox",
        "action" => "billing_actions",
        _ => return err("Registro no válido."),
    };
    let Some(id) = int(&body["id"]) else { return err("Registro no válido.") };
    write(|con| {
        if con.execute(&format!("UPDATE {table} SET status='queued',error=NULL,updated=? WHERE id=? AND status IN ('failed','unknown')"), params![now(), id])? == 0 {
            return err_st(409, "Este registro no admite reintento.");
        }
        Ok(())
    })
}
pub fn view() -> R<Value> {
    let cfg = settings()?;
    read(|con| {
        let mut invoices = rows(con, "SELECT i.*,p.paid_date,p.method,p.reference FROM invoices i LEFT JOIN payments p ON p.invoice_id=i.id ORDER BY i.id DESC LIMIT 500", [])?;
        for i in &mut invoices {
            i["number"] = json!(number_of(num(i, "id"), s(i, "period")));
        }
        Ok(json!({
            "usage": usage(con, num(&cfg, "daily_limit"), now())?,
            "template_catalog": mt::catalog(&cfg["templates"], s(&cfg, "company_name")),
            "settings": cfg,
            "whatsapp_token_ready": wa::ready(),
            "enrollments": rows(con, "SELECT * FROM billing_enrollments", [])?,
            "invoices": invoices,
            "messages": rows(con, "SELECT * FROM billing_outbox ORDER BY id DESC LIMIT 500", [])?,
            "actions": rows(con, "SELECT * FROM billing_actions ORDER BY id DESC LIMIT 500", [])?,
            "today": today().to_string(),
        }))
    })
}

/// Cambia el plan de un cliente. No deshabilita la cuenta: suspender es pasarla al perfil «No Internet».
pub fn change_plan(rb: &dyn Rb, client: &Value, plan: &Value) -> R<()> {
    let (host, id, user) = (rb.host(), s(client, "id"), s(client, "username"));
    let set_profile = |profile: &str| client_management::perform(rb, "update", &json!({"id": id, "version": client["edit_version"], "fields": {"profile": profile}}));
    if s(plan, "binding_kind") == "suspension" {
        let (base, target) = suspension_plan::prepare(rb, client)?;
        set_profile(&target)?;
        suspension_plan::mark(host, client, &base, &target)?;
        return suspension_plan::reconnect(rb, user, true, s(&client["account"], "remote-address"));
    }
    if s(plan, "binding_kind") == "queue" {
        set_profile(&suspension_plan::original(host, client)?)?;
        queue_plans::apply_to_client(rb, client, plan)?;
    } else {
        set_profile(s(plan, "profile"))?;
        plan_catalog::assign(host, id, user, plan)?;
    }
    if !empty(&client["suspended"]) {
        suspension_plan::clear(host, id)?;
        suspension_plan::reconnect(rb, user, false, "")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_db;
    fn day(t: &str) -> NaiveDate {
        date(t).unwrap()
    }
    fn snap() -> Value {
        json!({"host": "router.example", "clients": [{"id": "*1", "username": "ana", "comment": "Ana Díaz", "source": "PPP Secrets", "address": "192.168.50.10",
            "contact": {"phone": "8095550123"}, "commercial_plan": {"plan_id": "p1", "name": "Hogar", "price_cents": 150000, "currency": "DOP"}}]})
    }
    fn rules() {
        save_zone_rules(&json!([{"zone": "Pago día 15", "endpoint": "Router.example", "ranges": "192.168.50.0/24\n192.168.4.0/24"}, {"zone": "Otra", "endpoint": "x"}])).unwrap();
    }
    fn all(sql: &str) -> Vec<Value> {
        read(|c| rows(c, sql, [])).unwrap()
    }
    #[test]
    fn factura_avisa_y_corta() {
        let _db = test_db();
        rules();
        assert_eq!(generate(&snap(), day("2026-11-12"), false).unwrap(), 0);
        assert_eq!(generate(&snap(), day("2026-11-13"), false).unwrap(), 1);
        assert_eq!(generate(&snap(), day("2026-11-13"), false).unwrap(), 0);
        let inv = &all("SELECT * FROM invoices")[0];
        assert_eq!((s(inv, "due_date"), s(inv, "cut_date"), s(inv, "notice_date"), s(inv, "customer_name"), s(inv, "phone")), ("2026-11-15", "2026-11-21", "2026-11-13", "Ana Díaz", "18095550123"));
        plan_notifications(day("2026-11-13")).unwrap();
        plan_notifications(day("2026-11-15")).unwrap();
        let out = all("SELECT kind,status FROM billing_outbox ORDER BY id");
        assert_eq!(out, [json!({"kind": "upcoming", "status": "cancelled"}), json!({"kind": "reminder", "status": "queued"})]);
        let job = next_message(now()).unwrap().unwrap();
        assert_eq!((s(&job, "kind"), s(&job, "invoice_number")), ("reminder", "RN-202611-00001"));
        assert!(next_message(now()).unwrap().is_none());
        plan_cuts(now() + 1e9).unwrap();
        assert!(all("SELECT * FROM billing_actions").is_empty());
        finish_message(&job, "sent", Some("m"), None).unwrap();
        plan_cuts(now() + 5.0 * 86400.0).unwrap();
        assert!(all("SELECT * FROM billing_actions").is_empty());
        plan_cuts(now() + 7.0 * 86400.0).unwrap();
        assert!(next_action("otra", true).unwrap().is_none() && next_action("router.example", false).unwrap().is_none());
        let cut = next_action("router.example", true).unwrap().unwrap();
        finish_action(&cut, "done", None, Some("p1")).unwrap();
        queue_cut_notice(1).unwrap();
        assert!(record_payment(&json!({"invoice_id": 1, "method": "cash"})).unwrap());
        assert!(!record_payment(&json!({"invoice_id": 1, "method": "cash"})).unwrap());
        let restore = next_action("router.example", false).unwrap().unwrap();
        assert_eq!((s(&restore, "kind"), s(&restore, "original_plan_id")), ("restore", "p1"));
        assert_eq!(s(&next_message(now()).unwrap().unwrap(), "kind"), "receipt");
        assert_eq!(view().unwrap()["invoices"][0]["number"], "RN-202611-00001");
    }
    #[test]
    fn cupo_diario() {
        let _db = test_db();
        rules();
        generate(&snap(), day("2026-11-15"), false).unwrap();
        plan_notifications(day("2026-11-15")).unwrap();
        save_settings(&json!({"daily_limit": 1})).unwrap();
        write(|c| Ok(c.execute("INSERT INTO billing_outbox(invoice_id,kind,status,recipient,updated) VALUES(1,'x','sent','18090000000',?)", [now()])?)).unwrap();
        assert!(next_message(now()).unwrap().is_none());
        assert_eq!(view().unwrap()["usage"]["blocked"], true);
        assert!(next_message(now() + WINDOW + 1.0).unwrap().is_some());
    }
    #[test]
    fn zonas_a_mano_y_automaticas() {
        let _db = test_db();
        rules();
        let sn = snap();
        let one = || all("SELECT due_day,enabled,zone,source FROM billing_enrollments")[0].clone();
        sync_zones(Some(&sn)).unwrap();
        assert_eq!(one(), json!({"due_day": 15, "enabled": 1, "zone": "Pago día 15", "source": "auto"}));
        let who = json!(["ana"]);
        assign_zone(&who, Zone::Set(&json!("Oficina"), &json!(30)), Some(&sn)).unwrap();
        assert_eq!(one(), json!({"due_day": 30, "enabled": 1, "zone": "Oficina", "source": "manual"}));
        assign_zone(&who, Zone::Removed, Some(&sn)).unwrap();
        assert_eq!(one(), json!({"due_day": 0, "enabled": 0, "zone": "", "source": "manual"}));
        assign_zone(&who, Zone::Automatic, Some(&sn)).unwrap();
        assert_eq!(one()["source"], "auto");
        assert_eq!(assign_zone(&json!(["nadie"]), Zone::Removed, Some(&sn)).unwrap_err().status, 404);
        enroll(&json!({"due_day": 5, "enabled": false, "zone": "Z"}), &sn["clients"][0], "router.example").unwrap();
        assert_eq!(one()["due_day"], 5);
    }
    #[test]
    fn ajustes_y_fichas() {
        let _db = test_db();
        assert_eq!((num(&settings().unwrap(), "schema"), num(&settings().unwrap(), "cut_days")), (3, 6));
        for bad in [json!({"notice_days": 0}), json!({"notice_days": true}), json!({"company_name": ""}), json!({"api_version": "27"}), json!({"automation_enabled": true}), json!({"language": "español"})] {
            assert!(save_settings(&bad).is_err(), "{bad}");
        }
        let saved = save_router_records(&json!([{"id": "a", "name": "Centro", "endpoint": "RB.example", "zone": "PAGO DIA 30", "ranges": "192.168.9.1/24", "apiPort": "8729", "paymentDay": ""}])).unwrap();
        assert_eq!(saved["records"][0]["apiPort"], 8729);
        assert_eq!(saved["records"][0]["host"], "rb.example");
        assert!(saved["records"][0]["paymentDay"].is_null());
        assert!(save_router_records(&json!([{"id": "a", "name": "", "endpoint": "x"}])).is_err());
        assert_eq!(all("SELECT payload FROM billing_zone_rules")[0]["payload"], r#"[{"host":"rb.example","zone":"PAGO DIA 30","due_day":30,"ranges":["192.168.9.0/24"]}]"#);
    }
}
