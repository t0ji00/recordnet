//! Carpeta de trabajo y datos propios de tu red.
//!
//! Lo que identifica a tu red no va en el código: se lee de `.local/red.json` (opcional, ver README):
//! `hosts_rb` (direcciones de tu RB que usan la CA local), `endpoint_vpn` (IP pública:puerto de WireGuard),
//! `cuentas_aviso` (cuentas de banco iniciales) y `logos` ({"BHD": "data:image/jpeg;base64,..."}).
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::OnceLock;

/// Carpeta con `local/` (la interfaz) y `.local/` (datos): RECORDNET_ROOT, la del programa o la actual.
pub fn root() -> &'static PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        if let Some(p) = std::env::var_os("RECORDNET_ROOT") {
            return PathBuf::from(p);
        }
        let here = std::env::current_dir().unwrap_or_default();
        std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|p| p.to_path_buf()))
            .filter(|p| p.join("local").join("index.html").is_file())
            .unwrap_or(here)
    })
}
pub fn data_dir() -> PathBuf {
    root().join(".local")
}

fn red() -> &'static Value {
    static RED: OnceLock<Value> = OnceLock::new();
    RED.get_or_init(|| match std::fs::read_to_string(data_dir().join("red.json")) {
        Ok(t) => serde_json::from_str(t.trim_start_matches('\u{feff}')).unwrap_or_else(|e| {
            eprintln!("AVISO: .local/red.json no es un JSON válido ({e}); se usan los valores de ejemplo.");
            json!({})
        }),
        Err(_) => json!({}),
    })
}
/// Direcciones de la RB que se validan con la CA guardada en .local/router-ca.crt.
pub fn is_router_host(host: &str) -> bool {
    match red()["hosts_rb"].as_array() {
        Some(list) => list.iter().any(|h| h.as_str() == Some(host)),
        None => ["tu-router.sn.mynetname.net", "203.0.113.10", "10.8.0.1"].contains(&host),
    }
}
pub fn vpn_endpoint() -> &'static str {
    red()["endpoint_vpn"].as_str().unwrap_or("203.0.113.10:13231")
}
pub fn default_accounts() -> Value {
    match &red()["cuentas_aviso"] {
        v @ Value::Array(_) => v.clone(),
        _ => json!([{"bank": "BHD", "number": "0000000001"}, {"bank": "BANRESERVAS", "number": "0000000002"}, {"bank": "POPULAR", "number": "0000000003"}]),
    }
}
/// Logo del banco como data URI ("" si no hay; la página muestra entonces sus iniciales).
pub fn bank_logo(key: &str) -> &'static str {
    red()["logos"][key].as_str().unwrap_or("")
}
