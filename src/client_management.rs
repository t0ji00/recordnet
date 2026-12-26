//! Alta, edición, borrado y desconexión de cuentas PPPoE, con validación.
use crate::client_usage;
use crate::router::Rb;
use crate::util::*;
use serde_json::Value;

pub const SECRET_FIELDS: [&str; 12] =
    [".id", "name", "profile", "service", "disabled", "comment", "local-address", "remote-address", "caller-id", "routes", "limit-bytes-in", "limit-bytes-out"];

/// Huella de la cuenta: detecta si cambió desde que se abrió su ficha.
pub fn version(record: &Value) -> String {
    fingerprint(record, &SECRET_FIELDS)
}
fn pppoe(r: &Value) -> bool {
    matches!(r.get("service").and_then(|v| v.as_str()).unwrap_or("any"), "pppoe" | "any")
}
fn valid_route(route: &str) -> bool {
    let p: Vec<&str> = route.split_whitespace().collect();
    (1..=3).contains(&p.len())
        && Net::parse(p[0]).is_some()
        && p.get(1).is_none_or(|g| ip4(g).is_some())
        && p.get(2).is_none_or(|m| m.bytes().all(|b| b.is_ascii_digit()) && m.parse::<u32>().is_ok_and(|n| n <= 255))
}
pub fn validate_fields(fields: &Value, creating: bool) -> R<()> {
    let Some(map) = fields.as_object().filter(|m| !m.is_empty() && m.keys().all(|k| k == "password" || k != ".id" && SECRET_FIELDS.contains(&k.as_str()))) else {
        return err("Campos de cliente no permitidos o vacíos.");
    };
    for (key, value) in map {
        let key = key.as_str();
        let Some(v) = value.as_str().filter(|v| !has_ctrl(v, "\n\t")) else { return err("El formato de los campos no es válido.") };
        if v.chars().count() > if matches!(key, "comment" | "routes") { 2000 } else { 256 } {
            return err("Un campo supera la longitud permitida.");
        }
        match key {
            "name" | "profile" if v.trim().is_empty() || v.contains(['\n', '\t']) => return err("Usuario y perfil son obligatorios y deben ocupar una línea."),
            "password" if v.is_empty() => return err("La contraseña nueva no puede estar vacía."),
            "service" if !matches!(v, "pppoe" | "any") => return err("Solo se administran cuentas PPPoE."),
            "disabled" if !matches!(v, "true" | "false") => return err("Estado de cuenta no válido."),
            "local-address" | "remote-address" if !v.is_empty() && ip4(v).is_none() => return err("Las direcciones del cliente deben ser IPv4 válidas; déjalas vacías para heredar el perfil."),
            "limit-bytes-in" | "limit-bytes-out" if !v.bytes().all(|b| b.is_ascii_digit()) || v.parse::<i64>().is_err() => return err("Los límites de bytes deben ser enteros positivos o cero."),
            "routes" if !v.is_empty() && !v.split(',').all(valid_route) => return err("Ruta no válida. Usa red/prefijo gateway métrica, separadas por comas."),
            _ => {}
        }
    }
    if creating && (["name", "profile", "password"].iter().any(|k| s(fields, k).is_empty()) || s(fields, "service") != "pppoe") {
        return err("Para crear un cliente indica usuario, contraseña, perfil y servicio PPPoE.");
    }
    Ok(())
}

pub fn perform(rb: &dyn Rb, action: &str, body: &Value) -> R<String> {
    if !["create", "update", "delete", "disconnect"].contains(&action) {
        return err_st(404, "Acción no disponible.");
    }
    if !rb.write_enabled() {
        return err_st(403, "La conexión es de solo lectura. Reconecta con gestión PPPoE habilitada y un usuario autorizado para escribir.");
    }
    let records = rb.get("ppp/secret", &SECRET_FIELDS)?;
    let mut current = None;
    if action != "create" {
        let id = s(body, "id");
        if !rid(id) {
            return err("Identificador de cuenta no válido.");
        }
        let Some(c) = records.iter().find(|r| s(r, ".id") == id).filter(|r| pppoe(r)) else { return err_st(409, "La cuenta PPPoE ya no existe o es externa.") };
        if s(body, "version") != version(c) {
            return err_st(409, "La cuenta cambió desde la última consulta. Actualiza y vuelve a abrir su ficha.");
        }
        current = Some(c);
    }
    let Some(current) = current else {
        save(rb, body, &records, None)?;
        return Ok("Cliente creado en la RB.".into());
    };
    if action == "update" {
        save(rb, body, &records, Some(current))?;
        return Ok("Cambios guardados en la RB. Las sesiones activas pueden requerir reconexión para aplicar el nuevo perfil.".into());
    }
    let name = s(current, "name");
    if body["confirm"].as_str() != Some(name) {
        return err("Escribe el nombre exacto del usuario para confirmar.");
    }
    if action == "delete" {
        rb.mutate("DELETE", &format!("ppp/secret/{}", s(current, ".id")), None)?;
        return Ok("Cuenta eliminada. Las sesiones que ya estaban conectadas pueden seguir activas hasta desconectarse.".into());
    }
    let mut count = 0;
    for session in rb.get("ppp/active", &[".id", "name", "service"])? {
        let sid = s(&session, ".id");
        if s(&session, "name") == name && s(&session, "service") == "pppoe" && rid(sid) {
            client_usage::note_action(name, "disconnect");
            rb.mutate("DELETE", &format!("ppp/active/{sid}"), None)
                .map_err(|_| Fail::st(502, "No se completó la desconexión de todas las sesiones. Actualiza antes de reintentar; algunas pueden haberse cerrado."))?;
            count += 1;
        }
    }
    Ok(format!("{count} sesiones desconectadas. El equipo puede reconectarse si la cuenta está habilitada."))
}
fn save(rb: &dyn Rb, body: &Value, records: &[Value], current: Option<&Value>) -> R<()> {
    let fields = &body["fields"];
    validate_fields(fields, current.is_none())?;
    let name = fields["name"].as_str().or(current.map(|c| s(c, "name"))).unwrap_or("");
    if records.iter().any(|r| s(r, "name") == name && current.is_none_or(|c| s(r, ".id") != s(c, ".id"))) {
        return err_st(409, "Ya existe un usuario con ese nombre.");
    }
    if let Some(p) = fields["profile"].as_str() {
        if !rb.get("ppp/profile", &["name"])?.iter().any(|x| s(x, "name") == p) {
            return err_st(409, "El perfil seleccionado ya no existe. Actualiza la lista.");
        }
    }
    match current {
        None => rb.mutate("PUT", "ppp/secret", Some(fields)),
        Some(c) => rb.mutate("PATCH", &format!("ppp/secret/{}", s(c, ".id")), Some(fields)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    use serde_json::json;

    fn rb() -> FakeRb {
        FakeRb::default()
            .with("ppp/secret", json!([{".id": "*1", "name": "ana", "profile": "25M", "service": "pppoe", "disabled": "false"}]))
            .with("ppp/profile", json!([{"name": "25M"}, {"name": "50M"}]))
            .with("ppp/active", json!([{".id": "*A", "name": "ana", "service": "pppoe"}, {".id": "*B", "name": "otro", "service": "pppoe"}]))
    }
    fn body(rb: &FakeRb, extra: Value) -> Value {
        merge(&json!({"id": "*1", "version": version(&rb.get("ppp/secret", &[]).unwrap()[0])}), &extra)
    }
    #[test]
    fn rechaza_antes_de_escribir() {
        let r = rb();
        let b = body(&r, json!({}));
        for (action, extra) in [
            ("update", json!({"version": "vieja", "fields": {"profile": "50M"}})),
            ("update", json!({"fields": {"profile": "no-existe"}})),
            ("delete", json!({"id": "active:ana"})),
            ("delete", json!({"confirm": "otra"})),
            ("delete", json!({})),
            ("create", json!({"fields": {"name": "ana", "profile": "25M", "service": "pppoe", "password": "x"}})),
            ("run", json!({})),
        ] {
            assert!(perform(&r, action, &merge(&b, &extra)).is_err(), "{action} {extra}");
        }
        assert!(perform(&FakeRb { read_only: true, ..rb() }, "update", &merge(&b, &json!({"fields": {"profile": "50M"}}))).is_err());
        assert!(r.log().is_empty());
        for f in [json!({"policy": "write"}), json!({"remote-address": "no"}), json!({"service": "l2tp"}), json!({"disabled": "yes"}), json!({"limit-bytes-in": "-1"}), json!({"routes": "basura"}), json!({}), json!({".id": "*2"})] {
            assert!(validate_fields(&f, false).is_err(), "{f}");
        }
        assert!(validate_fields(&json!({"routes": "10.0.0.0/24 192.168.50.1 1, 10.1.0.0/16", "limit-bytes-in": "0"}), false).is_ok());
    }
    #[test]
    fn cambia_crea_desconecta_y_borra() {
        let _db = crate::store::test_db();
        let r = rb();
        perform(&r, "update", &body(&r, json!({"fields": {"profile": "50M"}}))).unwrap();
        perform(&r, "create", &json!({"fields": {"name": "nueva", "profile": "25M", "service": "pppoe", "password": "x"}})).unwrap();
        perform(&r, "disconnect", &body(&r, json!({"confirm": "ana"}))).unwrap();
        perform(&r, "delete", &body(&r, json!({"confirm": "ana"}))).unwrap();
        let log: Vec<_> = r.log().into_iter().map(|w| format!("{} {}", w.0, w.1)).collect();
        assert_eq!(log, ["PATCH ppp/secret/*1", "PUT ppp/secret", "DELETE ppp/active/*A", "DELETE ppp/secret/*1"]);
    }
}
