//! Utilidades comunes: errores, JSON dinámico, redes IPv4, fechas y redondeo.
use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::{SystemTime, UNIX_EPOCH};

pub const TZ: Tz = chrono_tz::America::Santo_Domingo;

/// Error con mensaje para el operador y código HTTP. `internal` = fallo inesperado (nunca se muestra el detalle).
#[derive(Debug, Clone)]
pub struct Fail {
    pub msg: String,
    pub status: u16,
    pub internal: bool,
    /// Solo WhatsApp: no se sabe si el mensaje llegó a salir.
    pub unknown: bool,
}
pub type R<T> = Result<T, Fail>;

impl Fail {
    pub fn new(msg: impl Into<String>) -> Self {
        Self::st(400, msg)
    }
    pub fn st(status: u16, msg: impl Into<String>) -> Self {
        Fail { msg: msg.into(), status, internal: false, unknown: false }
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Fail { msg: msg.into(), status: 500, internal: true, unknown: false }
    }
}
impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}
impl From<rusqlite::Error> for Fail {
    fn from(e: rusqlite::Error) -> Self {
        Fail::internal(e.to_string())
    }
}
impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Fail::internal(e.to_string())
    }
}
impl From<serde_json::Error> for Fail {
    fn from(e: serde_json::Error) -> Self {
        Fail::internal(e.to_string())
    }
}
pub fn err<T>(msg: impl Into<String>) -> R<T> {
    Err(Fail::new(msg))
}
pub fn err_st<T>(status: u16, msg: impl Into<String>) -> R<T> {
    Err(Fail::st(status, msg))
}

/// Expresión regular compilada una sola vez.
#[macro_export]
macro_rules! re {
    ($p:expr) => {{
        static R: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        R.get_or_init(|| regex::Regex::new($p).unwrap())
    }};
}

pub use crate::re;

// ---------------------------------------------------------------- JSON
/// Texto de un campo, o "" si falta o no es texto.
pub fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
/// Cualquier valor como texto; nulo = "".
pub fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(t) => t.clone(),
        other => other.to_string(),
    }
}
/// Valor para mostrar en un mensaje (nulo = None, decimales siempre con punto).
pub fn show(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        other => text(other),
    }
}
pub fn is_true(v: &Value, k: &str) -> bool {
    match &v[k] {
        Value::Bool(b) => *b,
        Value::String(t) => t.eq_ignore_ascii_case("true"),
        _ => false,
    }
}
/// Vacío, cero, falso o nulo.
pub fn empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(t) => t.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}
/// Entero estricto (ni texto, ni booleano, ni decimal).
pub fn int(v: &Value) -> Option<i64> {
    v.as_i64()
}
/// Campo entero, o 0 si falta.
pub fn num(v: &Value, k: &str) -> i64 {
    v[k].as_i64().unwrap_or(0)
}
/// Entero escrito como número o como texto.
pub fn to_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or(n.as_f64().map(|f| f as i64)),
        Value::String(t) => t.trim().parse().ok(),
        _ => None,
    }
}
pub fn arr(v: &Value) -> &[Value] {
    v.as_array().map(|a| a.as_slice()).unwrap_or(&[])
}
pub fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(t) => t.trim().replace(',', ".").parse().ok(),
        _ => None,
    }
}
pub fn has_ctrl(t: &str, allowed: &str) -> bool {
    t.chars().any(|c| (c as u32) < 32 && !allowed.contains(c))
}
pub fn cut(t: &str, n: usize) -> String {
    t.chars().take(n).collect()
}
/// Codifica un texto para una dirección o un formulario.
pub fn quote(t: &str) -> String {
    t.bytes().map(|b| if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}
pub fn split_ws(t: &str) -> String {
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}
/// Une dos objetos; gana el segundo.
pub fn merge(a: &Value, b: &Value) -> Value {
    let mut out = a.clone();
    if let (Some(o), Some(n)) = (out.as_object_mut(), b.as_object()) {
        for (k, v) in n {
            o.insert(k.clone(), v.clone());
        }
    }
    out
}
pub fn pick(v: &Value, keys: &[&str]) -> Value {
    Value::Object(keys.iter().map(|k| (k.to_string(), v[*k].clone())).collect())
}

/// Huella SHA-256 de unos campos, idéntica a la de la versión en Python (claves ordenadas, texto ASCII escapado).
pub fn fingerprint(v: &Value, fields: &[&str]) -> String {
    let mut keys = fields.to_vec();
    keys.sort();
    let body: Vec<String> = keys
        .iter()
        .map(|k| {
            let val = match v.get(*k) {
                None => "\"\"".to_string(),
                Some(Value::String(t)) => ascii_json(t),
                Some(o) => o.to_string(),
            };
            format!("{}: {}", ascii_json(k), val)
        })
        .collect();
    sha256(format!("{{{}}}", body.join(", ")).as_bytes())
}
fn ascii_json(t: &str) -> String {
    let mut out = String::from("\"");
    for c in t.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                for u in c.encode_utf16(&mut [0; 2]) {
                    out.push_str(&format!("\\u{:04x}", u));
                }
            }
        }
    }
    out.push('"');
    out
}
pub fn sha256(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}
pub fn uuid4() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("sin números aleatorios del sistema");
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}
pub fn rid(t: &str) -> bool {
    re!(r"\A\*[0-9A-Fa-f]+\z").is_match(t)
}
pub fn full(re: &Regex, t: &str) -> bool {
    re.find(t).is_some_and(|m| m.start() == 0 && m.end() == t.len())
}

// ---------------------------------------------------------------- números
pub fn round_n(x: f64, n: usize) -> f64 {
    format!("{x:.n$}").parse().unwrap_or(x)
}
pub fn round0(x: f64) -> i64 {
    x.round_ties_even() as i64
}
/// Formato corto con 6 cifras significativas (30, 1.5, 0.512).
pub fn fmt_g(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    let sci = format!("{x:.5e}");
    let (mant, exp) = sci.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let trim = |t: &str| if t.contains('.') { t.trim_end_matches('0').trim_end_matches('.').to_string() } else { t.to_string() };
    if !(-4..6).contains(&exp) {
        return format!("{}e{}{:02}", trim(mant), if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    trim(&format!("{:.*}", (5 - exp).max(0) as usize, x))
}
/// 1234567.5 -> 1,234,567.50
pub fn fmt_money(cents: i64) -> String {
    let t = format!("{:.2}", cents as f64 / 100.0);
    let (whole, dec) = t.split_once('.').unwrap();
    let (sign, digits) = whole.strip_prefix('-').map_or(("", whole), |d| ("-", d));
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!("{sign}{out}.{dec}")
}

// ---------------------------------------------------------------- fechas
pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}
pub fn at_tz(t: f64) -> DateTime<Tz> {
    let secs = t.floor();
    TZ.from_utc_datetime(&DateTime::<Utc>::from_timestamp(secs as i64, ((t - secs) * 1e9) as u32).unwrap_or_default().naive_utc())
}
/// Hoy en Santo Domingo. RECORDNET_HOY=AAAA-MM-DD la fija en las pruebas.
pub fn today() -> NaiveDate {
    #[cfg(any(test, debug_assertions))]
    if let Some(d) = std::env::var("RECORDNET_HOY").ok().and_then(|v| date(&v)) {
        return d;
    }
    at_tz(now()).date_naive()
}
/// Instante de una fecha a cierta hora en Santo Domingo.
pub fn moment(d: NaiveDate, hour: u32, min: u32) -> f64 {
    TZ.from_local_datetime(&d.and_hms_opt(hour, min, 0).unwrap()).earliest().map(|x| x.timestamp() as f64).unwrap_or(0.0)
}
pub fn date(t: &str) -> Option<NaiveDate> {
    if !full(re!(r"\d{4}-\d{2}-\d{2}"), t) {
        return None;
    }
    NaiveDate::parse_from_str(t, "%Y-%m-%d").ok()
}
/// Día `day` del mes, o el último si el mes es más corto.
pub fn due_in(y: i32, m: u32, day: u32) -> NaiveDate {
    (1..=day.clamp(1, 31)).rev().find_map(|d| NaiveDate::from_ymd_opt(y, m, d)).unwrap()
}
pub fn shift_month(y: i32, m: u32, delta: i32) -> (i32, u32) {
    let n = y * 12 + m as i32 - 1 + delta;
    (n.div_euclid(12), n.rem_euclid(12) as u32 + 1)
}
pub fn next_month(d: NaiveDate) -> (i32, u32) {
    shift_month(d.year(), d.month(), 1)
}
pub fn local_time(t: f64, fmt: &str) -> String {
    chrono::Local.timestamp_opt(t.floor() as i64, 0).earliest().map(|d| d.format(fmt).to_string()).unwrap_or_default()
}

// ---------------------------------------------------------------- redes
pub fn ip4(t: &str) -> Option<Ipv4Addr> {
    t.parse().ok()
}
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Net {
    pub addr: u32,
    pub prefix: u32,
}
impl Net {
    /// Acepta 10.0.0.5, 10.0.0.5/24 y 10.0.0.5/255.255.255.0. Devuelve la IP escrita y su red.
    pub fn interface(t: &str) -> Option<(Ipv4Addr, Net)> {
        let (a, p) = t.split_once('/').unwrap_or((t, "32"));
        let ip = ip4(a)?;
        let prefix = if !p.is_empty() && p.len() <= 2 && p.bytes().all(|b| b.is_ascii_digit()) {
            p.parse().ok().filter(|n| *n <= 32)?
        } else {
            let mask = u32::from(ip4(p)?);
            let mask = if mask.leading_ones() == 0 && mask != 0 { !mask } else { mask };
            if mask.leading_ones() + mask.trailing_zeros().min(32) != 32 && mask != u32::MAX {
                return None;
            }
            mask.leading_ones()
        };
        let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
        Some((ip, Net { addr: u32::from(ip) & mask, prefix }))
    }
    pub fn parse(t: &str) -> Option<Net> {
        Net::interface(t).map(|x| x.1)
    }
    pub fn has(&self, ip: Ipv4Addr) -> bool {
        let mask = if self.prefix == 0 { 0 } else { u32::MAX << (32 - self.prefix) };
        u32::from(ip) & mask == self.addr
    }
}
impl std::fmt::Display for Net {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.addr), self.prefix)
    }
}
/// Red IPv4 o IPv6 en su forma canónica.
pub fn any_network(t: &str) -> Option<String> {
    if !t.contains(':') {
        return Net::parse(t).map(|n| n.to_string());
    }
    let (a, p) = t.split_once('/').unwrap_or((t, "128"));
    let ip: Ipv6Addr = a.parse().ok()?;
    let prefix: u32 = p.parse().ok().filter(|n| *n <= 128)?;
    let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
    Some(format!("{}/{}", Ipv6Addr::from(u128::from(ip) & mask), prefix))
}

// ---------------------------------------------------------------- hilos
/// Aplica `f` a cada elemento con varios hilos a la vez, conservando el orden.
pub fn parallel<T: Sync, O: Send>(items: &[T], workers: usize, f: impl Fn(&T) -> O + Sync) -> Vec<O> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut out: Vec<(usize, O)> = std::thread::scope(|sc| {
        let work = || {
            let mut mine = vec![];
            loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(x) = items.get(i) else { return mine };
                mine.push((i, f(x)));
            }
        };
        let threads: Vec<_> = (0..workers.min(items.len())).map(|_| sc.spawn(work)).collect();
        threads.into_iter().flat_map(|t| t.join().unwrap_or_default()).collect()
    });
    out.sort_by_key(|x| x.0);
    out.into_iter().map(|x| x.1).collect()
}
/// RECORDNET_PRISA acorta en las pruebas las esperas largas (20 s o más) a la décima parte.
fn wait(secs: f64) {
    let hurry = cfg!(debug_assertions) && secs >= 20.0 && std::env::var_os("RECORDNET_PRISA").is_some();
    std::thread::sleep(std::time::Duration::from_secs_f64(if hurry { secs / 10.0 } else { secs }));
}
/// Repite `f` para siempre en un hilo propio. `pause` recibe lo que tardó y dice cuántos segundos esperar.
/// Un fallo dentro de `f` no detiene el ciclo.
pub fn every(delay: f64, pause: impl Fn(f64) -> f64 + Send + 'static, f: impl Fn() + Send + 'static) {
    std::thread::spawn(move || {
        wait(delay);
        loop {
            let t = std::time::Instant::now();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&f));
            wait(pause(t.elapsed().as_secs_f64()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn huella_igual_a_python() {
        // hashlib.sha256(json.dumps({'a':'Peña – ñ\n','b':''},sort_keys=True).encode()).hexdigest()
        let v = json!({"a": "Peña – ñ\n"});
        assert_eq!(fingerprint(&v, &["b", "a"]), sha256(br#"{"a": "Pe\u00f1a \u2013 \u00f1\n", "b": ""}"#));
    }
    #[test]
    fn numeros() {
        assert_eq!(fmt_g(30.0), "30");
        assert_eq!(fmt_g(1.5), "1.5");
        assert_eq!(fmt_g(0.512), "0.512");
        assert_eq!(fmt_g(1000.0), "1000");
        assert_eq!(fmt_money(150000), "1,500.00");
        assert_eq!(fmt_money(99), "0.99");
        assert_eq!(fmt_money(123456789), "1,234,567.89");
        assert_eq!(round0(2.5), 2);
        assert_eq!(round_n(-14.925, 2), -14.93);
    }
    #[test]
    fn redes() {
        assert_eq!(Net::parse("192.168.50.1/24").unwrap().to_string(), "192.168.50.0/24");
        assert_eq!(Net::parse("10.0.0.0/255.255.0.0").unwrap().prefix, 16);
        assert_eq!(Net::parse("10.0.0.1").unwrap().prefix, 32);
        assert!(Net::parse("10.0.0.1/33").is_none() && Net::parse("10.0.0.256").is_none() && Net::parse("").is_none());
        assert!(Net::parse("0.0.0.0/0").unwrap().has(ip4("8.8.8.8").unwrap()));
        assert_eq!(any_network("fd00::1/64").unwrap(), "fd00::/64");
    }
    #[test]
    fn fechas() {
        assert_eq!(due_in(2027, 2, 30), date("2027-02-28").unwrap());
        assert_eq!(shift_month(2026, 1, -1), (2025, 12));
        assert_eq!(shift_month(2026, 12, 1), (2027, 1));
        assert_eq!(moment(date("2026-12-21").unwrap(), 6, 0), 1797847200.0);
        assert!(date("2026-2-3").is_none() && date("2026-02-30").is_none());
    }
}
