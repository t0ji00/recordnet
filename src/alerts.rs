//! Alertas de la red. Cada problema tiene una clave única (p. ej. «line_down:192.0.2.11»):
//! - Las de estado se abren tras varias lecturas seguidas con el problema y se resuelven solas al volver la normalidad.
//! - Los eventos (reinicio de la RB, cambio de línea, caída masiva…) se registran una vez; si se repiten en poco
//!   tiempo se suman al mismo aviso.
//! - «Limpiar» pasa la alerta al historial; nunca se borra al momento.
use crate::devices::Device;
use crate::olt::duration_seconds;
use crate::store::{read, row, rows, write};
use crate::util::*;
use crate::{billing_worker, config, devices, server};
use parking_lot::Mutex;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Un evento repetido dentro de este plazo suma al anterior.
const EVENT_MERGE: f64 = 600.0;
const KEEP_CLEARED: f64 = 90.0 * 86400.0;
/// Datos de un equipo más viejos que esto cuentan como «no responde».
const STALE: f64 = 300.0;

fn categories() -> Value {
    json!({"lines": "Líneas de internet", "rb": "RB principal", "olt": "OLT y PON", "signal": "Señal de ONUs", "clients": "Clientes PPPoE", "system": "Tareas, facturación y servidor"})
}
fn settings() -> R<Value> {
    let r = read(|c| row(c, "SELECT disabled FROM alert_settings WHERE id=1", []))?;
    let disabled = r.map_or(Ok(json!([])), |r| serde_json::from_str(s(&r, "disabled")))?;
    Ok(json!({"disabled": disabled}))
}
pub fn save_settings(body: &Value) -> R<()> {
    let known = categories();
    let mut list: Vec<&str> = arr(&body["disabled"]).iter().filter_map(|x| x.as_str()).filter(|x| known.get(x).is_some()).collect();
    if body["disabled"].as_array().is_none_or(|a| a.len() != list.len()) {
        return err("Categorías no válidas.");
    }
    list.sort();
    list.dedup();
    write(|c| {
        c.execute("INSERT INTO alert_settings(id,disabled) VALUES(1,?) ON CONFLICT(id) DO UPDATE SET disabled=excluded.disabled", [json!(list).to_string()])?;
        Ok(())
    })
}
pub fn clear(body: &Value) -> R<usize> {
    let at = now();
    write(|c| {
        let n = if body["all"] == json!(true) {
            c.execute("UPDATE alerts SET cleared=? WHERE cleared IS NULL", [at])?
        } else if body["resolved"] == json!(true) {
            c.execute("UPDATE alerts SET cleared=? WHERE cleared IS NULL AND resolved IS NOT NULL", [at])?
        } else {
            let ids: Vec<i64> = arr(&body["ids"]).iter().filter_map(int).collect();
            if ids.is_empty() || ids.len() > 1000 || ids.len() != arr(&body["ids"]).len() {
                return err("Elige qué alertas limpiar.");
            }
            let mut q = c.prepare("UPDATE alerts SET cleared=? WHERE cleared IS NULL AND id=?")?;
            let mut n = 0;
            for id in ids {
                n += q.execute(params![at, id])?;
            }
            n
        };
        c.execute("DELETE FROM alerts WHERE cleared IS NOT NULL AND cleared<?", [at - KEEP_CLEARED])?;
        Ok(n)
    })
}
pub fn view() -> R<Value> {
    let (current, history) = read(|c| {
        Ok((
            rows(c, "SELECT * FROM alerts WHERE cleared IS NULL ORDER BY (resolved IS NULL) DESC, last_seen DESC LIMIT 500", [])?,
            rows(c, "SELECT * FROM alerts WHERE cleared IS NOT NULL ORDER BY cleared DESC, last_seen DESC LIMIT 200", [])?,
        ))
    })?;
    let active: Vec<&Value> = current.iter().filter(|a| a["resolved"].is_null()).collect();
    let critical = active.iter().filter(|a| s(a, "severity") == "critical").count();
    let counts = json!({"active": active.len(), "critical": critical, "uncleared": current.len(), "resolved": current.len() - active.len()});
    Ok(json!({"alerts": current, "history": history, "now": now(), "settings": settings()?, "categories": categories(), "counts": counts}))
}

// ---------------------------------------------------------------- registrar
/// Lo que se recuerda entre una revisión y la siguiente.
#[derive(Default)]
struct Memory {
    /// clave -> lecturas seguidas con el problema
    pending: HashMap<String, u32>,
    table_line: HashMap<String, String>,
    uptime: Option<i64>,
    link_downs: HashMap<String, f64>,
    pon_online: HashMap<i64, HashSet<String>>,
    sessions: Vec<(f64, usize)>,
    last_run: Option<i64>,
}
struct Check<'a> {
    mem: &'a mut Memory,
    at: f64,
    disabled: Vec<String>,
}
/// Categoría, gravedad y lecturas seguidas necesarias para abrir la alerta.
type Kind = (&'static str, &'static str, u32);
impl Check<'_> {
    fn off(&self, category: &str) -> bool {
        self.disabled.iter().any(|d| d == category)
    }
    /// Alerta de estado: `problem` es (título, detalle) si el problema está presente en esta lectura.
    fn observe(&mut self, key: &str, (category, severity, confirm): Kind, problem: Option<(String, String)>) -> R<()> {
        let at = self.at;
        let open = read(|c| row(c, "SELECT id FROM alerts WHERE key=? AND event=0 AND resolved IS NULL", [key]))?.map(|r| num(&r, "id"));
        let Some((title, detail)) = problem else {
            self.mem.pending.remove(key);
            if let Some(id) = open {
                write(|c| Ok(c.execute("UPDATE alerts SET resolved=? WHERE id=?", params![at, id])?))?;
            }
            return Ok(());
        };
        if let Some(id) = open {
            write(|c| Ok(c.execute("UPDATE alerts SET last_seen=?,detail=?,title=?,severity=? WHERE id=?", params![at, detail, title, severity, id])?))?;
            return Ok(());
        }
        let seen = self.mem.pending.entry(key.to_string()).or_default();
        *seen += 1;
        if *seen < confirm || self.off(category) {
            return Ok(());
        }
        self.mem.pending.remove(key);
        write(|c| Ok(c.execute("INSERT INTO alerts(key,category,severity,title,detail,opened,last_seen) VALUES(?1,?2,?3,?4,?5,?6,?6)", params![key, category, severity, title, detail, at])?))?;
        Ok(())
    }
    /// Aviso puntual; si se repite pronto y no se ha limpiado, suma al anterior.
    fn event(&self, key: &str, category: &str, severity: &str, title: &str, detail: &str) -> R<()> {
        if self.off(category) {
            return Ok(());
        }
        let at = self.at;
        write(|c| {
            match row(c, "SELECT id FROM alerts WHERE key=? AND event=1 AND cleared IS NULL AND last_seen>=? ORDER BY id DESC LIMIT 1", params![key, at - EVENT_MERGE])? {
                Some(r) => c.execute("UPDATE alerts SET last_seen=?,detail=?,count=count+1 WHERE id=?", params![at, detail, num(&r, "id")])?,
                None => c.execute("INSERT INTO alerts(key,category,severity,title,detail,event,opened,last_seen,resolved) VALUES(?1,?2,?3,?4,?5,1,?6,?6,?6)", params![key, category, severity, title, detail, at])?,
            };
            Ok(())
        })
    }

    // ------------------------------------------------------------ detectores
    fn lines(&mut self, main: &Value, snapshot: &Value, ping: &dyn Fn(&str) -> Value) -> R<()> {
        let mut users: HashMap<&str, usize> = HashMap::new();
        for c in arr(&snapshot["clients"]).iter().filter(|c| is_true(c, "online")) {
            *users.entry(s(&c["path"]["line"], "id")).or_default() += 1;
        }
        let name = |l: &Value| or(s(l, "name"), s(l, "id")).to_string();
        for l in arr(&main["wan"]) {
            let (id, ping) = (s(l, "id"), ping(s(l, "id")));
            let fresh = self.at - ping["at"].as_f64().unwrap_or(0.0) < 150.0;
            let loss = ping["loss"].as_i64().filter(|_| fresh);
            let mut reasons = vec![];
            if l["running"] == json!(false) {
                reasons.push(format!("el puerto {} no tiene enlace", or(s(l, "interface"), s(l, "port"))));
            }
            if l["active"] == json!(false) {
                reasons.push(format!("la ruta testigo {id} está inactiva"));
            }
            if loss == Some(100) {
                reasons.push(format!("{id} no responde (100 % de pérdida)"));
            }
            let clients = users.get(id).map_or(String::new(), |n| format!(" · {n} clientes salían por esta línea"));
            let place = format!("Puerto {} · testigo {id}{clients}", or(s(l, "port"), s(l, "interface")));
            let down = !reasons.is_empty();
            let problem = down.then(|| (format!("Línea caída: {}", name(l)), format!("Se detectó: {}. {place}.", reasons.join("; "))));
            self.observe(&format!("line_down:{id}"), ("lines", "critical", 2), problem)?;
            let bad = !down && (loss.is_some_and(|x| (20..100).contains(&x)) || fresh && ping["avg"].as_f64().is_some_and(|x| x > 150.0));
            let problem = bad.then(|| (format!("Línea inestable: {}", name(l)), format!("Pérdida {} %, latencia media {} ms hacia {id}. {place}.", show(&ping["loss"]), show(&ping["avg"]))));
            self.observe(&format!("line_bad:{id}"), ("lines", "warning", 3), problem)?;
        }
        let label = |id: &str| arr(&main["wan"]).iter().find(|l| s(l, "id") == id).map_or(id.to_string(), name);
        for (table, id) in main["table_line"].as_object().into_iter().flatten() {
            let id = text(id);
            if let Some(prev) = self.mem.table_line.insert(table.clone(), id.clone()).filter(|p| *p != id) {
                self.event(&format!("line_switch:{table}"), "lines", "warning", &format!("Cambio de línea en la tabla {table}"), &format!("El tráfico pasó de {} a {}.", label(&prev), label(&id)))?;
            }
        }
        Ok(())
    }
    /// ¿Sin datos recientes? Devuelve el motivo.
    fn stale(&self, d: &Device, old: &str) -> Option<String> {
        let error = d.error.clone().filter(|e| !e.is_empty());
        error.or((self.at - d.updated_at.unwrap_or(0.0) > STALE).then(|| old.to_string()))
    }
    fn rb(&mut self, main: &Device, connected: bool) -> R<()> {
        let mut stale = self.stale(main, "Los datos de la RB tienen más de 5 minutos.");
        if !connected && main.error.as_deref().unwrap_or("").is_empty() {
            stale = Some("RecordNet no está conectado a la RB.".into());
        }
        let bad = stale.is_some();
        self.observe("rb_unreachable", ("rb", "critical", 2), stale.map(|x| ("RecordNet no puede leer la RB principal".into(), x)))?;
        let Some(data) = main.data.as_deref().filter(|_| !bad) else { return Ok(()) };
        let up = duration_seconds(s(&data["resource"], "uptime"));
        let prev = std::mem::replace(&mut self.mem.uptime, up);
        if matches!((prev, up), (Some(p), Some(u)) if u + 120 < p) {
            self.event("rb_reboot", "rb", "critical", "La RB principal se reinició", &format!("Lleva encendida {}.", s(&data["resource"], "uptime")))?;
        }
        let cpu = to_int(&data["resource"]["cpu-load"]).filter(|c| *c >= 90);
        self.observe("rb_cpu", ("rb", "warning", 6), cpu.map(|c| ("CPU de la RB muy alta".into(), format!("Uso de CPU: {c} %."))))?;
        let temps = arr(&data["health"]).iter().filter(|h| s(h, "name").contains("temperature")).filter_map(|h| number(&h["value"]));
        let hot = temps.reduce(f64::max).filter(|t| *t >= 70.0);
        self.observe("rb_temp", ("rb", "warning", 3), hot.map(|t| ("Temperatura alta en la RB".into(), format!("{t:?} °C."))))?;
        let mut role: HashMap<&str, String> = arr(&data["wan"]).iter().map(|l| (s(l, "port"), format!("línea {}", or(s(l, "name"), s(l, "id"))))).collect();
        if let Some(port) = data["olt_uplink"]["rb_port"].as_str() {
            role.insert(port, "enlace con la OLT".into());
        }
        for i in arr(&data["interfaces"]) {
            let (name, Some(downs)) = (s(i, "name"), i["link_downs"].as_f64()) else { continue };
            let Some(role) = role.get(name) else { continue };
            if let Some(prev) = self.mem.link_downs.insert(name.to_string(), downs).filter(|p| downs > *p) {
                let comment = if s(i, "comment").is_empty() { String::new() } else { format!(" · {}", s(i, "comment")) };
                self.event(&format!("port_flap:{name}"), "rb", "warning", &format!("El puerto {name} ({role}) perdió el enlace"), &format!("{} caída(s) de enlace desde la lectura anterior{comment}.", (downs - prev) as i64))?;
            }
        }
        Ok(())
    }
    fn olt(&mut self, olt: &Device, by_onu: &HashMap<String, Vec<(String, String)>>) -> R<()> {
        if olt.config.is_none() && olt.data.is_none() {
            return Ok(());
        }
        let stale = self.stale(olt, "Los datos de la OLT tienen más de 5 minutos.");
        let bad = stale.is_some();
        self.observe("olt_unreachable", ("olt", "critical", 2), stale.map(|x| ("La OLT no responde".into(), x)))?;
        let Some(data) = olt.data.as_deref().filter(|_| !bad) else { return Ok(()) };
        let onus = arr(&data["onus"]);
        let client = |id: &str| by_onu.get(id).map(|c| who(c));
        for p in arr(&data["pons"]) {
            let (pon, total) = (num(p, "pon"), num(p, "total"));
            let of_pon = || onus.iter().filter(|o| num(o, "pon") == pon);
            let on: HashSet<String> = of_pon().filter(|o| is_true(o, "online")).map(|o| s(o, "id").to_string()).collect();
            let prev = self.mem.pon_online.insert(pon, on.clone()).unwrap_or_default();
            let mut gone: Vec<&String> = prev.difference(&on).collect();
            if gone.len() as i64 >= round0(0.3 * total as f64).max(5) {
                gone.sort_by_key(|id| id.rsplit(':').next().and_then(|n| n.parse::<i64>().ok()).unwrap_or(0));
                let mut names: Vec<String> = gone.iter().take(12).map(|id| format!("{} [{id}]", client(id).unwrap_or("sin cliente".into()))).collect();
                if gone.len() > 12 {
                    names.push(format!("y {} más", gone.len() - 12));
                }
                self.event(
                    &format!("pon_drop:{pon}"),
                    "olt",
                    "critical",
                    &format!("Caída masiva en el PON 0/{pon}: {} ONUs", gone.len()),
                    &format!("Se apagaron {} ONUs a la vez (de {} a {} en línea). Posible corte de fibra o de energía. Afectados: {}.", gone.len(), prev.len(), on.len(), names.join("; ")),
                )?;
            }
            let down = total >= 3 && num(p, "online") == 0;
            let linked = of_pon().filter(|o| by_onu.contains_key(s(o, "id"))).count();
            self.observe(&format!("pon_down:{pon}"), ("olt", "critical", 2), down.then(|| (format!("PON 0/{pon} sin ONUs en línea"), format!("Las {total} ONUs del PON están apagadas ({linked} con cliente enlazado)."))))?;
        }
        let opened = read(|c| rows(c, "SELECT key FROM alerts WHERE event=0 AND resolved IS NULL", []))?;
        let opened: HashSet<&str> = opened.iter().map(|r| s(r, "key")).collect();
        for o in onus {
            let id = s(o, "id");
            let key = format!("onu_signal:{id}");
            // Histéresis: no abrir y cerrar por una décima.
            let limit = if opened.contains(key.as_str()) { -26.5 } else { -27.0 };
            let bad = is_true(o, "online") && o["rx_power"].as_f64().is_some_and(|rx| rx < limit);
            if !bad && !self.mem.pending.contains_key(&key) && !opened.contains(key.as_str()) {
                continue;
            }
            let problem = bad.then(|| {
                let c = client(id);
                let title = c.as_ref().map_or(format!("Señal mala: ONU {id} (sin cliente enlazado)"), |c| format!("Señal mala: {c} · ONU {id}"));
                let head = c.map_or(String::new(), |c| format!("Cliente: {c}. "));
                (title, format!("{head}ONU {id} en el PON 0/{} · MAC {} · recibe {} dBm (mínimo recomendado −27 dBm).", num(o, "pon"), or(s(o, "mac"), "—"), show(&o["rx_power"])))
            });
            self.observe(&key, ("signal", "warning", 3), problem)?;
        }
        Ok(())
    }
    fn clients(&mut self, snapshot: &Value) -> R<()> {
        let clients = arr(&snapshot["clients"]);
        if clients.is_empty() {
            return Ok(());
        }
        let (at, online) = (self.at, clients.iter().filter(|c| is_true(c, "online")).count());
        let hist = &mut self.mem.sessions;
        hist.retain(|x| at - x.0 <= 300.0);
        hist.push((at, online));
        let peak = hist.iter().map(|x| x.1).max().unwrap_or(0);
        if peak >= 20 && peak - online >= 10 && online as f64 <= 0.8 * peak as f64 {
            *hist = vec![(at, online)];
            self.event("pppoe_drop", "clients", "critical", "Bajaron de golpe las sesiones PPPoE", &format!("De {peak} a {online} clientes conectados en menos de 5 minutos."))?;
        }
        Ok(())
    }
    fn system(&mut self, billing_error: &str) -> R<()> {
        let since = self.mem.last_run;
        let runs = read(|c| rows(c, "SELECT r.id,r.status,r.summary,t.name FROM scheduled_runs r LEFT JOIN scheduled_tasks t ON t.id=r.task_id WHERE r.id>? AND r.finished IS NOT NULL ORDER BY r.id", [since.unwrap_or(-1)]))?;
        self.mem.last_run = runs.last().map(|r| num(r, "id")).or(since).or(Some(0));
        // Al arrancar no se avisa de lo ya ocurrido.
        for r in runs.iter().filter(|r| since.is_some() && matches!(s(r, "status"), "error" | "partial")) {
            let kind = if s(r, "status") == "error" { "error" } else { "resultado parcial" };
            self.event(&format!("task_error:{}", r["id"]), "system", "warning", &format!("Tarea con {kind}: {}", or(s(r, "name"), "tarea eliminada")), s(r, "summary"))?;
        }
        self.observe("billing_error", ("system", "warning", 2), (!billing_error.is_empty()).then(|| ("Error en la facturación automática".into(), cut(billing_error, 300))))?;
        if let (Ok(free), Ok(total)) = (fs2::available_space(config::root()), fs2::total_space(config::root())) {
            let (gb, part) = (free as f64 / 1024f64.powi(3), free as f64 / total.max(1) as f64);
            let low = gb < 2.0 || part < 0.08;
            self.observe("disk_low", ("system", "warning", 1), low.then(|| ("Poco espacio en el disco del servidor".into(), format!("Quedan {gb:.1} GB libres ({:.0}%).", part * 100.0))))?;
        }
        Ok(())
    }
}
fn or<'a>(a: &'a str, b: &'a str) -> &'a str {
    if a.is_empty() { b } else { a }
}
/// ONU -> [(nombre, usuario PPPoE)], por los datos actuales y, si no, por el último enlace conocido.
fn onu_clients(snapshot: &Value, links: Vec<(String, String)>) -> HashMap<String, Vec<(String, String)>> {
    let mut out: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for c in arr(&snapshot["clients"]) {
        if let Some(id) = c["onu"]["id"].as_str() {
            let user = s(c, "username");
            out.entry(id.to_string()).or_default().push((or(s(c, "comment").trim(), user).to_string(), user.to_string()));
        }
    }
    for (user, id) in links {
        out.entry(id).or_insert_with(|| vec![(user.clone(), user)]);
    }
    out.into_iter().collect()
}
/// «Juan Pérez (jperez)»
fn who(clients: &[(String, String)]) -> String {
    let names: Vec<String> = clients.iter().take(3).map(|(n, u)| if n == u { n.clone() } else { format!("{n} ({u})") }).collect();
    let more = if clients.len() > 3 { format!(" y {} más", clients.len() - 3) } else { String::new() };
    names.join(", ") + &more
}

pub fn start() {
    static MEMORY: Mutex<Option<Memory>> = Mutex::new(None);
    every(45.0, |_| 30.0, || {
        let Ok(cfg) = settings() else { return };
        let disabled = arr(&cfg["disabled"]).iter().map(text).collect();
        let (snap, main, olt) = (server::snapshot().unwrap_or_default(), devices::main_state(), devices::olt_state());
        let mut guard = MEMORY.lock();
        let mut c = Check { mem: guard.get_or_insert_default(), at: now(), disabled };
        // Un detector con fallo no detiene a los demás.
        let nothing = Value::Null;
        let _ = c.lines(main.data.as_deref().unwrap_or(&nothing), &snap, &devices::line_ping);
        let _ = c.rb(&main, server::rb().is_some());
        let _ = c.olt(&olt, &onu_clients(&snap, devices::links()));
        let _ = c.clients(&snap);
        let _ = c.system(s(&billing_worker::status(), "last_error"));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_db;
    use std::sync::Arc;
    fn check(mem: &mut Memory, at: f64) -> Check<'_> {
        Check { mem, at, disabled: vec![] }
    }
    fn device(data: Value) -> Device {
        Device { config: Some(json!({})), data: Some(Arc::new(data)), updated_at: Some(now()), ..Default::default() }
    }
    fn keys() -> Vec<(String, bool)> {
        arr(&view().unwrap()["alerts"]).iter().map(|a| (s(a, "key").to_string(), a["resolved"].is_null())).collect()
    }
    #[test]
    fn linea_caida_y_recuperada() {
        let (_db, mut m) = (test_db(), Memory::default());
        let main = |on: bool, line: &str| json!({"wan": [{"id": "192.0.2.11", "name": "Dedicado", "port": "ether2", "running": on, "active": true}], "table_line": {"main": line}});
        let snap = json!({"clients": [{"online": true, "path": {"line": {"id": "192.0.2.11"}}}]});
        let none = |_: &str| Value::Null;
        check(&mut m, 1.0).lines(&main(false, "a"), &snap, &none).unwrap();
        assert!(keys().is_empty());
        check(&mut m, 2.0).lines(&main(false, "b"), &snap, &none).unwrap();
        let v = view().unwrap();
        let find = |k: &str| arr(&v["alerts"]).iter().find(|a| s(a, "key") == k).unwrap().clone();
        assert!(s(&find("line_down:192.0.2.11"), "detail").contains("ether2 · testigo 192.0.2.11 · 1 clientes"));
        assert!(s(&find("line_switch:main"), "detail").contains("de a a b"));
        assert_eq!(v["counts"]["critical"], 1);
        check(&mut m, 3.0).lines(&main(true, "b"), &snap, &none).unwrap();
        assert!(keys().iter().all(|k| !k.1));
        assert_eq!(clear(&json!({"resolved": true})).unwrap(), 2);
        assert!(clear(&json!({"ids": ["x"]})).is_err());
        assert_eq!(arr(&view().unwrap()["history"]).len(), 2);
    }
    #[test]
    fn rb_reiniciada_y_puertos() {
        let (_db, mut m) = (test_db(), Memory::default());
        let data = |up: &str, downs: f64| device(json!({"resource": {"uptime": up, "cpu-load": "10"}, "wan": [{"id": "x", "port": "ether2", "name": "L"}], "interfaces": [{"name": "ether2", "link_downs": downs}, {"name": "ether9", "link_downs": downs}]}));
        check(&mut m, now()).rb(&data("2h", 1.0), true).unwrap();
        check(&mut m, now()).rb(&data("1m", 3.0), true).unwrap();
        assert_eq!(keys().iter().map(|k| k.0.as_str()).collect::<HashSet<_>>(), HashSet::from(["rb_reboot", "port_flap:ether2"]));
        for _ in 0..2 {
            check(&mut m, now()).rb(&Device::default(), false).unwrap();
        }
        assert!(keys().contains(&("rb_unreachable".into(), true)));
    }
    #[test]
    fn olt_senal_y_caida_masiva() {
        let (_db, mut m) = (test_db(), Memory::default());
        let olt = |on: usize, rx: f64| {
            let onus: Vec<Value> = (1..=10).map(|i| json!({"id": format!("0/1:{i}"), "pon": 1, "online": i <= on, "rx_power": if i == 1 { rx } else { -20.0 }})).collect();
            device(json!({"onus": onus, "pons": [{"pon": 1, "total": 10, "online": on}]}))
        };
        let by = onu_clients(&json!({"clients": [{"username": "ana", "comment": " Ana P ", "onu": {"id": "0/1:1"}}]}), vec![("ana".into(), "0/1:1".into()), ("leo".into(), "0/1:9".into())]);
        for _ in 0..3 {
            check(&mut m, now()).olt(&olt(10, -28.0), &by).unwrap();
        }
        check(&mut m, now()).olt(&olt(3, -26.8), &by).unwrap();
        let v = view().unwrap();
        let find = |k: &str| arr(&v["alerts"]).iter().find(|a| s(a, "key") == k).unwrap().clone();
        let signal = find("onu_signal:0/1:1");
        assert!(signal["resolved"].is_null() && s(&signal, "title") == "Señal mala: Ana P (ana) · ONU 0/1:1");
        assert!(s(&find("pon_drop:1"), "detail").contains("de 10 a 3 en línea") && s(&find("pon_drop:1"), "detail").contains("leo [0/1:9]"));
        check(&mut m, now()).olt(&olt(3, -26.0), &by).unwrap();
        assert!(keys().contains(&("onu_signal:0/1:1".into(), false)));
    }
    #[test]
    fn categorias_apagadas_y_sesiones() {
        let (_db, mut m) = (test_db(), Memory::default());
        assert!(save_settings(&json!({"disabled": ["nada"]})).is_err() && save_settings(&json!({})).is_err());
        save_settings(&json!({"disabled": ["rb", "clients", "rb"]})).unwrap();
        assert_eq!(settings().unwrap(), json!({"disabled": ["clients", "rb"]}));
        let snap = |n: usize| json!({"clients": (0..30).map(|i| json!({"online": i < n})).collect::<Vec<_>>()});
        let mut c = check(&mut m, 1.0);
        c.clients(&snap(30)).unwrap();
        c.clients(&snap(5)).unwrap();
        c.system("fallo").unwrap();
        c.system("fallo").unwrap();
        let found = keys();
        assert!(found.contains(&("pppoe_drop".into(), false)) && found.contains(&("billing_error".into(), true)));
    }
}
