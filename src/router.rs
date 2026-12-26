//! Conexión HTTPS con la API REST de la RB: lectura con campos fijos y escritura con lista blanca.
use crate::http::{self, Call, NetError, Tls};
use crate::util::*;
use crate::{config, line_assign, queue_plans, rb_access, service_cuts, suspension_plan};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

/// Lo que los módulos necesitan de una RB. Las pruebas usan una RB falsa.
pub trait Rb: Send + Sync {
    fn host(&self) -> &str;
    fn port(&self) -> u16;
    fn write_enabled(&self) -> bool;
    fn get(&self, path: &str, fields: &[&str]) -> R<Vec<Value>>;
    fn mutate(&self, method: &str, path: &str, body: Option<&Value>) -> R<()>;
}

pub struct RouterConfig {
    pub host: String,
    pub port: u16,
    pub auth: String,
    pub ca: String,
    pub write_enabled: bool,
    tls: Tls,
}

fn check_address(ip: Ipv4Addr) -> R<Ipv4Addr> {
    let reserved = u32::from(ip) >> 28 == 0xF;
    if ip.is_loopback() || ip.is_link_local() || ip.is_multicast() || ip.is_unspecified() || reserved {
        return err("La dirección indicada no corresponde a una RB accesible.");
    }
    Ok(ip)
}
pub fn normalize_host(value: &str) -> R<String> {
    let host = value.trim().trim_end_matches('.').to_lowercase();
    if let Some(ip) = ip4(&host) {
        return check_address(ip).map(|i| i.to_string());
    }
    let label = re!(r"\A[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\z");
    if host.len() > 253 || !host.contains('.') || re!(r"\A[0-9.]+\z").is_match(&host) || !host.split('.').all(|l| label.is_match(l)) {
        return err("Introduce una IP o dominio válido, sin https://, puerto ni ruta.");
    }
    Ok(host)
}
/// Resuelve y valida el destino, para conectar justo a esa dirección.
fn resolve(host: &str) -> R<Ipv4Addr> {
    let host = normalize_host(host)?;
    if let Some(ip) = ip4(&host) {
        return Ok(ip);
    }
    let found = (host.as_str(), 0).to_socket_addrs().map_err(|_| Fail::st(502, "No se pudo resolver el dominio de la RB. Revisa el nombre y la conexión a internet."))?;
    let mut ips = vec![];
    for a in found {
        if let IpAddr::V4(ip) = a.ip() {
            ips.push(check_address(ip)?.to_string());
        }
    }
    ips.sort();
    ips.first().and_then(|t| ip4(t)).ok_or_else(|| Fail::st(502, "El dominio no tiene una dirección IPv4 disponible."))
}

pub fn router_config(body: &Value) -> R<RouterConfig> {
    let host = normalize_host(&text(&body["host"]))?;
    let port = match &body["port"] {
        Value::Null if body.get("port").is_none() => Some(443),
        Value::Number(n) => n.as_f64().map(|f| f as i64),
        Value::String(t) => t.trim().parse().ok(),
        _ => None,
    };
    let Some(port) = port else { return err("El puerto debe ser un número entre 1 y 65535.") };
    if !(1..=65535).contains(&port) {
        return err("El puerto debe estar entre 1 y 65535.");
    }
    let (user, password) = (s(body, "username"), s(body, "password"));
    if user.trim().is_empty() || password.is_empty() {
        return err("Falta el usuario o la contraseña de consulta de la RB.");
    }
    if user.chars().count() > 128 || password.chars().count() > 1024 || user.contains([':', '\n', '\r']) {
        return err("El formato de las credenciales no es válido.");
    }
    let ca = match &body["ca"] {
        Value::Null if body.get("ca").is_none() => "",
        Value::String(t) if t.chars().count() <= 32000 && !t.contains("PRIVATE KEY") => t,
        _ => return err("El certificado CA no es válido."),
    };
    let ca_file = config::data_dir().join("router-ca.crt");
    let extra = if !ca.trim().is_empty() {
        Some(ca.trim().as_bytes().to_vec())
    } else if config::is_router_host(&host) && ca_file.is_file() {
        Some(std::fs::read(ca_file)?)
    } else {
        None
    };
    let tls = http::tls_config(extra.as_deref()).ok_or_else(|| Fail::new("No se pudo leer el certificado CA. Usa un archivo PEM (.crt) con BEGIN CERTIFICATE."))?;
    let auth = STANDARD.encode(format!("{}:{}", user.trim(), password));
    Ok(RouterConfig { host, port: port as u16, auth, ca: ca.to_string(), write_enabled: body["write_enabled"] == json!(true), tls })
}

/// RouterOS puede conservar textos antiguos de Windows en nombres y comentarios. Devuelve (datos, ¿era antiguo?).
pub fn decode_json(raw: &[u8]) -> Result<(Value, bool), serde_json::Error> {
    let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    match std::str::from_utf8(raw) {
        Ok(t) => Ok((serde_json::from_str(t)?, false)),
        Err(_) => {
            const HIGH: [u32; 32] = [
                0x20AC, 0, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0, 0x017D, 0, 0, 0x2018, 0x2019, 0x201C, 0x201D,
                0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0, 0x017E, 0x0178,
            ];
            // cp1252; si algún byte no existe en esa tabla, todo se lee como latin-1.
            let cp1252 = raw.iter().all(|b| !(0x80..0xA0).contains(b) || HIGH[(*b - 0x80) as usize] != 0);
            let t: String = raw
                .iter()
                .map(|b| if cp1252 && (0x80..0xA0).contains(b) { char::from_u32(HIGH[(*b - 0x80) as usize]).unwrap() } else { *b as char })
                .collect();
            Ok((serde_json::from_str(&t)?, true))
        }
    }
}
impl RouterConfig {
    fn call(&self, method: &str, path: &str, body: Option<&[u8]>, limit: usize) -> R<Result<(u16, Vec<u8>), NetError>> {
        let addr = SocketAddr::new(IpAddr::V4(resolve(&self.host)?), self.port);
        let auth = format!("Basic {}", self.auth);
        let mut headers = vec![("Authorization", auth.as_str()), ("Accept", "application/json")];
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let call = Call { method, host: &self.host, addr, path, headers: &headers, body, timeout: Duration::from_secs(12), limit };
        Ok(http::call(&call, Some(&self.tls)))
    }
}
impl Rb for RouterConfig {
    fn host(&self) -> &str {
        &self.host
    }
    fn port(&self) -> u16 {
        self.port
    }
    fn write_enabled(&self) -> bool {
        self.write_enabled
    }
    fn get(&self, path: &str, fields: &[&str]) -> R<Vec<Value>> {
        let (code, raw) = match self.call("GET", &format!("/rest/{path}?.proplist={}", quote(&fields.join(","))), None, 8_000_001)? {
            Ok(x) => x,
            Err(NetError::Certificate) => return err_st(502, "No se pudo verificar el certificado HTTPS. Importa la CA de la RB y comprueba que el certificado incluya el dominio o la IP de consulta en subject-alt-name."),
            Err(NetError::Connect) => return err_st(502, "No se pudo conectar por HTTPS. Revisa la IP, puerto, www-ssl, firewall y acceso desde el servidor."),
            Err(NetError::Response) => return err_st(502, "La conexión HTTPS agotó el tiempo o fue interrumpida. Revisa conectividad y puerto."),
        };
        match code {
            200..=299 => {}
            401 | 403 => return err_st(502, format!("La RB rechazó el acceso HTTP {code} en {path}. Revisa usuario, contraseña y permisos read,api,rest-api.")),
            404 => return err_st(502, "REST no está disponible en ese puerto. Revisa www-ssl y RouterOS 7."),
            _ => return err_st(502, format!("La RB respondió HTTP {code}. Revisa el servicio REST.")),
        }
        if raw.len() > 8_000_000 {
            return err_st(502, "La respuesta de la RB es demasiado grande.");
        }
        let (data, _) = decode_json(&raw).map_err(|e| Fail::st(502, format!("JSON no válido en {path}, línea {}, columna {}.", e.line(), e.column())))?;
        let rows = match data {
            Value::Object(o) => vec![Value::Object(o)],
            Value::Array(a) if a.iter().all(|x| x.is_object()) => a,
            _ => return err_st(502, "La RB devolvió un formato inesperado."),
        };
        // Segundo filtro: aunque la RB ignore .proplist, nunca sale una contraseña.
        Ok(rows
            .into_iter()
            .map(|r| Value::Object(fields.iter().filter_map(|k| r.get(*k).map(|v| (k.to_string(), v.clone()))).collect::<Map<_, _>>()))
            .collect())
    }
    fn mutate(&self, method: &str, path: &str, body: Option<&Value>) -> R<()> {
        if !allowed_write(method, path, body) && !rb_access::allowed_write(method, path, body) {
            return err_st(403, "Operación de escritura no permitida.");
        }
        if !self.write_enabled {
            return err_st(403, "Habilita la gestión PPPoE al conectar.");
        }
        let raw = body.map(|b| b.to_string().into_bytes());
        // La respuesta puede traer la contraseña de la cuenta: no se interpreta, ni se guarda, ni se reenvía.
        match self.call(method, &format!("/rest/{path}"), raw.as_deref(), 1_000_001)? {
            Ok((200..=299, _)) => Ok(()),
            Ok((401 | 403, _)) => err_st(403, "La RB rechazó la operación. Revisa los permisos read,write,api,rest-api del usuario de gestión."),
            Ok((code, _)) => err_st(502, format!("La RB rechazó la operación (HTTP {code}). Actualiza la ficha y revisa los campos.")),
            Err(_) => err_st(502, "No se pudo confirmar la operación. Puede haberse aplicado en la RB: actualiza los datos antes de reintentar."),
        }
    }
}

/// ¿El cuerpo tiene exactamente estas claves?
pub fn keys_are(b: &Value, keys: &[&str]) -> bool {
    b.as_object().is_some_and(|o| o.len() == keys.len() && keys.iter().all(|k| o.contains_key(*k)))
}
pub fn keys_within(b: &Value, keys: &[&str]) -> bool {
    b.as_object().is_some_and(|o| o.keys().all(|k| keys.contains(&k.as_str())))
}
/// `base/*1A` con un identificador válido.
pub fn id_path(path: &str, base: &str) -> bool {
    path.strip_prefix(base).and_then(|p| p.strip_prefix('/')).is_some_and(rid)
}
/// IP de cliente con /32 en una de las redes de clientes.
fn client_target(v: &Value) -> bool {
    v.as_str().and_then(|t| t.strip_suffix("/32")).is_some_and(|ip| full(re!(r"[0-9.]{7,15}"), ip) && crate::devices::reachable_target(ip))
}
/// Únicas escrituras que RecordNet puede pedir a la RB (más las de `rb_access`).
fn allowed_write(method: &str, path: &str, body: Option<&Value>) -> bool {
    let nothing = Value::Null;
    let b = body.unwrap_or(&nothing);
    match method {
        "POST" => path == "system/reboot" && b.as_object().is_some_and(|o| o.is_empty()),
        "DELETE" => ["ip/firewall/connection", "ppp/secret", "ppp/active", "ip/firewall/address-list"].iter().any(|p| id_path(path, p)),
        "PATCH" if id_path(path, "ppp/secret") => true,
        "PATCH" if id_path(path, "queue/simple") => {
            keys_are(b, &["max-limit"])
                || keys_are(b, &["name", "max-limit"]) && full(re!(r"[\w.@-]{1,64}"), s(b, "name"))
                || keys_are(b, &["target", "max-limit"]) && client_target(&b["target"])
        }
        "PUT" => match path {
            "ppp/secret" => true,
            "ppp/profile" => {
                keys_are(b, &["copy-from", "name", "address-list", "use-ipv6"])
                    && s(b, "address-list") == suspension_plan::LIST
                    && s(b, "use-ipv6") == "no"
                    && s(b, "name").starts_with(suspension_plan::PREFIX)
                    || s(b, "name") == queue_plans::PLAN_PROFILE && b.as_object().is_some_and(|o| o.keys().all(|k| k == "name" || queue_plans::PROFILE_COPY.contains(&k.as_str())))
            }
            "queue/simple" => {
                keys_within(b, &["name", "target", "max-limit", "comment", "queue"])
                    && ["name", "target", "max-limit", "comment"].iter().all(|k| b.get(*k).is_some())
                    && b.get("queue").is_none_or(|q| q == queue_plans::QUEUE_TYPE)
                    && s(b, "comment") == queue_plans::QUEUE_COMMENT
                    && client_target(&b["target"])
            }
            "ip/firewall/address-list" => {
                keys_are(b, &["list", "address", "comment"])
                    && full(re!(r"[\w.\-]{1,64}"), s(b, "list"))
                    && (s(b, "comment").starts_with(line_assign::COMMENT) || s(b, "list") == service_cuts::LIST && s(b, "comment").starts_with(service_cuts::COMMENT))
                    && crate::devices::reachable_target(s(b, "address"))
            }
            _ => false,
        },
        _ => false,
    }
}

/// RB falsa para las pruebas: tablas en memoria y registro de escrituras.
#[cfg(test)]
pub mod fake {
    use super::*;
    use parking_lot::Mutex;
    #[derive(Default)]
    pub struct FakeRb {
        pub tables: Mutex<std::collections::HashMap<String, Vec<Value>>>,
        pub writes: Mutex<Vec<(String, String, Value)>>,
        pub read_only: bool,
        /// Falla a partir de esta cantidad de escrituras.
        pub fail_after: Option<usize>,
    }
    impl FakeRb {
        pub fn with(self, path: &str, rows: Value) -> Self {
            self.tables.lock().insert(path.into(), arr(&rows).to_vec());
            self
        }
        pub fn log(&self) -> Vec<(String, String, Value)> {
            self.writes.lock().clone()
        }
    }
    impl Rb for FakeRb {
        fn host(&self) -> &str {
            "router.example"
        }
        fn port(&self) -> u16 {
            443
        }
        fn write_enabled(&self) -> bool {
            !self.read_only
        }
        fn get(&self, path: &str, _: &[&str]) -> R<Vec<Value>> {
            Ok(self.tables.lock().get(path).cloned().unwrap_or_default())
        }
        fn mutate(&self, method: &str, path: &str, body: Option<&Value>) -> R<()> {
            assert!(allowed_write(method, path, body) || rb_access::allowed_write(method, path, body), "escritura fuera de la lista blanca: {method} {path} {body:?}");
            if self.fail_after.is_some_and(|n| self.writes.lock().len() >= n) {
                return err_st(502, "sin respuesta");
            }
            let body = body.cloned().unwrap_or(Value::Null);
            let mut tables = self.tables.lock();
            if let Some((base, id)) = path.rsplit_once('/').filter(|x| x.1.starts_with('*')) {
                let rows = tables.entry(base.into()).or_default();
                if method == "DELETE" {
                    rows.retain(|r| s(r, ".id") != id);
                } else if let Some(r) = rows.iter_mut().find(|r| s(r, ".id") == id) {
                    *r = merge(r, &body);
                }
            } else {
                let rows = tables.entry(path.into()).or_default();
                let id = format!("*F{:X}", rows.len());
                rows.push(merge(&json!({ ".id": id }), &body));
            }
            self.writes.lock().push((method.into(), path.into(), body));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hosts() {
        assert_eq!(normalize_host("TU-ROUTER.SN.MYNETNAME.NET.").unwrap(), "tu-router.sn.mynetname.net");
        for h in ["https://router.example", "router.example:443", "user@router.example", "router.example/path", "999.999.999.999", "localhost", "127.0.0.1", "169.254.169.254", "224.0.0.1", "0.0.0.0"] {
            assert!(normalize_host(h).is_err(), "{h}");
        }
    }
    #[test]
    fn textos_antiguos_de_windows() {
        let want = json!([{"name": "José", "comment": "Peña – conexión"}]);
        let t = want.to_string();
        assert_eq!(decode_json(t.as_bytes()).unwrap(), (want.clone(), false));
        assert_eq!(decode_json(&[b"\xef\xbb\xbf", t.as_bytes()].concat()).unwrap(), (want.clone(), false));
        let old: Vec<u8> = t.chars().map(|c| if c == '–' { 0x96 } else { c as u32 as u8 }).collect();
        assert_eq!(decode_json(&old).unwrap(), (want, true));
        assert!(decode_json(b"<html>").is_err());
    }
    #[test]
    fn lista_blanca_de_escrituras() {
        let ok = |m, p, b: Value| allowed_write(m, p, if b.is_null() { None } else { Some(&b) });
        assert!(ok("POST", "system/reboot", json!({})));
        assert!(ok("PATCH", "queue/simple/*1A", json!({"max-limit": "1/1"})));
        assert!(ok("PATCH", "queue/simple/*1A", json!({"target": "192.168.50.9/32", "max-limit": "1/1"})));
        assert!(ok("PUT", "ip/firewall/address-list", json!({"list": "morosos", "address": "192.168.50.9", "comment": "RecordNet corte: ana"})));
        assert!(ok("PUT", "ppp/profile", json!({"name": "RecordNet-planes", "dns-server": "1.1.1.1"})));
        for (m, p, b) in [
            ("POST", "system/reset-configuration", json!({})),
            ("POST", "system/reboot", Value::Null),
            ("PATCH", "queue/simple/*1A", json!({"target": "8.8.8.8/32", "max-limit": "1/1"})),
            ("PATCH", "queue/simple/*1A", json!({"max-limit": "1/1", "disabled": "yes"})),
            ("PATCH", "queue/simple/1", json!({"max-limit": "1/1"})),
            ("DELETE", "queue/simple/*1", Value::Null),
            ("DELETE", "ppp/secret/*1/../x", Value::Null),
            ("PUT", "ip/firewall/address-list", json!({"list": "otra", "address": "192.168.50.9", "comment": "RecordNet corte: ana"})),
            ("PUT", "ip/firewall/address-list", json!({"list": "morosos", "address": "10.8.0.3", "comment": "RecordNet corte: ana"})),
            ("PUT", "ppp/profile", json!({"name": "RecordNet-planes", "rate-limit": "1/1"})),
            ("PUT", "ip/firewall/filter", json!({"chain": "forward"})),
        ] {
            assert!(!ok(m, p, b.clone()), "{m} {p} {b}");
        }
    }
}
