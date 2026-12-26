//! Sondeos desde este servidor: ping, puertos web de los routers de clientes y lectura de la RB principal
//! (interfaces, líneas de internet, sesiones PPPoE y routers extra detrás de la ONU).
use crate::http;
use crate::olt::{duration_seconds, mac};
use crate::router::Rb;
use crate::util::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- ping y puertos
/// Ejecuta el `ping` del sistema (sin abrir ventana en Windows) y devuelve su salida.
fn run_ping(ip: Ipv4Addr, count: usize, limit: Duration) -> Option<String> {
    if http::detour().is_some() {
        return Some("ttl=64 time=5 ms\n".repeat(count));
    }
    let mut cmd = Command::new("ping");
    if cfg!(windows) {
        cmd.args(["-n", &count.to_string(), "-w", "1000"]);
    } else {
        // -W va en milisegundos en macOS y en segundos en Linux.
        cmd.args(["-c", &count.to_string(), "-i", "0.3", "-W", if cfg!(target_os = "macos") { "1000" } else { "1" }]);
    }
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let mut child = cmd.arg(ip.to_string()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let start = Instant::now();
    while child.try_wait().ok()?.is_none() {
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut out = vec![];
    child.stdout.take()?.read_to_end(&mut out).ok()?;
    Some(String::from_utf8_lossy(&out).to_lowercase())
}
fn ping(ip: Ipv4Addr) -> bool {
    run_ping(ip, 1, Duration::from_secs(4)).is_some_and(|t| t.contains("ttl="))
}
/// Tiempo en ms de cada respuesta recibida.
pub fn ping_times(ip: Ipv4Addr, count: usize) -> Vec<f64> {
    let out = run_ping(ip, count, Duration::from_secs(count as u64 * 2 + 5)).unwrap_or_default();
    out.lines().filter(|l| l.contains("ttl")).filter_map(|l| re!(r"(?:time|tiempo)\s*[=<]\s*([0-9]+(?:[.,][0-9]+)?)\s*ms").captures(l)?[1].replace(',', ".").parse().ok()).collect()
}
/// Acceso web a los routers y ONUs de los clientes, en orden de preferencia.
const WEB_PORTS: [(u16, &str); 4] = [(80, "http"), (1024, "http"), (443, "https"), (8080, "http")];
pub fn probe(ip: Ipv4Addr) -> Value {
    let open = |port: u16| http::dial(SocketAddr::new(IpAddr::V4(ip), port), Duration::from_millis(1500)).is_ok();
    let found: Vec<_> = WEB_PORTS.iter().filter(|p| open(p.0)).collect();
    let first = found.first();
    json!({"ping": first.is_some() || ping(ip), "web": first.map(|p| p.0), "scheme": first.map(|p| p.1), "ports": found.iter().map(|p| p.0).collect::<Vec<_>>(), "at": now() as i64})
}
/// Pérdida, media, mínimo y máximo de una ventana de pings.
pub fn window_stats(target: &str, samples: &[Option<f64>]) -> Value {
    let got: Vec<f64> = samples.iter().flatten().copied().collect();
    let n = samples.len();
    let loss = if n == 0 { 0 } else { round0(100.0 * (n - got.len()) as f64 / n as f64) };
    let avg = (!got.is_empty()).then(|| round_n(got.iter().sum::<f64>() / got.len() as f64, 1));
    json!({"target": target, "sent": n, "received": got.len(), "loss": loss, "avg": avg, "min": got.iter().copied().reduce(f64::min), "max": got.iter().copied().reduce(f64::max),
        "last": samples.last().copied().flatten(), "at": now() as i64})
}

// ---------------------------------------------------------------- RB principal
/// Contadores anteriores: interfaz -> (hora, recibidos, enviados)
pub type Counters = HashMap<String, (f64, f64, f64)>;
/// Velocidad (recibida, enviada) en bit/s entre dos lecturas, si las dos valen.
pub fn speed(prev: Option<&(f64, f64, f64)>, at: f64, rx: f64, tx: f64, min: f64, max: f64) -> Option<(i64, i64)> {
    let (t, r, x) = prev?;
    let span = at - t;
    ((min..=max).contains(&span) && rx >= *r && tx >= *x).then(|| (round0((rx - r) * 8.0 / span), round0((tx - x) * 8.0 / span)))
}
fn first(rows: Vec<Value>) -> Value {
    rows.into_iter().next().unwrap_or(json!({}))
}
/// Recursos, salud e interfaces (sin las de túneles de clientes).
pub fn routeros_info(rb: &dyn Rb, counters: &mut Counters) -> R<Value> {
    let resource = first(rb.get("system/resource", &["board-name", "architecture-name", "version", "uptime", "cpu-load", "free-memory", "total-memory", "cpu-count"])?);
    let identity = first(rb.get("system/identity", &["name"])?);
    let health: Vec<Value> = rb.get("system/health", &["name", "value", "type"]).unwrap_or_default().iter().map(|h| pick(h, &["name", "value", "type"])).collect();
    let at = now();
    let mut new = Counters::new();
    let mut interfaces = vec![];
    for r in rb.get("interface", &[".id", "name", "type", "running", "disabled", "rx-byte", "tx-byte", "comment", "link-downs", "mac-address"])? {
        if ["pppoe-in", "pppoe-out", "l2tp-in", "pptp-in", "sstp-in", "ovpn-in"].contains(&s(&r, "type")) {
            continue;
        }
        let (rx, tx, name) = (number(&r["rx-byte"]), number(&r["tx-byte"]), s(&r, "name"));
        let mut bps = None;
        if let (Some(rx), Some(tx)) = (rx, tx) {
            bps = speed(counters.get(name), at, rx, tx, 1.0, 600.0);
            new.insert(name.to_string(), (at, rx, tx));
        }
        interfaces.push(json!({"name": r["name"], "type": r["type"], "comment": s(&r, "comment"), "running": is_true(&r, "running"), "disabled": is_true(&r, "disabled"), "rx_bytes": rx, "tx_bytes": tx,
            "rx_bps": bps.map(|b| b.0), "tx_bps": bps.map(|b| b.1), "link_downs": number(&r["link-downs"]), "mac": s(&r, "mac-address")}));
    }
    *counters = new;
    Ok(json!({"identity": s(&identity, "name"), "resource": resource, "health": health, "interfaces": interfaces}))
}
fn distance(r: &Value) -> i64 {
    to_int(&r["distance"]).filter(|d| *d != 0).unwrap_or(1)
}
fn table(r: &Value) -> &str {
    r["routing-table"].as_str().unwrap_or("main")
}
fn vlan_ports(rb: &dyn Rb) -> R<HashMap<String, String>> {
    Ok(rb.get("interface/vlan", &["name", "interface"])?.iter().map(|v| (s(v, "name").into(), s(v, "interface").into())).collect())
}
/// Líneas de internet, a partir de las rutas recursivas (gateway testigo /32), y la línea activa de cada tabla.
pub fn wan_info(rb: &dyn Rb, interfaces: &[Value]) -> R<(Vec<Value>, HashMap<String, String>)> {
    let routes = rb.get("ip/route", &["dst-address", "gateway", "routing-table", "distance", "active", "disabled", "comment", "immediate-gw"])?;
    let mut addresses = rb.get("ip/address", &["address", "interface", "disabled"])?;
    addresses.retain(|a| !is_true(a, "disabled"));
    let vlans = vlan_ports(rb)?;
    let nothing = Value::Null;
    let iface_of = |n: &str| interfaces.iter().find(|i| s(i, "name") == n).unwrap_or(&nothing);
    let mut defaults: Vec<&Value> = routes.iter().filter(|r| s(r, "dst-address") == "0.0.0.0/0" && !is_true(r, "disabled")).collect();
    let mut lines: Vec<Value> = vec![];
    for r in routes.iter().filter(|r| !is_true(r, "disabled")) {
        let Some(test) = s(r, "dst-address").strip_suffix("/32") else { continue };
        let users: Vec<&&Value> = defaults.iter().filter(|d| s(d, "gateway") == test).collect();
        if users.is_empty() {
            continue;
        }
        let gw = s(r, "gateway");
        let (hop, out) = gw.split_once('%').unwrap_or((gw, ""));
        let mut iface = if gw.contains('%') { out } else { s(r, "immediate-gw").split_once('%').map_or("", |x| x.1) };
        if let (true, Some(ip)) = (iface.is_empty(), ip4(hop.split('/').next().unwrap_or(""))) {
            iface = addresses.iter().find(|a| Net::parse(s(a, "address")).is_some_and(|n| n.has(ip))).map_or("", |a| s(a, "interface"));
        }
        let port = vlans.get(iface).map_or(iface, |p| p.as_str());
        let (info, port_info) = (iface_of(iface), iface_of(port));
        let name = [s(info, "comment"), s(port_info, "comment"), s(r, "comment"), test].into_iter().find(|t| !t.is_empty()).unwrap_or(test).trim();
        let local_ip = addresses.iter().find(|a| s(a, "interface") == iface).map_or("", |a| s(a, "address").split('/').next().unwrap_or(""));
        let best = |d: &Value| defaults.iter().filter(|x| x["routing-table"] == d["routing-table"]).map(|x| distance(x)).min();
        let mut primary: Vec<&str> = users.iter().filter(|d| Some(distance(d)) == best(d)).map(|d| table(d)).collect();
        primary.sort();
        primary.dedup();
        let line = json!({"id": test, "name": name, "route_comment": s(r, "comment"), "interface": iface, "port": port, "next_hop": hop, "local_ip": local_ip, "active": is_true(r, "active"),
            "port_disabled": is_true(port_info, "disabled"), "running": is_true(info, "running"), "rx_bps": info["rx_bps"], "tx_bps": info["tx_bps"], "link_downs": port_info["link_downs"], "primary_tables": primary});
        match lines.iter_mut().find(|l| s(l, "id") == test) {
            Some(l) => *l = line,
            None => lines.push(line),
        }
    }
    defaults.sort_by_key(|d| distance(d));
    let mut table_line = HashMap::new();
    for d in &defaults {
        if lines.iter().any(|l| s(l, "id") == s(d, "gateway") && is_true(l, "active")) {
            table_line.entry(table(d).to_string()).or_insert(s(d, "gateway").to_string());
        }
    }
    lines.retain(|l| !is_true(l, "port_disabled"));
    Ok((lines, table_line))
}

/// Routers extra detrás de la ONU. La RB apunta en estas listas las IP según el TTL de sus conexiones nuevas:
/// 63/127/255 = solo la ONU enruta; cada router extra resta 1. Un paquete raro no debe decidir, así que se
/// muestrea cada minuto y gana el nivel que domina en las últimas 24 h.
const HOP_LISTS: [&str; 4] = ["rn-router-normal", "rn-router-extra", "rn-router-extra-2", "rn-router-extra-3"];
/// `address-list-timeout` de las reglas en la RB.
const HOP_TIMEOUT: i64 = 15 * 60;
/// Una entrada cuenta como «vista ahora» si se renovó en los últimos 2,5 minutos.
const HOP_FRESH: i64 = 150;
#[derive(Default)]
pub struct Hops(HashMap<String, [Vec<f64>; 4]>);
impl Hops {
    pub fn record(&mut self, entries: &[(String, usize, Option<i64>)], at: f64) {
        for (ip, level, timeout) in entries {
            if timeout.is_some_and(|t| t < HOP_TIMEOUT - HOP_FRESH) {
                continue;
            }
            let seen = &mut self.0.entry(ip.clone()).or_default()[*level];
            if seen.last().is_none_or(|t| at - t >= 50.0) {
                seen.push(at);
            }
        }
        self.0.retain(|_, levels| {
            levels.iter_mut().for_each(|l| l.retain(|t| *t >= at - 86400.0));
            levels.iter().any(|l| !l.is_empty())
        });
    }
    /// Cantidad de routers extra (0 = solo la ONU), o None sin datos.
    pub fn level(&self, ip: &str) -> Option<usize> {
        let n = self.0.get(ip)?.each_ref().map(|l| l.len());
        let extra = n[1] + n[2] + n[3];
        // El router extra debe verse al menos 3 veces y en el 30 % de las muestras.
        if extra == 0 || n[0] > 0 && (extra < 3 || (extra as f64) / ((extra + n[0]) as f64) < 0.3) {
            return Some(0);
        }
        (1..4).rev().max_by_key(|l| n[*l])
    }
}
pub type HopEntries = Vec<(String, usize, Option<i64>)>;
type Paths = (HashMap<String, Value>, HashMap<String, String>, HopEntries);
/// Usuario PPPoE -> servicio, interfaz y puerto; IP -> tabla de ruteo; y entradas de las listas de routers extra.
pub fn pppoe_paths(rb: &dyn Rb) -> R<Paths> {
    let servers: HashMap<String, String> = rb.get("interface/pppoe-server/server", &["service-name", "interface"])?.iter().map(|v| (s(v, "service-name").into(), s(v, "interface").into())).collect();
    let vlans = vlan_ports(rb)?;
    let mut sessions = HashMap::new();
    for r in rb.get("interface/pppoe-server", &["user", "service"])? {
        let iface = servers.get(s(&r, "service")).map_or("", |i| i.as_str());
        let port = vlans.get(iface).map_or(iface, |p| p.as_str());
        sessions.insert(s(&r, "user").to_string(), json!({"service": r["service"], "interface": iface, "port": port}));
    }
    let mut marks = HashMap::new();
    for m in rb.get("ip/firewall/mangle", &["action", "src-address-list", "new-routing-mark", "disabled"])? {
        if s(&m, "action") == "mark-routing" && !s(&m, "src-address-list").is_empty() && !is_true(&m, "disabled") {
            marks.insert(s(&m, "src-address-list").to_string(), s(&m, "new-routing-mark").to_string());
        }
    }
    let (mut ip_table, mut hops) = (HashMap::new(), vec![]);
    for e in rb.get("ip/firewall/address-list", &["list", "address", "disabled", "timeout"])?.iter().filter(|e| !is_true(e, "disabled")) {
        let (list, address) = (s(e, "list"), s(e, "address").to_string());
        if let Some(t) = marks.get(list) {
            ip_table.insert(address.clone(), t.clone());
        }
        if let Some(level) = HOP_LISTS.iter().position(|l| *l == list) {
            hops.push((address, level, duration_seconds(s(e, "timeout"))));
        }
    }
    Ok((sessions, ip_table, hops))
}
/// Por qué puerto de la RB y de la OLT se unen los dos equipos.
pub fn olt_uplink(main: &Value, olt: &Value) -> Value {
    let up = &olt["uplinks"];
    arr(&main["interfaces"])
        .iter()
        .find_map(|i| Some(json!({"rb_port": i["name"], "olt_port": up.get(mac(s(i, "mac")))?})))
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    #[test]
    fn lineas_de_internet() {
        let rb = FakeRb::default()
            .with("ip/route", json!([
                {"dst-address": "0.0.0.0/0", "gateway": "192.0.2.11", "distance": "1"},
                {"dst-address": "0.0.0.0/0", "gateway": "192.0.2.12", "distance": "2"},
                {"dst-address": "0.0.0.0/0", "gateway": "192.0.2.12", "routing-table": "claro", "distance": "1"},
                {"dst-address": "192.0.2.11/32", "gateway": "10.0.0.1%vlan100", "active": "true", "comment": "ruta"},
                {"dst-address": "192.0.2.12/32", "gateway": "10.9.0.1", "active": "false"}]))
            .with("ip/address", json!([{"address": "10.0.0.2/30", "interface": "vlan100"}, {"address": "10.9.0.2/24", "interface": "ether3"}]))
            .with("interface/vlan", json!([{"name": "vlan100", "interface": "ether2"}]));
        let ifaces = [json!({"name": "ether2", "comment": "Dedicado", "link_downs": 3.0}), json!({"name": "vlan100", "running": true, "rx_bps": 5}), json!({"name": "ether3", "comment": "Claro "})];
        let (lines, tables) = wan_info(&rb, &ifaces).unwrap();
        assert_eq!((s(&lines[0], "name"), s(&lines[0], "port"), s(&lines[0], "local_ip"), s(&lines[0], "next_hop")), ("Dedicado", "ether2", "10.0.0.2", "10.0.0.1"));
        assert_eq!((&lines[0]["primary_tables"], &lines[1]["primary_tables"]), (&json!(["main"]), &json!(["claro"])));
        assert_eq!((s(&lines[1], "interface"), s(&lines[1], "name")), ("ether3", "Claro"));
        assert_eq!(tables, [("main".to_string(), "192.0.2.11".to_string())].into());
    }
    #[test]
    fn routers_extra() {
        let mut h = Hops::default();
        let e = |l| vec![("ip".to_string(), l, Some(900))];
        for i in 0..10 {
            h.record(&e(0), i as f64 * 60.0);
        }
        h.record(&e(2), 700.0);
        assert_eq!(h.level("ip"), Some(0));
        for i in 0..6 {
            h.record(&e(2), 800.0 + i as f64 * 60.0);
        }
        h.record(&[("ip".to_string(), 3, Some(100))], 2000.0);
        assert_eq!(h.level("ip"), Some(2));
        assert_eq!(h.level("otra"), None);
        h.record(&[], 2e5);
        assert_eq!(h.level("ip"), None);
    }
    #[test]
    fn estadisticas_de_ping() {
        let v = window_stats("x", &[Some(10.0), None, Some(20.0), Some(12.0)]);
        assert_eq!((v["loss"].as_i64(), v["avg"].as_f64(), v["min"].as_f64(), v["last"].as_f64()), (Some(25), Some(14.0), Some(10.0), Some(12.0)));
    }
}
