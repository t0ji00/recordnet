//! Envío de plantillas por la API de WhatsApp de Meta. El token solo vive en la memoria del proceso.
use crate::http::{self, Call};
use crate::message_templates as mt;
use crate::util::*;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::net::ToSocketAddrs;
use std::time::Duration;

static TOKEN: Mutex<Option<String>> = Mutex::new(None);

pub fn ready() -> bool {
    TOKEN.lock().is_some()
}
pub fn configure(token: &Value) -> R<()> {
    let Some(t) = token.as_str().filter(|t| (20..=8192).contains(&t.chars().count()) && !t.contains(['\n', '\r'])) else { return err("El token de Meta no tiene un formato válido.") };
    *TOKEN.lock() = Some(t.to_string());
    Ok(())
}
/// Número solo con dígitos y código de país. A los dominicanos (809/829/849) se les pone el 1.
pub fn phone(value: &str) -> R<String> {
    let mut d: String = value.chars().filter(|c| !c.is_whitespace() && !"()+.-".contains(*c)).collect();
    if full(re!(r"(?:809|829|849)[0-9]{7}"), &d) {
        d.insert(0, '1');
    }
    if !full(re!(r"[1-9][0-9]{7,14}"), &d) {
        return err("El teléfono debe incluir código de país, por ejemplo +1 809 555 0123.");
    }
    Ok(d)
}
fn template_payload(job: &Value, settings: &Value) -> R<Value> {
    let all = mt::migrate(&settings["templates"]);
    let Some(tpl) = all.get(s(job, "kind")) else { return err("No hay plantilla para este tipo de mensaje.") };
    let name = s(tpl, "meta_name");
    if !mt::valid_name(name) {
        return err("Nombre de plantilla de Meta no válido.");
    }
    let company = Some(s(settings, "company_name")).filter(|c| !c.is_empty()).unwrap_or("RecordNet");
    let params: Vec<Value> = mt::parameters(s(tpl, "body"), &mt::values(job, company)).into_iter().map(|v| json!({"type": "text", "text": v})).collect();
    let mut body = json!({"name": name, "language": {"code": settings["language"]}});
    if !params.is_empty() {
        body["components"] = json!([{"type": "body", "parameters": params}]);
    }
    Ok(json!({"messaging_product": "whatsapp", "to": phone(s(job, "phone"))?, "type": "template", "template": body}))
}
/// Envía el mensaje y devuelve su identificador en Meta.
pub fn send(job: &Value, settings: &Value) -> R<String> {
    let Some(token) = TOKEN.lock().clone() else { return err("Configura el token de WhatsApp Business en esta sesión.") };
    let (number, version) = (s(settings, "phone_number_id"), s(settings, "api_version"));
    if !full(re!(r"[0-9]{5,30}"), number) || !full(re!(r"v[0-9]{1,3}\.0"), version) {
        return err("Revisa el ID del número y la versión de la API de Meta.");
    }
    let payload = template_payload(job, settings)?.to_string();
    let unsure = |msg: &str| Fail { unknown: true, ..Fail::new(msg) };
    let lost = || unsure("No se pudo confirmar el envío con Meta. Revisa antes de reintentar para evitar duplicados.");
    let host = "graph.facebook.com";
    let addr = (host, 443).to_socket_addrs().ok().and_then(|mut a| a.next()).ok_or_else(lost)?;
    let auth = format!("Bearer {token}");
    let call = Call {
        method: "POST",
        host,
        addr,
        path: &format!("/{version}/{number}/messages"),
        headers: &[("Authorization", &auth), ("Content-Type", "application/json")],
        body: Some(payload.as_bytes()),
        timeout: Duration::from_secs(15),
        limit: 100_001,
    };
    let tls = http::tls_config(None).ok_or_else(lost)?;
    let (status, raw) = http::call(&call, Some(&tls)).map_err(|_| lost())?;
    if !(200..300).contains(&status) {
        let msg = format!("Meta rechazó el envío (HTTP {status}). Revisa el token, el número y la aprobación de la plantilla.");
        return Err(Fail { unknown: status >= 500, ..Fail::new(msg) });
    }
    let data: Value = serde_json::from_slice(&raw).map_err(|_| lost())?;
    match data["messages"][0]["id"].as_str() {
        Some(id) if !id.is_empty() => Ok(id.to_string()),
        _ => Err(unsure("Meta no confirmó el envío. Revisa el mensaje antes de reintentar.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn telefonos() {
        assert_eq!(phone("809-555-0123").unwrap(), "18095550123");
        assert_eq!(phone("+1 (829) 555.0123").unwrap(), "18295550123");
        assert!(phone("").is_err() && phone("555-0123").is_err() && phone("hola").is_err());
    }
    #[test]
    fn cuerpo_de_plantilla() {
        let settings = json!({"templates": {"reminder": {"body": "Hola {cliente}, paga {monto} ya."}}, "language": "es", "company_name": "X"});
        let p = template_payload(&json!({"kind": "reminder", "username": "ana", "amount_cents": 100, "currency": "DOP", "phone": "8095550123"}), &settings).unwrap();
        assert_eq!(p["to"], "18095550123");
        assert_eq!(p["template"]["name"], "recordnet_recordatorio_pago");
        assert_eq!(p["template"]["components"][0]["parameters"], json!([{"type": "text", "text": "ana"}, {"type": "text", "text": "DOP 1.00"}]));
        assert!(template_payload(&json!({"kind": "otro"}), &settings).is_err());
    }
}
