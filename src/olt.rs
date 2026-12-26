//! OLT HiOSO EPON (HA7304): lee sus páginas web con autenticación básica y pide tres acciones fijas.
use crate::http::{self, Call};
use crate::util::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

fn fail<T>(msg: impl Into<String>) -> R<T> {
    err_st(502, msg)
}
/// MAC como AA:BB:CC:DD:EE:FF, o "" si no lo es.
pub fn mac(t: &str) -> String {
    let hex: Vec<char> = t.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 12 {
        return String::new();
    }
    hex.chunks(2).map(|p| p.iter().collect::<String>()).collect::<Vec<_>>().join(":").to_uppercase()
}
/// «1H 38M 28S» o «1w2d3h4m5s» -> segundos.
pub fn duration_seconds(t: &str) -> Option<i64> {
    let t = t.to_lowercase();
    let mut total = None;
    for m in re!(r"([0-9]+)\s*([wdhms])").captures_iter(&t) {
        let unit = match &m[2] {
            "w" => 604_800,
            "d" => 86_400,
            "h" => 3600,
            "m" => 60,
            _ => 1,
        };
        total = Some(total.unwrap_or(0) + m[1].parse::<i64>().ok()? * unit);
    }
    total
}

// ---------------------------------------------------------------- lectura de las páginas
fn unescape(t: &str) -> String {
    re!(r"&(#[0-9]+|#[xX][0-9a-fA-F]+|[a-zA-Z]+);?")
        .replace_all(t, |c: &regex::Captures| {
            let e = &c[1];
            let code = e.strip_prefix("#x").or(e.strip_prefix("#X")).map(|h| u32::from_str_radix(h, 16)).or(e.strip_prefix('#').map(|d| d.parse()));
            let ch = match (code, e) {
                (Some(n), _) => n.ok().and_then(char::from_u32),
                (_, "nbsp") => Some('\u{a0}'),
                (_, "amp") => Some('&'),
                (_, "lt") => Some('<'),
                (_, "gt") => Some('>'),
                (_, "quot") => Some('"'),
                _ => None,
            };
            ch.map_or(c[0].to_string(), |c| c.to_string())
        })
        .into_owned()
}
/// Filas de todas las tablas: el texto de cada celda, o el valor de su campo si tiene uno.
fn table_rows(html: &str) -> Vec<Vec<String>> {
    let html = re!(r"(?is)<!--.*?-->|<script\b.*?</script>").replace_all(html, "");
    let (mut out, mut row): (Vec<Vec<String>>, Option<Vec<String>>) = (vec![], None);
    let mut cell: Option<(String, Option<String>)> = None;
    let mut last = 0;
    for m in re!(r#"(?s)<(/?)([a-zA-Z][^\s/>]*)((?:[^>"']|"[^"]*"|'[^']*')*)>"#).captures_iter(&html) {
        let all = m.get(0).unwrap();
        if let Some(c) = &mut cell {
            c.0.push_str(&unescape(&html[last..all.start()]));
        }
        last = all.end();
        match (&m[1], m[2].to_lowercase().as_str()) {
            ("", "tr") => row = Some(vec![]),
            ("", "td" | "th") if row.is_some() => cell = Some(Default::default()),
            ("", "input" | "select") => {
                let Some(c) = &mut cell else { continue };
                let attrs: BTreeMap<String, String> = re!(r#"([^\s=/>"']+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+)))?"#)
                    .captures_iter(&m[3])
                    .map(|a| (a[1].to_lowercase(), unescape(a.get(2).or(a.get(3)).or(a.get(4)).map_or("", |x| x.as_str()))))
                    .collect();
                let hidden = attrs.get("type").is_some_and(|t| ["button", "submit", "hidden", "radio", "checkbox"].contains(&t.as_str()));
                if let Some(v) = attrs.get("value").filter(|_| !hidden) {
                    c.1 = Some(v.clone());
                }
            }
            ("/", "td" | "th") => {
                if let (Some(c), Some(r)) = (cell.take(), &mut row) {
                    r.push(c.1.map_or_else(|| split_ws(&c.0), |f| f.trim().to_string()));
                }
            }
            ("/", "tr") => out.extend(row.take().filter(|r| r.iter().any(|c| !c.is_empty()))),
            _ => {}
        }
    }
    out
}
/// Filas como objetos, con la primera fila que tenga esas columnas como encabezado.
fn records(rows: &[Vec<String>], required: &[&str]) -> Vec<Value> {
    let Some(i) = rows.iter().position(|r| required.iter().all(|n| r.iter().any(|c| c == n))) else { return vec![] };
    let head = &rows[i];
    rows[i + 1..].iter().filter(|r| r.len() == head.len()).map(|r| Value::Object(head.iter().cloned().zip(r.iter().map(|c| json!(c))).collect())).collect()
}
/// Valores de `var nombre=new Array(...)`: la web de HiOSO entrega así sus datos.
fn js_array(html: &str, name: &str) -> Option<Vec<String>> {
    let re = regex::Regex::new(&format!(r"(?s)var\s+{name}\s*=\s*new\s+Array\((.*?)\)\s*;")).ok()?;
    let body = re.captures(html)?;
    let token = re!(r#"'((?:[^'\\]|\\.)*)'|"((?:[^"\\]|\\.)*)"|([^,\s]+)"#);
    Some(token.captures_iter(&body[1]).filter_map(|m| m.get(1).or(m.get(2)).or(m.get(3))).map(|g| g.as_str().to_string()).collect())
}
/// «0/3:12» -> (3, 12)
pub fn onu_id(t: &str) -> Option<(i64, i64)> {
    let m = re!(r"\A[0-9]+/([0-9]+):([0-9]+)\z").captures(t)?;
    Some((m[1].parse().ok()?, m[2].parse().ok()?))
}
fn dec(t: &str) -> Option<f64> {
    number(&json!(t))
}
fn no_name(t: &str) -> &str {
    if matches!(t, "NA" | "--") { "" } else { t }
}
/// Campos de cada ONU en `onutable`, comprobados contra la tabla que dibuja la OLT.
const STRIDE: usize = 22;
fn onu_record(v: &[String]) -> Option<Value> {
    let (pon, onu) = onu_id(&v[0])?;
    let rtt = dec(&v[10]);
    // La misma estimación que muestra la OLT.
    let distance = rtt.map(|r| ((-(-(r - 192.0) * 1.64).floor()) as i64).max(1));
    let ctc = match v[7].as_str() {
        "0" => "--",
        "1" => "MpcpDiscovery",
        "5" => "CtcNegDone",
        other => other,
    };
    let reason = match (v[18].as_str(), v[21].as_str()) {
        ("0", _) => "Other".into(),
        ("3", _) => "OLT-init".into(),
        ("1", "1") => "Dying_gasp".into(),
        ("1", _) => "TIMEOUT".into(),
        (code, _) => format!("Código {code}"),
    };
    Some(json!({
        "id": v[0], "pon": pon, "onu": onu, "name": no_name(&v[1]), "mac": mac(&v[2]), "online": v[3].trim().eq_ignore_ascii_case("up"), "status": v[3],
        "firmware": v[4], "chip": v[5], "ports": dec(&v[6]), "ctc_status": ctc, "rtt": rtt, "distance_m": distance, "temperature": dec(&v[11]), "voltage": dec(&v[12]),
        "bias_ma": dec(&v[13]), "tx_power": dec(&v[14]), "rx_power": dec(&v[15]), "online_since": v[16], "offline_at": v[17], "offline_reason": reason,
        "online_seconds": dec(&v[19]).map(|x| x as i64), "deregistrations": dec(&v[20]),
    }))
}
pub fn parse_onus(html: &str) -> Vec<Value> {
    match js_array(html, "onutable") {
        Some(v) => v.as_chunks::<STRIDE>().0.iter().filter_map(|c| onu_record(c)).collect(),
        // Otras versiones de firmware: la tabla HTML ya dibujada.
        None => records(&table_rows(html), &["Id", "MacAddress", "Status", "RxPower"]).iter().filter_map(onu_from_table).collect(),
    }
}
fn onu_from_table(r: &Value) -> Option<Value> {
    let (pon, onu) = onu_id(s(r, "Id"))?;
    let n = |k: &str| number(&r[k]);
    Some(json!({
        "id": r["Id"], "pon": pon, "onu": onu, "name": no_name(s(r, "Name")), "mac": mac(s(r, "MacAddress")), "online": s(r, "Status").trim().eq_ignore_ascii_case("up"),
        "status": s(r, "Status"), "firmware": s(r, "FwVersion"), "chip": s(r, "ChipId"), "ports": n("Ports"), "rtt": n("RTT"), "distance_m": n("Distance"),
        "temperature": n("Temperature"), "voltage": null, "bias_ma": null, "tx_power": n("TxPower"), "rx_power": n("RxPower"), "online_since": s(r, "OnlineTime"),
        "offline_at": s(r, "OfflineTime"), "offline_reason": s(r, "OfflineReason"), "online_seconds": duration_seconds(s(r, "Online")),
        "deregistrations": n("DeregisterCnt"), "ctc_status": s(r, "CtcStatus"),
    }))
}
/// (MAC -> ONU, MAC -> puerto NNI/GE de la OLT)
fn parse_fdb(html: &str) -> (Map<String, Value>, Map<String, Value>) {
    let pairs: Vec<(String, String)> = match js_array(html, "olt_fdb") {
        Some(v) => v.as_chunks::<5>().0.iter().map(|c| (c[0].clone(), c[4].clone())).collect(),
        None => records(&table_rows(html), &["ObjectId", "MacAddress"]).iter().map(|r| (s(r, "ObjectId").into(), s(r, "MacAddress").into())).collect(),
    };
    let (mut onus, mut uplinks) = (Map::new(), Map::new());
    for (target, address) in &pairs {
        let address = mac(address);
        if address.is_empty() {
            continue;
        }
        if let Some(m) = re!(r"\AONU_([0-9]+/[0-9]+:[0-9]+)\z").captures(target) {
            onus.insert(address, json!(&m[1]));
        } else if let Some(m) = re!(r"\A(?:NNI|GE)_([0-9]+/[0-9]+)\z").captures(target) {
            uplinks.insert(address, json!(&m[1]));
        }
    }
    (onus, uplinks)
}
pub fn parse_system(html: &str) -> Value {
    const KEYS: [(&str, &str); 12] = [
        ("System Name", "name"),
        ("Device Model", "model"),
        ("Software Version", "software"),
        ("Revision", "revision"),
        ("MAC Address", "mac"),
        ("IP Address", "ip"),
        ("Run Time", "uptime"),
        ("Hardware Version", "hardware"),
        ("SN", "serial"),
        ("CPU Usage", "cpu"),
        ("DRAM Memory", "memory"),
        ("Total Run Time", "total_runtime"),
    ];
    let mut info: BTreeMap<String, String> = BTreeMap::new();
    match (js_array(html, "sysInfo"), js_array(html, "rowName")) {
        (Some(v), Some(names)) if !names.is_empty() && v.len() >= names.len() + 3 => {
            info.insert("System Name".into(), v[0].clone());
            info.extend(names.into_iter().zip(v[3..].iter().cloned()));
        }
        _ => info.extend(table_rows(html).into_iter().filter(|r| r.len() == 2 && r[0].ends_with(':')).map(|r| (r[0].trim_end_matches(':').trim().to_string(), r[1].clone()))),
    }
    let mut out = json!({});
    for (old, new) in KEYS {
        let Some(v) = info.get(old) else { continue };
        let percent = matches!(new, "cpu" | "memory") && !v.is_empty() && !v.ends_with('%');
        out[new] = json!(if percent { format!("{v}%") } else { v.clone() });
    }
    out
}

// ---------------------------------------------------------------- resumen
fn signal(onu: &Value) -> &'static str {
    match onu["rx_power"].as_f64() {
        _ if onu["online"] != json!(true) => "offline",
        None => "unknown",
        Some(rx) if rx < -27.0 => "bad",
        Some(rx) if !(-24.0..=-8.0).contains(&rx) => "warn",
        _ => "good",
    }
}
/// Pone a cada ONU su nivel de señal y devuelve {onus, pons, totals}.
pub fn summarize(mut onus: Vec<Value>) -> Value {
    #[derive(Default)]
    struct Pon {
        total: i64,
        online: i64,
        weak: i64,
        bad: i64,
        rx: Vec<f64>,
    }
    let (mut pons, mut all): (BTreeMap<i64, Pon>, Pon) = Default::default();
    for o in &mut onus {
        let level = signal(o);
        o["signal"] = json!(level);
        for p in [pons.entry(num(o, "pon")).or_default(), &mut all] {
            p.total += 1;
            p.online += (level != "offline") as i64;
            p.weak += (level == "warn") as i64;
            p.bad += (level == "bad") as i64;
            p.rx.extend(o["rx_power"].as_f64().filter(|_| level != "offline"));
        }
    }
    let count = |p: &Pon| json!({"total": p.total, "online": p.online, "offline": p.total - p.online, "weak": p.weak, "bad": p.bad});
    let pons: Vec<Value> = pons
        .iter()
        .map(|(n, p)| {
            let avg = (!p.rx.is_empty()).then(|| round_n(p.rx.iter().sum::<f64>() / p.rx.len() as f64, 2));
            merge(&json!({"pon": n, "rx_avg": avg, "rx_min": p.rx.iter().copied().reduce(f64::min)}), &count(p))
        })
        .collect();
    json!({"pons": pons, "totals": count(&all), "onus": onus})
}

// ---------------------------------------------------------------- conexión
fn send(config: &Value, method: &str, path: &str, body: Option<&str>, limit: usize, lost: &str) -> R<(u16, Vec<u8>)> {
    let host = s(config, "host");
    let Some(ip) = ip4(host) else { return fail("Conecta la OLT primero.") };
    let auth = format!("Basic {}", STANDARD.encode(format!("{}:{}", s(config, "username"), s(config, "password"))));
    let mut headers = vec![("Authorization", auth.as_str())];
    if body.is_some() {
        headers.push(("Content-Type", "application/x-www-form-urlencoded"));
    }
    let call = Call { method, host, addr: SocketAddr::new(IpAddr::V4(ip), 80), path, headers: &headers, body: body.map(|b| b.as_bytes()), timeout: Duration::from_secs(20), limit };
    http::call(&call, None).map_err(|_| Fail::st(502, lost))
}
/// Una página de solo lectura tal como la entrega la OLT, con su código HTTP.
pub fn visit(config: &Value, path: &str) -> R<(u16, String)> {
    let (status, raw) = send(config, "GET", path, None, 2_000_000, "sin respuesta")?;
    Ok((status, String::from_utf8_lossy(&raw).into_owned()))
}
fn request(config: &Value, method: &str, path: &str, body: Option<&str>, limit: usize, lost: &str) -> R<(u16, Vec<u8>)> {
    let (status, raw) = send(config, method, path, body, limit, lost)?;
    match status {
        401 => fail("La OLT rechazó el usuario o la contraseña."),
        200 => Ok((status, raw)),
        302 if body.is_some() || path.starts_with("/goform/") => Ok((status, raw)),
        _ => fail(format!("La OLT respondió HTTP {status}.")),
    }
}
fn fetch(config: &Value, page: &str) -> R<String> {
    let lost = "No se pudo conectar con la OLT. Revisa la red y que el servidor tenga acceso.";
    Ok(String::from_utf8_lossy(&request(config, "GET", page, None, 3_000_001, lost)?.1).into_owned())
}
pub fn fetch_onus(config: &Value) -> R<Vec<Value>> {
    Ok(parse_onus(&fetch(config, "/onuAllPonOnuList.asp")?))
}
pub fn fetch_system(config: &Value) -> R<Value> {
    Ok(parse_system(&fetch(config, "/system.asp")?))
}
/// Lectura completa: ONUs, tabla de MAC y sistema.
pub fn info(config: &Value) -> R<Value> {
    let onus = fetch_onus(config)?;
    if onus.is_empty() {
        return fail("La OLT respondió, pero no se reconoció la lista de ONUs.");
    }
    let (fdb, uplinks) = fetch(config, "/oltMacFdb.asp").map(|h| parse_fdb(&h)).unwrap_or_default();
    let mut data = summarize(onus);
    data["system"] = fetch_system(config).unwrap_or(json!({}));
    data["fdb"] = Value::Object(fdb);
    data["uplinks"] = Value::Object(uplinks);
    Ok(data)
}
/// Únicas escrituras posibles en la OLT: rutas fijas, nunca parámetros libres.
pub enum Action<'a> {
    Reboot(&'a str, &'a str),
    Delete(&'a str),
    SaveConfig,
}
pub fn act(config: &Value, action: Action) -> R<()> {
    let (method, path, body) = match action {
        Action::Reboot(id, name) => ("POST", "/goform/setOnu", Some(format!("onuId={}&onuName={}&onuOperation=rebootOp", quote(id), quote(name)))),
        Action::Delete(id) => ("POST", "/goform/deleteOnu", Some(format!("onuId={}", quote(id)))),
        Action::SaveConfig => ("GET", "/goform/saveConfiguration?savecfg=", None),
    };
    request(config, method, path, body.as_deref(), 200_000, "No se pudo confirmar la acción en la OLT. Actualiza y revisa antes de reintentar.").map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    pub fn page() -> String {
        let one = |id: &str, name: &str, mac: &str, st: &str, rx: &str, code: &str, gasp: &str| {
            format!("'{id}','{name}','{mac}','{st}','V1','6301','4','5','x','x','1192','45','3.3','12','2.1','{rx}','2026/01/01','2026/01/02','{code}','3600','2','{gasp}'")
        };
        let a = one("0/1:1", "casa", "a0b1.c2d3.e4f5", "Up", "-20.5", "1", "1");
        let b = one("0/1:2", "NA", "A0:B1:C2:D3:E4:F6", "Down", "--", "1", "0");
        let c = one("0/2:1", "NA", "A0:B1:C2:D3:E4:F7", "Up", "-28.1", "9", "0");
        format!("<script>\nvar onutable=new Array(\n{a},\n{b},\n{c});</script>")
    }
    #[test]
    fn lee_la_lista_de_onus() {
        let data = summarize(parse_onus(&page()));
        let o = &data["onus"];
        assert_eq!((s(&o[0], "mac"), s(&o[0], "name"), s(&o[0], "signal"), num(&o[0], "distance_m")), ("A0:B1:C2:D3:E4:F5", "casa", "good", 1640));
        assert_eq!((s(&o[1], "offline_reason"), s(&o[1], "signal"), &o[1]["rx_power"]), ("TIMEOUT", "offline", &Value::Null));
        assert_eq!((s(&o[2], "offline_reason"), s(&o[2], "signal"), num(&o[2], "pon")), ("Código 9", "bad", 2));
        assert_eq!(data["totals"], json!({"total": 3, "online": 2, "offline": 1, "weak": 0, "bad": 1}));
        assert_eq!(data["pons"][0]["rx_avg"], -20.5);
    }
    #[test]
    fn lee_tablas_y_sistema() {
        let html = "<table><tr><th>Id</th><th>MacAddress</th><th>Status</th><th>RxPower</th><th>Name</th></tr><tr><td>0/1:3</td><td>a0b1c2d3e4f5</td><td>Up</td><td>-21,3&nbsp;</td><td><input type=text value='Ana &amp; Co'></td></tr></table>";
        let o = &parse_onus(html)[0];
        assert_eq!((s(o, "id"), o["rx_power"].as_f64(), s(o, "name")), ("0/1:3", Some(-21.3), "Ana & Co"));
        let sys = parse_system("var sysInfo=new Array('OLT','x','y','HA7304','12');var rowName=new Array('Device Model','CPU Usage');");
        assert_eq!(sys, json!({"name": "OLT", "model": "HA7304", "cpu": "12%"}));
        assert_eq!(parse_system("<tr><td>Run Time:</td><td>3 dias</td></tr>"), json!({"uptime": "3 dias"}));
        let (onus, up) = parse_fdb("var olt_fdb=new Array('ONU_0/1:3','1','1','d','a0b1c2d3e4f5','NNI_0/1','1','1','d','00:11:22:33:44:55');");
        assert_eq!((onus["A0:B1:C2:D3:E4:F5"].as_str(), up["00:11:22:33:44:55"].as_str()), (Some("0/1:3"), Some("0/1")));
    }
    #[test]
    fn duraciones() {
        assert_eq!(duration_seconds("1w2d3h4m5s"), Some(788645));
        assert_eq!(duration_seconds("1H 38M 28S"), Some(5908));
        assert_eq!(duration_seconds("nada"), None);
    }
}
