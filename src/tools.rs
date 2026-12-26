//! Herramientas de mantenimiento (`recordnet <herramienta>`). Las que cambian algo solo lo muestran si no llevan --aplicar.
use crate::http::{self, Call};
use crate::router::{router_config, Rb, RouterConfig};
use crate::store::{has, payload, read, row, rows, write};
use crate::util::*;
use crate::{billing, connection_vault as vault, olt, queue_plans, store};
use chrono::Datelike;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

/// None si la herramienta no existe.
pub fn run(name: &str, args: &[String]) -> Option<R<()>> {
    let apply = args.iter().any(|a| a == "--aplicar");
    let rest: Vec<&str> = args.iter().map(|a| a.as_str()).filter(|a| *a != "--aplicar").collect();
    let out = match name {
        "diag-hosts" => diag_hosts(),
        "diag-zonas" => diag_zones(rest.first().copied()),
        "mover-plan" => move_plan(&rest, apply),
        "mover-vencimiento" => move_due(&rest, apply),
        "unificar-host" => unify_command(&rest, apply),
        "olt-explorar" => explore_olt(),
        _ => return None,
    };
    Some(out.map_err(|e| if e.internal { Fail::new(format!("No se pudo completar: {}", e.msg)) } else { e }))
}
fn open_file(path: &PathBuf, flags: OpenFlags) -> R<Connection> {
    Connection::open_with_flags(path, flags).map_err(|_| Fail::new(format!("No se pudo abrir la base de datos {}", path.display())))
}
fn read_only() -> R<Connection> {
    open_file(&store::path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
}
fn tables(con: &Connection) -> R<BTreeSet<String>> {
    Ok(rows(con, "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'", [])?.iter().map(|r| s(r, "name").to_string()).collect())
}
fn has_host(con: &Connection, table: &str) -> R<bool> {
    Ok(rows(con, &format!("PRAGMA table_info(\"{table}\")"), [])?.iter().any(|r| s(r, "name") == "host"))
}
fn preview(applied: bool) {
    println!("{}", if applied { "APLICADO." } else { "Vista previa: no se cambió nada. Para aplicar, añade --aplicar" });
}

// ---------------------------------------------------------------- diagnóstico
/// Una sección: un título y una línea por fila, con sus columnas en orden.
fn section(con: &Connection, have: &BTreeSet<String>, title: &str, needs: &[&str], sql: &str) -> R<()> {
    println!("\n== {title} ==");
    if needs.iter().all(|t| have.contains(*t)) {
        for r in rows(con, sql, [])? {
            let cells: Vec<String> = r.as_object().into_iter().flatten().map(|(k, v)| format!("{k}={}", text(v))).collect();
            println!("  {}", cells.join(" | "));
        }
    }
    Ok(())
}
/// Sin contraseñas, claves ni teléfonos: solo cuántos hay.
fn diag_hosts() -> R<()> {
    let con = read_only()?;
    let have = tables(&con)?;
    println!("== Filas por tabla y por host ==");
    for t in &have {
        let total = num(&rows(&con, &format!("SELECT COUNT(*) AS n FROM \"{t}\""), [])?[0], "n");
        let mut hosts = vec![];
        if has_host(&con, t)? {
            hosts = rows(&con, &format!("SELECT host, COUNT(*) AS n FROM \"{t}\" GROUP BY host ORDER BY 2 DESC"), [])?.iter().map(|r| format!("{}={}", s(r, "host"), r["n"])).collect();
        }
        println!("  {t}: {total}{}", if hosts.is_empty() { String::new() } else { format!("  [{}]", hosts.join(", ")) });
    }
    let show = |title, needs: &[&str], sql| section(&con, &have, title, needs, sql);
    show("Planes (perfil PPP)", &["plans", "subscriptions"], "SELECT p.host,p.name AS plan,p.profile AS perfil,p.price_cents AS centavos,p.currency AS moneda,p.active AS activo,(SELECT COUNT(*) FROM subscriptions s WHERE s.plan_id=p.id) AS clientes FROM plans p ORDER BY p.name,p.host")?;
    show("Planes por cola (Simple Queue)", &["queue_plans", "queue_bindings"], "SELECT q.host,q.name AS plan,q.rate_limit AS velocidad,q.price_cents AS centavos,q.currency AS moneda,q.active AS activo,(SELECT COUNT(*) FROM queue_bindings b WHERE b.plan_id=q.id) AS clientes FROM queue_plans q ORDER BY q.name,q.host")?;
    show("Contactos", &["client_contacts"], "SELECT host,COUNT(*) AS contactos,SUM(trim(phone)!='') AS con_telefono,SUM(trim(address)!='') AS con_direccion FROM client_contacts GROUP BY host")?;
    show("Inscripciones de cobro", &["billing_enrollments"], "SELECT host,source AS origen,enabled AS activo,due_day AS dia,COUNT(*) AS clientes FROM billing_enrollments GROUP BY host,source,enabled,due_day")?;
    show("Facturas", &["invoices"], "SELECT host,status AS estado,COUNT(*) AS facturas,MIN(period) AS desde,MAX(period) AS hasta FROM invoices GROUP BY host,status")?;
    show("Mensajes", &["billing_outbox"], "SELECT status AS estado,COUNT(*) AS mensajes FROM billing_outbox GROUP BY status")?;
    show("Cortes y reactivaciones por factura", &["billing_actions"], "SELECT status AS estado,COUNT(*) AS acciones FROM billing_actions GROUP BY status")?;
    println!("\n== Facturación ==");
    if have.contains("billing_settings") {
        let cfg = payload(&con, "billing_settings")?.unwrap_or_default();
        println!("  {}", pick(&cfg, &["automation_enabled", "whatsapp_enabled", "notice_days", "cut_days", "company_name", "daily_limit"]));
        println!("  número de WhatsApp configurado: {}", if empty(&cfg["phone_number_id"]) { "no" } else { "sí" });
    }
    print_zones(&zone_rules(&con, &have)?);
    Ok(())
}
fn zone_rules(con: &Connection, have: &BTreeSet<String>) -> R<Vec<Value>> {
    let rules = if have.contains("billing_zone_rules") { payload(con, "billing_zone_rules")? } else { None };
    Ok(arr(&rules.unwrap_or_default()).to_vec())
}
fn print_zones(rules: &[Value]) {
    println!("\n== Zonas de cobro guardadas ==");
    for z in rules {
        let ranges: Vec<String> = arr(&z["ranges"]).iter().map(text).collect();
        println!("  {} | {} | día {} | {}", s(z, "host"), s(z, "zone"), text(&z["due_day"]), ranges.join(", "));
    }
    if rules.is_empty() {
        println!("  (ninguna)");
    }
}
/// Consulta el panel en marcha y reparte sus clientes entre las zonas guardadas.
fn diag_zones(base: Option<&str>) -> R<()> {
    let con = read_only()?;
    let have = tables(&con)?;
    section(&con, &have, "Alias de host", &["host_aliases"], "SELECT alias, host FROM host_aliases")?;
    let rules = zone_rules(&con, &have)?;
    print_zones(&rules);
    section(&con, &have, "Inscripciones de cobro", &["billing_enrollments"], "SELECT host,zone AS zona,due_day AS dia,source AS origen,COUNT(*) AS clientes,SUM(enabled) AS con_cobro FROM billing_enrollments GROUP BY host,zone,due_day,source")?;

    let base = base.unwrap_or("http://10.8.0.3:5176").trim_end_matches('/');
    let at = base.strip_prefix("http://").unwrap_or("");
    let addr: SocketAddr = at.parse().or_else(|_| format!("{at}:80").parse()).map_err(|_| Fail::new("Escribe la dirección del panel como http://IP:PUERTO"))?;
    let headers = [("Content-Type", "application/json"), ("Origin", base), ("X-Nexo-Request", "1")];
    let call = Call { method: "POST", host: &addr.ip().to_string(), addr, path: "/api/router/refresh", headers: &headers, body: Some(b"{}"), timeout: Duration::from_secs(60), limit: 50_000_000 };
    let (_, raw) = http::call(&call, None).map_err(|_| Fail::new(format!("El panel no responde en {base}")))?;
    let answer: Value = serde_json::from_slice(&raw)?;
    let snap = &answer["snapshot"];
    if !snap.is_object() {
        return err(format!("El panel respondió: {}", s(&answer, "error")));
    }
    let host = s(snap, "host").to_lowercase();
    let mine: Vec<&Value> = rules.iter().filter(|r| s(r, "host") == host).collect();
    println!("\n== Clientes de la RB actual ({host}) ==\n  zonas de esta dirección: {} de {}", mine.len(), rules.len());
    let used: Vec<&Value> = if mine.is_empty() { rules.iter().collect() } else { mine };
    let zones: Vec<(&str, Vec<Net>)> = used.iter().map(|r| (s(r, "zone"), arr(&r["ranges"]).iter().filter_map(|n| Net::parse(&text(n))).collect())).collect();
    let (mut per_zone, mut outside) = (BTreeMap::<&str, usize>::new(), BTreeMap::<String, Vec<String>>::new());
    let (mut no_ip, mut multi) = (Vec::<String>::new(), Vec::<String>::new());
    for c in arr(&snap["clients"]).iter().filter(|c| s(c, "source") == "PPP Secrets") {
        let known = [s(c, "address"), s(&c["account"], "remote-address"), s(&c["queue_binding"], "target"), s(&c["last_connection"], "address")];
        let ips: Vec<_> = known.iter().flat_map(|t| t.split([',', ' '])).filter_map(|t| Net::interface(t).map(|n| n.0)).collect();
        let name = format!("{} ({})", s(c, "username"), s(c, "comment"));
        let Some(first) = ips.first() else {
            no_ip.push(name);
            continue;
        };
        let found: BTreeSet<&str> = zones.iter().filter(|z| z.1.iter().any(|n| ips.iter().any(|ip| n.has(*ip)))).map(|z| z.0).collect();
        match found.len() {
            0 => outside.entry(Net::parse(&format!("{first}/24")).map(|n| n.to_string()).unwrap_or_default()).or_default().push(format!("{name} {first}")),
            1 => *per_zone.entry(found.first().unwrap()).or_default() += 1,
            _ => multi.push(format!("{name} -> {}", found.into_iter().collect::<Vec<_>>().join(", "))),
        }
    }
    let some = |l: &[String]| l.iter().take(5).cloned().collect::<Vec<_>>().join("; ");
    for (z, n) in &per_zone {
        println!("  {z}: {n} clientes");
    }
    println!("  Sin zona (su IP está fuera de los rangos): {}", outside.values().map(|v| v.len()).sum::<usize>());
    for (net, l) in &outside {
        println!("    {net}: {}  ej.: {}", l.len(), some(l));
    }
    println!("  Sin ninguna IP conocida: {}  ej.: {}", no_ip.len(), some(&no_ip));
    if !multi.is_empty() {
        println!("  En dos zonas a la vez: {}  ej.: {}", multi.len(), some(&multi));
    }
    Ok(())
}

// ---------------------------------------------------------------- planes y vencimientos
fn saved_router() -> R<RouterConfig> {
    match vault::load()? {
        Some(saved) => router_config(&saved),
        None => err("RecordNet no tiene una conexión guardada con la RB."),
    }
}
fn move_plan(args: &[&str], apply: bool) -> R<()> {
    let mbps = |i: usize| args.get(i).and_then(|t| t.parse::<u32>().ok()).filter(|n| *n > 0);
    let (Some(from), Some(to)) = (mbps(0), mbps(1)) else { return err("Uso: recordnet mover-plan 30 38 [--aplicar]") };
    move_plan_with(&saved_router()?, from, to, apply)
}
/// Solo cambia la velocidad de las colas dedicadas ya vinculadas; no reinicia conexiones.
fn move_plan_with(rb: &dyn Rb, from: u32, to: u32, apply: bool) -> R<()> {
    let rate = |n: u32| format!("{0}/{0}", n as u64 * 1_000_000);
    let (src, dst) = (rate(from), rate(to));
    let (target, bound) = read(|c| {
        Ok((
            row(c, "SELECT * FROM queue_plans WHERE host=? AND rate_limit=? AND active=1", [rb.host(), &dst])?,
            rows(c, "SELECT b.* FROM queue_bindings b JOIN queue_plans p ON p.id=b.plan_id WHERE b.host=? AND p.rate_limit=?", [rb.host(), &src])?,
        ))
    })?;
    let Some(target) = target else { return err(format!("No hay un plan activo de {to} Mbps.")) };
    let queues = rb.get("queue/simple", &queue_plans::FIELDS)?;
    let check = |b: &Value| -> R<()> {
        let q = queue_plans::check_queue(queues.iter().find(|q| s(q, ".id") == s(b, "queue_id")), b)?;
        if queue_plans::rate_pair(s(q, "max-limit"))? != src {
            return err("su velocidad en la RB no es la del plan");
        }
        Ok(())
    };
    let mut ready = vec![];
    for b in &bound {
        match check(b) {
            Ok(()) => ready.push(b),
            Err(e) => println!("  PROBLEMA {}: {}", s(b, "username"), e.msg),
        }
    }
    println!("Plan {from} Mbps -> {}: {} clientes listos, {} con problemas", s(&target, "name"), ready.len(), bound.len() - ready.len());
    if apply {
        for b in ready {
            rb.mutate("PATCH", &format!("queue/simple/{}", s(b, "queue_id")), Some(&json!({"max-limit": dst})))?;
            write(|c| Ok(c.execute("UPDATE queue_bindings SET plan_id=? WHERE host=? AND client_id=?", [s(&target, "id"), rb.host(), s(b, "client_id")])?))?;
        }
    }
    preview(apply);
    Ok(())
}
/// Pasa facturas pendientes a otro vencimiento. El período pasa a ese mes, para que no se genere otra factura.
fn move_due(args: &[&str], apply: bool) -> R<()> {
    let day = |i: usize| args.get(i).and_then(|t| date(t));
    let (Some(old), Some(new), Some(users)) = (day(0), day(1), args.get(2..).filter(|u| !u.is_empty())) else {
        return err("Uso: recordnet mover-vencimiento 2026-11-30 2026-12-15 usuario1 usuario2 ... [--aplicar]");
    };
    let cfg = billing::settings()?;
    let plus = |n: i64| (new + chrono::Duration::days(n)).to_string();
    let (notice, cut, period) = (plus(-num(&cfg, "notice_days")), plus(num(&cfg, "cut_days")), format!("{:04}-{:02}", new.year(), new.month()));
    write(|c| {
        for user in users {
            let pending = rows(c, "SELECT * FROM invoices WHERE username=? AND status='pending' AND due_date=?", [user, old.to_string().as_str()])?;
            if pending.is_empty() {
                println!("  omitido -> {user}: sin factura pendiente que venza el {old}");
            }
            for inv in pending {
                let id = num(&inv, "id");
                if has(c, "SELECT 1 FROM invoices WHERE host=? AND client_id=? AND period=? AND id<>?", params![s(&inv, "host"), s(&inv, "client_id"), period, id])? {
                    println!("  omitido -> {user}: ya tiene factura del período {period}");
                    continue;
                }
                println!("  {user}: factura {} vence {old} -> {new}, corte {cut}", billing::number_of(id, s(&inv, "period")));
                if apply {
                    c.execute("UPDATE invoices SET period=?,due_date=?,notice_date=?,cut_date=? WHERE id=?", params![period, new.to_string(), notice, cut, id])?;
                    // Los avisos y cortes en cola del vencimiento viejo dejan de valer.
                    c.execute("UPDATE billing_outbox SET status='cancelled' WHERE invoice_id=? AND kind IN ('upcoming','reminder') AND status IN ('queued','failed')", [id])?;
                    c.execute("UPDATE billing_actions SET status='cancelled' WHERE invoice_id=? AND kind='cut' AND status='queued'", [id])?;
                }
            }
        }
        Ok(())
    })?;
    preview(apply);
    Ok(())
}

// ---------------------------------------------------------------- unificar direcciones
fn unify_command(args: &[&str], apply: bool) -> R<()> {
    let value = |flag: &str| args.iter().position(|a| *a == flag).and_then(|i| args.get(i + 1)).copied();
    let (Some(old), Some(new)) = (value("--viejo"), value("--nuevo")) else { return err("Uso (con RecordNet detenido): recordnet unificar-host --viejo mi-rb.sn.mynetname.net --nuevo 10.8.0.1 [--aplicar]") };
    if old.eq_ignore_ascii_case(new) {
        return err("Las direcciones son iguales.");
    }
    unify_file(&value("--db").map_or_else(store::path, PathBuf::from), old, new, apply)
}
fn unify_file(db: &PathBuf, old: &str, new: &str, apply: bool) -> R<()> {
    let mut con = open_file(db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    if apply {
        let copy = db.with_file_name(format!("respaldo-antes-unificar-{}.sqlite3", local_time(now(), "%Y%m%d-%H%M%S")));
        con.backup(rusqlite::MAIN_DB, &copy, None)?;
        println!("Copia de seguridad: {}", copy.display());
    }
    con.execute_batch("PRAGMA foreign_keys=OFF")?;
    let tx = con.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    unify(&tx, old, new)?;
    if apply { tx.commit() } else { tx.rollback() }?;
    preview(apply);
    Ok(())
}
/// Tablas con clave (host, client_id): si la fila ya existe en la dirección nueva, la vieja sobra.
fn move_rows(con: &Connection, table: &str, old: &str, new: &str) -> R<()> {
    let dropped = con.execute(&format!("DELETE FROM \"{table}\" WHERE host=?1 AND client_id IN (SELECT client_id FROM \"{table}\" WHERE host=?2)"), [old, new])?;
    let moved = con.execute(&format!("UPDATE \"{table}\" SET host=? WHERE host=?"), [new, old])?;
    if dropped + moved > 0 {
        println!("  {table}: {dropped} duplicadas eliminadas, {moved} movidas");
    }
    Ok(())
}
/// Une los planes que sean el mismo (`same`: mismo valor en esa columna) y pasa el resto a la dirección nueva.
fn move_plans(con: &Connection, (plans, uses, same): (&str, &str, &str), old: &str, new: &str) -> R<HashMap<String, String>> {
    let mut twins = HashMap::new();
    for p in rows(con, &format!("SELECT * FROM {plans} WHERE host=?"), [old])? {
        let id = s(&p, "id");
        let Some(twin) = row(con, &format!("SELECT * FROM {plans} WHERE host=? AND lower({same})=lower(?) ORDER BY active DESC LIMIT 1"), [new, s(&p, same)])? else {
            con.execute(&format!("UPDATE {plans} SET host=? WHERE id=?"), [new, id])?;
            println!("  el plan «{}» pasa a {new}", s(&p, "name"));
            continue;
        };
        if twin["price_cents"].is_null() && !p["price_cents"].is_null() {
            con.execute(&format!("UPDATE {plans} SET price_cents=?, currency=? WHERE id=?"), params![num(&p, "price_cents"), s(&p, "currency"), s(&twin, "id")])?;
            println!("  precio copiado al plan «{}»", s(&twin, "name"));
        }
        twins.insert(id.to_string(), s(&twin, "id").to_string());
    }
    for (from, to) in &twins {
        con.execute(&format!("UPDATE {uses} SET plan_id=? WHERE plan_id=?"), [to, from])?;
    }
    move_rows(con, uses, old, new)?;
    for id in twins.keys() {
        con.execute(&format!("DELETE FROM {plans} WHERE id=?"), [id])?;
    }
    println!("  {plans}: {} planes duplicados eliminados", twins.len());
    Ok(twins)
}
fn unify(con: &Connection, old: &str, new: &str) -> R<()> {
    const BY_CLIENT: [&str; 4] = ["client_contacts", "billing_enrollments", "client_session_history", "suspended_clients"];
    const APART: [&str; 6] = ["queue_plans", "queue_bindings", "plans", "subscriptions", "suspension_hosts", "host_aliases"];
    con.execute_batch("CREATE TABLE IF NOT EXISTS host_aliases(alias TEXT PRIMARY KEY, host TEXT NOT NULL, created REAL NOT NULL)")?;
    let have = tables(con)?;
    if have.contains("queue_plans") && have.contains("queue_bindings") {
        let twins = move_plans(con, ("queue_plans", "queue_bindings", "rate_limit"), old, new)?;
        if have.contains("queue_plan_events") {
            for (from, to) in &twins {
                con.execute("UPDATE queue_plan_events SET plan_id=? WHERE plan_id=?", [to, from])?;
            }
        }
    }
    if have.contains("plans") && have.contains("subscriptions") {
        move_plans(con, ("plans", "subscriptions", "name"), old, new)?;
    }
    for t in have.iter().filter(|t| !APART.contains(&t.as_str())) {
        if BY_CLIENT.contains(&t.as_str()) {
            move_rows(con, t, old, new)?;
        } else if has_host(con, t)? {
            let n = con.execute(&format!("UPDATE \"{t}\" SET host=? WHERE host=?"), [new, old])?;
            if n > 0 {
                println!("  {t}: {n} movidas");
            }
        }
    }
    if have.contains("suspension_hosts") {
        con.execute("UPDATE OR IGNORE suspension_hosts SET host=? WHERE host=?", [new, old])?;
        con.execute("DELETE FROM suspension_hosts WHERE host=?", [old])?;
    }
    if have.contains("billing_zone_rules") {
        if let Some(mut rules) = payload(con, "billing_zone_rules")? {
            let mut n = 0;
            for r in rules.as_array_mut().into_iter().flatten().filter(|r| s(r, "host").eq_ignore_ascii_case(old)) {
                r["host"] = json!(new);
                n += 1;
            }
            con.execute("UPDATE billing_zone_rules SET payload=? WHERE id=1", [rules.to_string()])?;
            println!("  zonas de cobro: {n} pasan a {new}");
        }
    }
    con.execute("INSERT INTO host_aliases(alias, host, created) VALUES(?,?,?) ON CONFLICT(alias) DO UPDATE SET host=excluded.host", params![old.to_lowercase(), new, now()])?;
    println!("  alias guardado: {old} -> {new}");
    Ok(())
}

// ---------------------------------------------------------------- páginas de la OLT
/// Solo páginas .asp/.htm/.html/.js sin parámetros: nunca /goform/, que es donde la OLT ejecuta acciones.
fn safe_page(path: &str) -> bool {
    let p = path.to_lowercase();
    p.starts_with('/') && !["?", "/goform", "logout", "cgi"].iter().any(|x| p.contains(x)) && [".asp", ".htm", ".html", ".js"].iter().any(|x| p.ends_with(x))
}
/// Busca en la web de la OLT dónde se reinician equipos, sin ejecutar nada.
fn explore_olt() -> R<()> {
    let Some(cfg) = vault::load_olt()? else { return err("La OLT no está configurada en RecordNet.") };
    let link = re!(r#"["']([\w/.-]+\.(?:asp|htm|html|js))["']"#);
    let word = re!(r"(?i)reboot|restart|reset|reinic|rboot");
    let mut queue: VecDeque<String> = ["/", "/index.asp", "/menu.asp", "/left.asp", "/main.asp"].map(String::from).into();
    let (mut seen, mut pages, mut hits) = (HashSet::new(), String::new(), String::new());
    while let Some(path) = queue.pop_front().filter(|_| seen.len() < 200) {
        if !seen.insert(path.clone()) {
            continue;
        }
        let (status, body) = match olt::visit(&cfg, &path) {
            Ok(x) => x,
            Err(e) => {
                pages += &format!("{path}: {}\n", e.msg);
                continue;
            }
        };
        pages += &format!("{path}: HTTP {status} {} bytes\n", body.len());
        if status != 200 {
            continue;
        }
        queue.extend(link.captures_iter(&body).map(|m| format!("/{}", m[1].trim_start_matches(['.', '/']))).filter(|p| safe_page(p) && !seen.contains(p)));
        let found: Vec<&str> = body.lines().filter(|l| word.is_match(l)).map(|l| l.trim()).take(30).collect();
        if !found.is_empty() {
            hits += &format!("===== {path}\n{}\n\n", found.iter().map(|l| cut(l, 600)).collect::<Vec<_>>().join("\n"));
        }
    }
    let out = crate::config::data_dir().join("olt_explorar.txt");
    std::fs::write(&out, format!("PÁGINAS VISITADAS\n{pages}\nCOINCIDENCIAS (reboot/restart/reset)\n{hits}"))?;
    println!("{} páginas vistas. Informe: {}", seen.len(), out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    use crate::store::test_db;
    fn queue_plan(id: &str, host: &str, rate: &str, price: Option<i64>) {
        write(|c| Ok(c.execute("INSERT INTO queue_plans(id,name,host,rate_limit,price_cents,updated) VALUES(?1,?1,?2,?3,?4,1)", params![id, host, rate, price])?)).unwrap();
    }
    fn bind(host: &str, client: &str, queue: &str, plan: &str) {
        write(|c| Ok(c.execute("INSERT INTO queue_bindings VALUES(?1,?2,?2,?3,?2,'t',?4)", [host, client, queue, plan])?)).unwrap();
    }
    fn bindings() -> Vec<Value> {
        read(|c| rows(c, "SELECT host,client_id,plan_id FROM queue_bindings ORDER BY client_id", [])).unwrap()
    }
    #[test]
    fn unifica_dos_direcciones() {
        let _db = test_db();
        queue_plan("v30", "viejo", "30/30", Some(80000));
        queue_plan("n30", "nuevo", "30/30", None);
        queue_plan("v50", "viejo", "50/50", None);
        bind("viejo", "a", "1", "v30");
        bind("viejo", "b", "2", "v50");
        bind("nuevo", "a", "1", "n30");
        write(|c| {
            c.execute("INSERT INTO client_contacts(host,client_id,phone,address,revision,updated) VALUES('viejo','a','1','',1,1),('viejo','b','2','',1,1),('nuevo','a','3','',1,1)", [])?;
            c.execute("INSERT INTO billing_zone_rules VALUES(1,'[{\"host\":\"VIEJO\"},{\"host\":\"otro\"}]')", [])?;
            c.execute("INSERT INTO suspension_hosts VALUES('viejo'),('nuevo')", [])?;
            Ok(())
        })
        .unwrap();
        unify_file(&store::path(), "viejo", "nuevo", false).unwrap();
        assert_eq!(bindings().len(), 3);
        write(|c| unify(c, "viejo", "nuevo")).unwrap();
        assert_eq!(bindings(), [json!({"host": "nuevo", "client_id": "a", "plan_id": "n30"}), json!({"host": "nuevo", "client_id": "b", "plan_id": "v50"})]);
        read(|c| {
            assert_eq!(rows(c, "SELECT id,host,price_cents FROM queue_plans ORDER BY id", [])?, [json!({"id": "n30", "host": "nuevo", "price_cents": 80000}), json!({"id": "v50", "host": "nuevo", "price_cents": null})]);
            assert_eq!(rows(c, "SELECT phone FROM client_contacts WHERE host='nuevo' ORDER BY client_id", [])?, [json!({"phone": "3"}), json!({"phone": "2"})]);
            assert_eq!(payload(c, "billing_zone_rules")?, Some(json!([{"host": "nuevo"}, {"host": "otro"}])));
            assert_eq!(rows(c, "SELECT * FROM suspension_hosts", [])?.len(), 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(crate::plan_catalog::canonical_host("viejo").unwrap(), "nuevo");
    }
    #[test]
    fn mueve_un_plan() {
        let _db = test_db();
        queue_plan("p30", "router.example", "30000000/30000000", None);
        queue_plan("p38", "router.example", "38000000/38000000", None);
        bind("router.example", "a", "*1", "p30");
        bind("router.example", "b", "*2", "p30");
        let rb = FakeRb::default().with("queue/simple", json!([{".id": "*1", "name": "a", "target": "t", "max-limit": "30M/30M"}, {".id": "*2", "name": "b", "target": "t", "max-limit": "9M/9M"}]));
        move_plan_with(&rb, 30, 38, false).unwrap();
        assert!(rb.log().is_empty());
        move_plan_with(&rb, 30, 38, true).unwrap();
        assert_eq!((rb.log().len(), s(&bindings()[0], "plan_id"), s(&bindings()[1], "plan_id")), (1, "p38", "p30"));
        assert!(move_plan_with(&rb, 30, 99, true).is_err());
    }
    #[test]
    fn mueve_un_vencimiento() {
        let _db = test_db();
        billing::settings().unwrap();
        let add = |user: &str, period: &str, due: &str| write(|c| Ok(c.execute("INSERT INTO invoices(host,client_id,username,customer_name,phone,period,due_date,cut_date,notice_date,amount_cents,currency,plan_id,plan_name,created) VALUES('h',?1,?1,'','',?2,?3,'','',1,'DOP','p','P',1)", [user, period, due])?)).unwrap();
        add("ana", "2026-11", "2026-11-30");
        add("bea", "2026-11", "2026-11-30");
        add("bea", "2026-12", "2026-12-30");
        let args = ["2026-11-30", "2026-12-15", "ana", "bea", "nadie"];
        let due = || read(|c| rows(c, "SELECT username,period,due_date FROM invoices WHERE due_date='2026-12-15'", [])).unwrap();
        move_due(&args, false).unwrap();
        assert!(due().is_empty());
        move_due(&args, true).unwrap();
        assert_eq!(due(), [json!({"username": "ana", "period": "2026-12", "due_date": "2026-12-15"})]);
        assert!(move_due(&args[..2], true).is_err());
    }
    #[test]
    fn paginas_seguras_de_la_olt() {
        assert!(safe_page("/onu.asp") && !safe_page("/goform/setOnu.asp") && !safe_page("/x.asp?a=1") && !safe_page("/logout.asp") && !safe_page("/x.png"));
    }
}
