//! Estado en memoria de los equipos (OLT y RB principal), en vivo, y qué ONU y qué línea usa cada cliente.
use crate::client_usage;
use crate::connection_vault as vault;
use crate::network::{self, Counters, Hops};
use crate::olt::{self, mac};
use crate::router::Rb;
use crate::util::*;
use crate::{config, line_assign, server};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, LazyLock};

const LIVE_SECONDS: i64 = 2;
/// Las estadísticas de ping cubren los últimos 15 (unos 30 s).
const PING_WINDOW: usize = 15;
const ONU_FIELDS: [&str; 21] = [
    "id", "pon", "onu", "mac", "online", "status", "rx_power", "tx_power", "temperature", "voltage", "bias_ma", "distance_m", "rtt", "online_seconds", "offline_reason", "offline_at", "online_since",
    "deregistrations", "firmware", "ports", "signal",
];

/// Lo último que se sabe de un equipo.
#[derive(Default, Clone)]
pub struct Device {
    pub config: Option<Value>,
    pub data: Option<Arc<Value>>,
    pub error: Option<String>,
    pub updated_at: Option<f64>,
    pub signal_at: Option<f64>,
}
#[derive(Default)]
struct LinePing {
    internet: VecDeque<Option<f64>>,
    gateway: VecDeque<Option<f64>>,
    history: VecDeque<Option<f64>>,
    stats: Map<String, Value>,
}
#[derive(Default)]
struct Traffic {
    rx: i64,
    tx: i64,
    running: bool,
    at: f64,
    history: VecDeque<[i64; 2]>,
}
#[derive(Default)]
struct State {
    olt: Device,
    main: Device,
    /// usuario -> servicio, interfaz y puerto de su sesión
    sessions: HashMap<String, Value>,
    /// IP -> tabla de ruteo
    ip_table: HashMap<String, String>,
    counters: Counters,
    hops: Hops,
    /// usuario -> {onu, mac, at}: último enlace conocido
    links: Map<String, Value>,
    /// «id|mac» -> desde cuándo ve el servidor esa ONU apagada (el reloj de la OLT no es fiable)
    offline: Map<String, Value>,
    onu_seen: HashMap<String, bool>,
    reach: BTreeMap<String, Value>,
    reach_targets: Vec<String>,
    pings: HashMap<String, LinePing>,
    live_at: f64,
    live_prev: Counters,
    traffic: HashMap<String, Traffic>,
    clients_at: f64,
    clients_prev: Counters,
    clients: BTreeMap<String, Value>,
    primed: bool,
    rb: Value,
    rb_at: f64,
}
static DEV: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State { links: load("onu_links.json"), offline: load("onu_offline.json"), ..Default::default() }));
/// Una sola acción a la vez sobre la OLT.
static OLT_GATE: Mutex<()> = Mutex::new(());

fn load(name: &str) -> Map<String, Value> {
    let raw = std::fs::read(config::data_dir().join(name)).unwrap_or_default();
    serde_json::from_slice(&raw).unwrap_or_default()
}
fn save(name: &str, v: &Map<String, Value>) {
    if !cfg!(test) {
        let _ = vault::atomic_write(Path::new(&config::data_dir().join(name)), Value::Object(v.clone()).to_string().as_bytes());
    }
}
fn push<T>(q: &mut VecDeque<T>, v: T, max: usize) {
    q.push_back(v);
    if q.len() > max {
        q.pop_front();
    }
}
fn list(d: &Option<Arc<Value>>, k: &str) -> Vec<Value> {
    d.as_ref().map(|d| arr(&d[k]).to_vec()).unwrap_or_default()
}

// ---------------------------------------------------------------- consulta desde otros módulos
pub fn olt_state() -> Device {
    DEV.lock().olt.clone()
}
pub fn main_state() -> Device {
    DEV.lock().main.clone()
}
pub fn line_options() -> Vec<Value> {
    list(&DEV.lock().main.data, "line_options")
}
pub fn set_ip_table(ips: &[String], table: Option<&str>) {
    let mut d = DEV.lock();
    for ip in ips {
        match table {
            Some(t) => d.ip_table.insert(ip.clone(), t.to_string()),
            None => d.ip_table.remove(ip),
        };
    }
}
/// usuario -> ONU del último enlace conocido
pub fn links() -> Vec<(String, String)> {
    DEV.lock().links.iter().filter(|(_, l)| !s(l, "onu").is_empty()).map(|(u, l)| (u.clone(), s(l, "onu").to_string())).collect()
}
/// Clientes con una ONU conocida en la OLT.
pub fn onu_users() -> HashSet<String> {
    links().into_iter().map(|l| l.0).collect()
}
/// Estadísticas de ping hacia el testigo de una línea.
pub fn line_ping(id: &str) -> Value {
    DEV.lock().pings.get(id).map_or(Value::Null, |p| p.stats.get("internet").cloned().unwrap_or_default())
}
/// Redes de clientes: las únicas que se sondean o se tocan.
pub fn reachable_target(ip: &str) -> bool {
    const NETS: [&str; 5] = ["192.168.50.0/24", "192.168.70.0/24", "192.168.60.0/24", "10.50.1.0/24", "10.50.2.0/24"];
    static PARSED: LazyLock<Vec<Net>> = LazyLock::new(|| NETS.iter().filter_map(|n| Net::parse(n)).collect());
    ip4(ip).is_some_and(|ip| PARSED.iter().any(|n| n.has(ip)))
}

// ---------------------------------------------------------------- ONUs apagadas
fn onu_key(onu: &Value) -> String {
    format!("{}|{}", s(onu, "id"), s(onu, "mac"))
}
fn track_offline(onus: &[Value]) {
    let mut d = DEV.lock();
    let at = json!(now() as i64);
    let current: Map<String, Value> = onus.iter().filter(|o| !is_true(o, "online")).map(onu_key).map(|k| (k.clone(), d.offline.get(&k).unwrap_or(&at).clone())).collect();
    if current != d.offline {
        save("onu_offline.json", &current);
        d.offline = current;
    }
}
pub fn offline_since(onu: &Value) -> Option<f64> {
    DEV.lock().offline.get(&onu_key(onu)).and_then(|t| t.as_f64())
}
/// Desde cuándo se lleva la cuenta (la ONU que más tiempo lleva apagada).
pub fn tracking_since() -> Option<f64> {
    DEV.lock().offline.values().filter_map(|t| t.as_f64()).reduce(f64::min)
}
/// Anota las ONUs que se apagan o vuelven, y el motivo que da la OLT.
fn track_onu_drops(onus: &[Value]) {
    let at = now();
    let mut by_onu: HashMap<String, Vec<String>> = HashMap::new();
    for (user, onu) in links() {
        by_onu.entry(onu).or_default().push(user);
    }
    let users = |o: &Value| by_onu.get(s(o, "id")).cloned().unwrap_or_default();
    let mut reasons = vec![];
    for o in onus {
        let on = is_true(o, "online");
        let was = DEV.lock().onu_seen.insert(s(o, "id").to_string(), on);
        for u in users(o) {
            match (was, on) {
                (Some(true), false) => client_usage::went_down(&u, "onu", at, None),
                (Some(false), true) => client_usage::came_back(&u, "onu", at),
                _ => {}
            }
        }
        // Se compara por segundos en línea: el reloj de la OLT no es fiable.
        let back = o["online_seconds"].as_f64().filter(|_| on).map(|n| at - n);
        if !on || back.is_some() {
            reasons.extend(users(o).into_iter().map(|u| (u, s(o, "offline_reason").to_string(), back)));
        }
    }
    client_usage::set_onu_reasons(&reasons);
}

// ---------------------------------------------------------------- cliente ↔ ONU ↔ línea
/// Añade a cada cliente su ONU (por la MAC de su sesión) y su recorrido: puerto de la RB y línea de salida.
pub fn attach(snapshot: &mut Value) {
    let mut guard = DEV.lock();
    let d = &mut *guard;
    let main = d.main.data.clone().unwrap_or_default();
    let lines: HashMap<&str, &Value> = arr(&main["wan"]).iter().map(|l| (s(l, "id"), l)).collect();
    let olt = d.olt.data.clone();
    let onus = olt.as_ref().map(|o| arr(&o["onus"])).unwrap_or(&[]);
    let by_id: HashMap<&str, &Value> = onus.iter().map(|o| (s(o, "id"), o)).collect();
    let by_mac: HashMap<&str, &str> = onus.iter().filter(|o| !s(o, "mac").is_empty()).map(|o| (s(o, "mac"), s(o, "id"))).collect();
    let (mut targets, mut changed) = (vec![], false);
    for c in snapshot["clients"].as_array_mut().into_iter().flatten() {
        let user = s(c, "username").to_string();
        let ips: Vec<String> = s(c, "address").split(',').map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect();
        let probes: Vec<&String> = ips.iter().filter(|ip| reachable_target(ip)).collect();
        c["reach"] = probes.first().and_then(|ip| d.reach.get(*ip)).cloned().unwrap_or_default();
        targets.extend(probes.into_iter().cloned());
        let hops = ips.iter().filter_map(|ip| d.hops.level(ip)).max();
        c["router_hops"] = json!(hops);
        c["router_extra"] = json!(hops.map(|h| h > 0));
        let session = d.sessions.get(&user);
        c["path"] = if session.is_none() && ips.is_empty() {
            Value::Null
        } else {
            let table = ips.iter().find_map(|ip| d.ip_table.get(ip)).map_or("main", |t| t.as_str());
            let line = main["table_line"][table].as_str().filter(|_| !ips.is_empty()).and_then(|l| lines.get(l));
            let ses = |k: &str| session.map_or(Value::Null, |x| x[k].clone());
            json!({"rb_interface": ses("interface"), "rb_port": ses("port"), "service": ses("service"), "routing_table": if ips.is_empty() { None } else { Some(table) }, "line": line.map(|l| pick(l, &["id", "name", "port"]))})
        };
        let Some(olt) = &olt else { continue };
        let caller = mac(s(c, "caller_id"));
        let current = Some(&caller).filter(|m| !m.is_empty()).and_then(|m| olt["fdb"][m].as_str().or(by_mac.get(m.as_str()).copied()));
        let known = d.links.get(&user).map(|l| s(l, "onu").to_string());
        let (id, source) = match current {
            Some(id) => {
                if known.as_deref() != Some(id) {
                    d.links.insert(user, json!({"onu": id, "mac": caller, "at": now() as i64}));
                    changed = true;
                }
                (id.to_string(), "Sesión actual")
            }
            None => (known.unwrap_or_default(), "Último enlace conocido"),
        };
        c["onu"] = by_id.get(id.as_str()).map_or(Value::Null, |o| merge(&pick(o, &ONU_FIELDS), &json!({"link": source})));
    }
    if !targets.is_empty() {
        d.reach_targets = targets;
    }
    if changed {
        save("onu_links.json", &d.links);
    }
}

// ---------------------------------------------------------------- acciones sobre la OLT
fn log_action(text: &str) {
    use std::io::Write;
    let file = std::fs::OpenOptions::new().create(true).append(true).open(config::data_dir().join("olt_acciones.log"));
    if let Ok(mut f) = file {
        let _ = writeln!(f, "{} {text}", local_time(now(), "%Y-%m-%d %H:%M:%S"));
    }
}
/// (conexión, ONU) para una acción, comprobando que la ONU siga en la lista.
fn action_target(id: &str) -> R<(Value, Value)> {
    if olt::onu_id(id).is_none() {
        return err_st(502, "ID de ONU no válido.");
    }
    let st = olt_state();
    let Some(cfg) = st.config else { return err_st(502, "Conecta la OLT primero.") };
    match list(&st.data, "onus").into_iter().find(|o| s(o, "id") == id) {
        Some(o) => Ok((cfg, o)),
        None => err_st(502, "Esa ONU ya no aparece en la OLT. Actualiza la lista."),
    }
}
pub fn reboot_onu(id: &str) -> R<Value> {
    let _g = OLT_GATE.lock();
    let id = id.trim();
    let (cfg, onu) = action_target(id)?;
    if !is_true(&onu, "online") {
        return err_st(502, format!("La ONU {id} está fuera de línea; no se puede reiniciar."));
    }
    // Se envía el nombre que ya tiene, así que solo cambia la operación.
    let name = Some(s(&onu, "name")).filter(|n| full(re!(r"[\w .\-]{1,30}"), n)).unwrap_or("NA");
    for (user, _) in links().iter().filter(|l| l.1 == id) {
        client_usage::note_action(user, "reboot");
    }
    olt::act(&cfg, olt::Action::Reboot(id, name))?;
    log_action(&format!("reiniciar ONU {id} mac={}", s(&onu, "mac")));
    Ok(json!({"message": format!("Orden de reinicio enviada a la ONU {id}. Vuelve en 1–2 minutos."), "onu": id}))
}
/// Elimina (desregistra) una ONU de la OLT. Hay que escribir su ID exacto como confirmación.
pub fn delete_onu(id: &str, confirm: &str, save_config: bool) -> R<Value> {
    let _g = OLT_GATE.lock();
    let id = id.trim();
    if olt::onu_id(id).is_some() && confirm.trim() != id {
        return err_st(502, "Para confirmar, escribe exactamente el ID de la ONU.");
    }
    let (cfg, onu) = action_target(id)?;
    olt::act(&cfg, olt::Action::Delete(id))?;
    let saved = save_config && olt::act(&cfg, olt::Action::SaveConfig).is_ok();
    let still = olt::info(&cfg).ok().map(|data| {
        let still = arr(&data["onus"]).iter().any(|o| s(o, "id") == id && o["mac"] == onu["mac"]);
        set_olt(cfg, data);
        still
    });
    log_action(&format!("eliminar ONU {id} mac={} estado={} guardado={saved} sigue={still:?}", s(&onu, "mac"), if is_true(&onu, "online") { "en linea" } else { "fuera de linea" }));
    let message = if still == Some(true) {
        format!("La OLT recibió la orden, pero la ONU {id} sigue en la lista (puede haberse vuelto a registrar si está conectada).")
    } else if saved {
        format!("ONU {id} eliminada y configuración guardada en la OLT.")
    } else {
        format!("ONU {id} eliminada. No se pudo guardar la configuración: guárdala desde la OLT para que no reaparezca tras un reinicio.")
    };
    Ok(json!({"message": message, "devices": view()}))
}

// ---------------------------------------------------------------- conexión y lectura
fn set_olt(cfg: Value, data: Value) {
    DEV.lock().olt = Device { config: Some(cfg), data: Some(Arc::new(data)), updated_at: Some(now()), ..Default::default() };
}
fn check_kind(kind: &Value) -> R<()> {
    if *kind != json!("olt") {
        return err_st(502, "Equipo no válido.");
    }
    Ok(())
}
pub fn connect(body: &Value) -> R<Value> {
    check_kind(&body["kind"])?;
    let bad = |m: &str| err_st(502, m);
    let saved = vault::load_olt()?.unwrap_or_default();
    let host = Some(text(&body["host"])).filter(|h| !h.is_empty()).unwrap_or(text(&saved["host"]));
    let Some(ip) = ip4(host.trim()) else { return bad("Escribe la IP privada del equipo (por ejemplo 10.20.0.2).") };
    if !ip.is_private() {
        return bad("Solo se permiten IPs privadas de tu red.");
    }
    let (mut user, mut password) = (text(&body["username"]).trim().to_string(), s(body, "password").to_string());
    if password.is_empty() && !saved.is_null() {
        if !user.is_empty() && user != s(&saved, "username") {
            return bad("Para usar otro usuario escribe su contraseña.");
        }
        (user, password) = (s(&saved, "username").into(), s(&saved, "password").into());
    }
    if user.is_empty() || password.is_empty() {
        return bad("Falta el usuario o la contraseña del equipo.");
    }
    if user.chars().count() > 64 || password.chars().count() > 256 || user.contains(':') || format!("{user}{password}").contains(['\r', '\n']) {
        return bad("El formato de las credenciales no es válido.");
    }
    let cfg = json!({"host": ip.to_string(), "username": user, "password": password});
    let data = olt::info(&cfg)?;
    if body.get("remember").is_none_or(|r| !empty(r)) {
        vault::save_olt(&cfg)?;
    }
    set_olt(cfg, data);
    Ok(view())
}
pub fn disconnect(kind: &Value) -> R<Value> {
    check_kind(kind)?;
    vault::forget_olt()?;
    DEV.lock().olt = Device::default();
    Ok(view())
}
fn poll_olt() {
    let config = match olt_state().config.map_or_else(vault::load_olt, |c| Ok(Some(c))) {
        Ok(Some(c)) => c,
        Ok(None) => return,
        Err(e) => {
            DEV.lock().olt = Device { error: Some(e.msg), ..Default::default() };
            return;
        }
    };
    match olt::info(&config) {
        Ok(data) => {
            track_offline(arr(&data["onus"]));
            set_olt(config, data);
        }
        Err(e) => {
            let mut d = DEV.lock();
            d.olt.config = Some(config);
            d.olt.error = Some(if e.internal { "No se pudo actualizar el equipo.".into() } else { e.msg });
        }
    }
}
fn poll_main(rb: &dyn Rb) {
    let mut counters = DEV.lock().counters.clone();
    let mut info = match network::routeros_info(rb, &mut counters) {
        Ok(i) => i,
        Err(_) => {
            DEV.lock().main.error = Some("No se pudieron leer las interfaces y la salud de la RB principal.".into());
            return;
        }
    };
    let mut paths = Default::default();
    let mut rest = || -> R<()> {
        info["wan"] = json!([]);
        let (lines, table_line) = network::wan_info(rb, arr(&info["interfaces"]))?;
        info["wan"] = json!(lines);
        info["table_line"] = json!(table_line);
        paths = network::pppoe_paths(rb)?;
        let options = || -> R<Vec<Value>> { Ok(line_assign::options(&lines, &table_line, &line_assign::mark_lists(rb)?, &line_assign::table_order(rb)?)) };
        info["line_options"] = json!(options().unwrap_or_default());
        Ok(())
    };
    let _ = rest();
    let mut d = DEV.lock();
    d.counters = counters;
    let (sessions, ip_table, hops) = paths;
    d.hops.record(&hops, now());
    d.sessions = sessions;
    d.ip_table = ip_table;
    d.main = Device { data: Some(Arc::new(info)), error: Some(String::new()), updated_at: Some(now()), ..Default::default() };
}
/// Actualiza todos los equipos; un fallo en uno no afecta a los demás.
pub fn poll(rb: Option<&dyn Rb>) -> Value {
    poll_olt();
    if let Some(rb) = rb {
        poll_main(rb);
    }
    view()
}

// ---------------------------------------------------------------- en vivo
/// Tráfico de las interfaces de cada línea, con la lista de interfaces ya leída.
fn live_traffic(interfaces: &[Value], at: f64) {
    let mut guard = DEV.lock();
    let d = &mut *guard;
    let names: HashSet<String> = list(&d.main.data, "wan").iter().map(|l| s(l, "interface").to_string()).collect();
    for r in interfaces.iter().filter(|r| names.contains(s(r, "name"))) {
        let (name, Some(rx), Some(tx)) = (s(r, "name"), number(&r["rx-byte"]), number(&r["tx-byte"])) else { continue };
        let prev = d.live_prev.insert(name.to_string(), (at, rx, tx));
        if let Some((rx, tx)) = network::speed(prev.as_ref(), at, rx, tx, 0.5, 60.0) {
            let t = d.traffic.entry(name.to_string()).or_default();
            (t.rx, t.tx, t.running, t.at) = (rx, tx, is_true(r, "running"), at);
            push(&mut t.history, [rx, tx], 60);
        }
    }
    d.live_at = at;
}
/// Bajada y subida de cada cliente (la bajada del cliente es el `tx` de la RB) y caídas de sesión.
fn live_clients(rb: &dyn Rb, interfaces: &[Value], at: f64) {
    let (mut seen, mut resets, mut samples) = (Counters::new(), vec![], vec![]);
    let before = DEV.lock().clients_prev.clone();
    for r in interfaces.iter().filter(|r| s(r, "type") == "pppoe-in") {
        let Some(user) = s(r, "name").strip_prefix("<pppoe-").and_then(|n| n.strip_suffix('>')) else { continue };
        let (Some(rx), Some(tx)) = (number(&r["rx-byte"]), number(&r["tx-byte"])) else { continue };
        seen.insert(user.to_string(), (at, rx, tx));
        let Some(prev) = before.get(user) else { continue };
        if rx < prev.1 || tx < prev.2 {
            resets.push(user.to_string()); // se reconectó entre dos lecturas
        } else if let Some((up, down)) = network::speed(Some(prev), at, rx, tx, 0.5, 60.0) {
            client_usage::record(user, at, (tx - prev.2) as i64, (rx - prev.1) as i64, down, up);
            samples.push((user.to_string(), json!({"down": down, "up": up, "at": at})));
        }
    }
    // Una lectura sin ninguna sesión se toma como fallida, no como una caída masiva.
    let valid = !seen.is_empty() || before.len() < 5;
    let (primed, need_rb) = {
        let mut d = DEV.lock();
        let was = d.primed;
        d.primed |= !seen.is_empty();
        d.clients.extend(samples);
        d.clients.retain(|u, _| seen.contains_key(u));
        d.clients_at = at;
        if valid {
            d.clients_prev = seen.clone();
        }
        (was, at - d.rb_at >= 10.0 || d.rb.is_null())
    };
    if primed && valid {
        before.keys().filter(|u| !seen.contains_key(*u)).for_each(|u| client_usage::went_down(u, "pppoe", at, None));
        seen.keys().filter(|u| !before.contains_key(*u)).for_each(|u| client_usage::came_back(u, "pppoe", at));
        resets.iter().for_each(|u| client_usage::went_down(u, "pppoe", at, Some(at)));
    } else if !primed && !seen.is_empty() {
        // Cierra las caídas que quedaron abiertas al reiniciar el servidor.
        client_usage::came_back_many(&seen.into_keys().collect::<Vec<_>>(), "pppoe", at);
    }
    client_usage::maybe_flush(at);
    const RES: [&str; 4] = ["cpu-load", "free-memory", "total-memory", "uptime"];
    if let Some(Ok(r)) = need_rb.then(|| rb.get("system/resource", &RES)) {
        let mut d = DEV.lock();
        d.rb = pick(r.first().unwrap_or(&json!({})), &RES);
        d.rb_at = at;
    }
}
/// Relee las señales y el sistema de la OLT, y conserva la tabla de MAC de la última lectura completa.
fn olt_live() -> R<()> {
    let st = olt_state();
    let (Some(cfg), Some(old)) = (st.config, st.data) else { return Ok(()) };
    let onus = olt::fetch_onus(&cfg)?;
    if onus.is_empty() {
        return Ok(());
    }
    track_onu_drops(&onus);
    let mut data = merge(&old, &olt::summarize(onus));
    if let Ok(sys) = olt::fetch_system(&cfg) {
        if !empty(&sys) {
            data["system"] = sys;
        }
    }
    let mut d = DEV.lock();
    if d.olt.config.as_ref() == Some(&cfg) {
        d.olt.data = Some(Arc::new(data));
        d.olt.signal_at = Some(now());
    }
    Ok(())
}
/// Un ping al testigo de cada línea (sale por ella gracias a su ruta /32) y otro a su gateway.
fn ping_lines() {
    let lines = list(&DEV.lock().main.data, "wan");
    let mut jobs = vec![];
    for l in &lines {
        for (kind, k) in [("internet", "id"), ("gateway", "next_hop")] {
            jobs.extend(ip4(s(l, k).split('/').next().unwrap_or("")).map(|ip| (s(l, "id"), kind, ip)));
        }
    }
    let times = parallel(&jobs, 32, |j| network::ping_times(j.2, 1).first().copied());
    let mut d = DEV.lock();
    for ((id, kind, ip), ms) in jobs.iter().zip(times) {
        let p = d.pings.entry(id.to_string()).or_default();
        let q = if *kind == "internet" { &mut p.internet } else { &mut p.gateway };
        push(q, ms, PING_WINDOW);
        let stats = network::window_stats(&ip.to_string(), q.make_contiguous());
        p.stats.insert(kind.to_string(), stats);
        if *kind == "internet" {
            push(&mut p.history, ms, 60);
        }
    }
}
fn probe_clients() {
    let mut ips = DEV.lock().reach_targets.clone();
    ips.sort();
    ips.dedup();
    let ips: Vec<_> = ips.iter().filter(|ip| reachable_target(ip)).filter_map(|ip| ip4(ip)).collect();
    if !ips.is_empty() {
        let found = parallel(&ips, 32, |ip| network::probe(*ip));
        DEV.lock().reach = ips.iter().map(|i| i.to_string()).zip(found).collect();
    }
}

// ---------------------------------------------------------------- lo que ve el navegador
impl State {
    fn ping(&self, line: &Value) -> Value {
        self.pings.get(s(line, "id")).map_or(Value::Null, |p| merge(&json!({"history": p.history}), &Value::Object(p.stats.clone())))
    }
    fn live(&self, line: &Value) -> Option<&Traffic> {
        self.traffic.get(s(line, "interface")).filter(|t| now() - t.at < 15.0)
    }
}
pub fn live_view() -> Value {
    let d = DEV.lock();
    let lines: Vec<Value> = list(&d.main.data, "wan")
        .iter()
        .map(|l| {
            let t = d.live(l);
            json!({"id": l["id"], "rx_bps": t.map(|t| t.rx), "tx_bps": t.map(|t| t.tx), "running": t.map(|t| t.running), "traffic_history": t.map(|t| json!(t.history)).unwrap_or(json!([])), "ping": d.ping(l)})
        })
        .collect();
    json!({"at": d.live_at, "seconds": LIVE_SECONDS, "lines": lines})
}
pub fn clients_live_view() -> Value {
    let d = DEV.lock();
    let olt = d.olt.data.clone().unwrap_or_default();
    let by_id: HashMap<&str, &Value> = arr(&olt["onus"]).iter().map(|o| (s(o, "id"), o)).collect();
    let onus: Map<String, Value> = d.links.iter().filter_map(|(u, l)| Some((u.clone(), pick(by_id.get(s(l, "onu"))?, &ONU_FIELDS)))).collect();
    let at = now();
    let fresh: BTreeMap<&String, &Value> = d.clients.iter().filter(|(_, v)| at - v["at"].as_f64().unwrap_or(0.0) < 15.0).collect();
    json!({"at": d.clients_at, "seconds": LIVE_SECONDS, "traffic": fresh, "onus": onus, "rb": if d.rb.is_null() { json!({}) } else { d.rb.clone() },
        "olt": {"cpu": olt["system"]["cpu"], "memory": olt["system"]["memory"], "totals": olt["totals"], "pons": olt["pons"], "at": d.olt.signal_at.or(d.olt.updated_at)}})
}
pub fn view() -> Value {
    let saved = vault::olt_exists();
    let assignments = line_assign::assignments().unwrap_or_default();
    let d = DEV.lock();
    let olt_data = d.olt.data.as_deref();
    let main = d.main.data.as_deref().map(|m| {
        let mut m = m.clone();
        for l in m["wan"].as_array_mut().into_iter().flatten() {
            if let Some(t) = d.live(l) {
                *l = merge(l, &json!({"rx_bps": t.rx, "tx_bps": t.tx, "traffic_history": t.history}));
            }
            l["ping"] = d.ping(l);
        }
        m["olt_uplink"] = network::olt_uplink(&m, olt_data.unwrap_or(&Value::Null));
        m
    });
    let public = olt_data.map(|o| {
        let keep = o.as_object().into_iter().flatten().filter(|(k, _)| !matches!(k.as_str(), "fdb" | "uplinks"));
        Value::Object(keep.map(|(k, v)| (k.clone(), v.clone())).collect())
    });
    let cfg = d.olt.config.as_ref();
    let reach: Vec<&Value> = d.reach.values().collect();
    json!({
        "olt": {"configured": cfg.is_some() || saved, "host": cfg.map_or("", |c| s(c, "host")), "port": null, "username": cfg.map_or("", |c| s(c, "username")), "data": public,
            "error": d.olt.error.clone().unwrap_or_default(), "updated_at": d.olt.updated_at},
        "main": {"data": main, "error": d.main.error, "updated_at": d.main.updated_at},
        "reach": {"checked": reach.len(), "alive": reach.iter().filter(|v| is_true(v, "ping")).count(), "web": reach.iter().filter(|v| !v["web"].is_null()).count(), "at": reach.iter().filter_map(|v| v["at"].as_i64()).max()},
        "line_assignments": assignments,
    })
}
pub fn start() {
    every(0.0, |_| 60.0, || {
        poll(server::rb().as_deref().map(|r| r as &dyn Rb));
    });
    every(20.0, |_| 120.0, probe_clients);
    every(10.0, |t| (LIVE_SECONDS as f64 - t).max(0.3), ping_lines);
    // Una sola consulta de interfaces cada 2 s para líneas y clientes: con más, el www-ssl de la RB se satura.
    every(8.0, |t| (LIVE_SECONDS as f64 - t).max(0.3), || {
        let Some(rb) = server::rb() else { return };
        if let Ok(rows) = rb.get("interface", &["name", "type", "rx-byte", "tx-byte", "running"]) {
            let at = now();
            live_traffic(&rows, at);
            live_clients(&*rb, &rows, at);
        }
    });
    every(30.0, |t| (10.0 - t).max(2.0), || {
        let _ = olt_live();
    });
}

/// Estado de prueba para otros módulos.
#[cfg(test)]
pub fn set_test_state(olt: Value, main: Value, links: Value, offline: Value) {
    let mut d = DEV.lock();
    let dev = |v: Value| Device { config: Some(json!({})), data: Some(Arc::new(v)), error: None, updated_at: Some(now()), signal_at: None };
    (d.olt, d.main) = (dev(olt), dev(main));
    d.links = links.as_object().cloned().unwrap_or_default();
    d.offline = offline.as_object().cloned().unwrap_or_default();
}
/// Las pruebas que usan el estado de los equipos se turnan.
#[cfg(test)]
pub static TEST_GATE: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    use crate::store::{read, rows, test_db};
    #[test]
    fn redes_de_clientes() {
        assert!(reachable_target("192.168.50.9") && reachable_target("10.50.2.1"));
        assert!(!reachable_target("8.8.8.8") && !reachable_target("192.168.1.1") && !reachable_target("192.168.50.9/32") && !reachable_target("x"));
    }
    #[test]
    fn enlaza_clientes_y_mide_su_trafico() {
        let (_g, _db) = (TEST_GATE.lock(), test_db());
        let onu = json!({"id": "0/1:3", "mac": "AA:BB:CC:DD:EE:01", "online": true, "rx_power": -20.0, "signal": "good"});
        set_test_state(
            json!({"onus": [onu], "fdb": {"AA:BB:CC:00:00:01": "0/1:3"}, "uplinks": {"11:22:33:44:55:66": "0/1"}}),
            json!({"wan": [{"id": "192.0.2.11", "name": "Dedicado", "port": "ether2", "interface": "vlan100"}], "table_line": {"main": "192.0.2.11"}, "interfaces": [{"name": "ether5", "mac": "11:22:33:44:55:66"}]}),
            json!({"viejo": {"onu": "0/1:3"}}),
            json!({}),
        );
        let mut snap = json!({"clients": [{"username": "ana", "address": "192.168.50.10", "caller_id": "aa:bb:cc:00:00:01"}, {"username": "viejo", "address": ""}, {"username": "nada"}]});
        attach(&mut snap);
        let c = &snap["clients"];
        assert_eq!((s(&c[0]["onu"], "id"), s(&c[0]["onu"], "link"), s(&c[1]["onu"], "link"), &c[2]["onu"]), ("0/1:3", "Sesión actual", "Último enlace conocido", &Value::Null));
        assert_eq!(c[0]["path"]["line"], json!({"id": "192.0.2.11", "name": "Dedicado", "port": "ether2"}));
        assert!(c[1]["path"].is_null() && c[0]["router_extra"].is_null());
        assert_eq!(view()["main"]["data"]["olt_uplink"], json!({"rb_port": "ether5", "olt_port": "0/1"}));

        let rb = FakeRb::default().with("system/resource", json!([{"cpu-load": "7"}]));
        let read_rows = |list: &[(&str, f64)]| -> Vec<Value> { list.iter().map(|(u, n)| json!({"name": format!("<pppoe-{u}>"), "type": "pppoe-in", "rx-byte": n.to_string(), "tx-byte": (n * 10.0).to_string()})).collect() };
        let t = now() - 10.0;
        live_clients(&rb, &read_rows(&[("ana", 1000.0), ("bea", 1000.0)]), t);
        live_clients(&rb, &read_rows(&[("ana", 2000.0), ("bea", 10.0)]), t + 2.0);
        live_clients(&rb, &read_rows(&[("ana", 2000.0)]), t + 4.0);
        let live = clients_live_view();
        assert_eq!(live["traffic"]["ana"]["down"], 0);
        assert_eq!(live["rb"]["cpu-load"], "7");
        let drops = read(|c| rows(c, "SELECT username,back_at IS NULL AS open FROM client_drops ORDER BY id", [])).unwrap();
        assert_eq!(drops, [json!({"username": "bea", "open": 0}), json!({"username": "bea", "open": 1})]);
        live_clients(&rb, &read_rows(&[("ana", 2000.0), ("bea", 1.0)]), t + 6.0);
        assert!(!read(|c| crate::store::has(c, "SELECT 1 FROM client_drops WHERE back_at IS NULL", [])).unwrap());
    }
}
