//! Teléfono, dirección y ubicación de cada cliente, y su última conexión conocida. Se guardan aquí, no en la RB.
use crate::store;
use crate::util::*;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::HashMap;

fn by_client(rows: Vec<Value>) -> HashMap<String, Value> {
    rows.into_iter().map(|r| (s(&r, "client_id").to_string(), r)).collect()
}
pub fn enrich(snapshot: &mut Value) -> R<()> {
    let host = s(snapshot, "host").to_string();
    let rows = by_client(store::read(|c| store::rows(c, "SELECT * FROM client_contacts WHERE host=?", [&host]))?);
    for c in snapshot["clients"].as_array_mut().into_iter().flatten() {
        let row = rows.get(s(c, "id"));
        c["contact"] = row.map_or(json!({"phone": "", "address": "", "revision": 0}), |r| pick(r, &["phone", "address", "revision"]));
        c["location"] = row.filter(|r| !r["lat"].is_null() && !r["lng"].is_null()).map_or(Value::Null, |r| pick(r, &["lat", "lng"]));
    }
    Ok(())
}
/// Añade `last_connection` y guarda la de los clientes conectados.
pub fn enrich_history(snapshot: &mut Value) -> R<()> {
    let (host, at) = (s(snapshot, "host").to_string(), snapshot["updated_at"].clone());
    store::write(|con| {
        let rows = by_client(store::rows(con, "SELECT * FROM client_session_history WHERE host=?", [&host])?);
        let mut save = con.prepare("INSERT INTO client_session_history VALUES(?,?,?,?) ON CONFLICT(host,client_id) DO UPDATE SET username=excluded.username,payload=excluded.payload")?;
        for c in snapshot["clients"].as_array_mut().into_iter().flatten() {
            if s(c, "source") != "PPP Secrets" {
                continue;
            }
            let mut last = match rows.get(s(c, "id")).filter(|r| r["username"] == c["username"]) {
                Some(r) => serde_json::from_str(s(r, "payload"))?,
                None => Value::Null,
            };
            if is_true(c, "online") {
                last = pick(c, &["address", "caller_id", "uptime", "rx_bytes", "tx_bytes"]);
                last["observed_at"] = at.clone();
                save.execute(params![host, s(c, "id"), s(c, "username"), last.to_string()])?;
            }
            c["last_connection"] = last;
        }
        Ok(())
    })
}

/// Guarda o quita la ubicación sin tocar teléfono, dirección ni la revisión del contacto.
pub fn set_location(host: &str, client_id: &str, body: &Value) -> R<Value> {
    let spot = if body["clear"] == json!(true) {
        None
    } else {
        let num = |k: &str| match &body[k] {
            Value::String(t) => t.trim().parse::<f64>().ok(),
            v => v.as_f64(),
        };
        let (Some(lat), Some(lng)) = (num("lat"), num("lng")) else { return err("Las coordenadas deben ser números, por ejemplo 18.48611, -69.93121.") };
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lng) {
            return err("Coordenadas fuera de rango: la latitud va de -90 a 90 y la longitud de -180 a 180.");
        }
        Some((round_n(lat, 6), round_n(lng, 6)))
    };
    store::write(|con| {
        con.execute(
            "INSERT INTO client_contacts(host,client_id,phone,address,revision,updated,lat,lng) VALUES(?,?,'','',0,?,?,?) ON CONFLICT(host,client_id) DO UPDATE SET lat=excluded.lat,lng=excluded.lng,updated=excluded.updated",
            params![host, client_id, now(), spot.map(|x| x.0), spot.map(|x| x.1)],
        )?;
        Ok(())
    })?;
    Ok(spot.map_or(Value::Null, |(lat, lng)| json!({"lat": lat, "lng": lng})))
}
pub fn save(host: &str, client_id: &str, body: &Value) -> R<Value> {
    let Some(phone) = body["phone"].as_str().filter(|t| t.chars().count() <= 40 && !has_ctrl(t, "")) else { return err("El teléfono admite hasta 40 caracteres en una línea.") };
    let Some(address) = body["address"].as_str().filter(|t| t.chars().count() <= 600 && !has_ctrl(t, "\n\t")) else { return err("La dirección admite hasta 600 caracteres.") };
    let (phone, address) = (phone.trim(), address.trim());
    store::write(|con| {
        let row = store::row(con, "SELECT revision FROM client_contacts WHERE host=? AND client_id=?", [host, client_id])?;
        let revision = row.and_then(|r| int(&r["revision"])).unwrap_or(0);
        if int(&body["revision"]) != Some(revision) {
            return err_st(409, "Los datos de contacto cambiaron. Cierra y vuelve a abrir la ficha antes de guardar.");
        }
        con.execute(
            "INSERT INTO client_contacts(host,client_id,phone,address,revision,updated) VALUES(?,?,?,?,?,?) ON CONFLICT(host,client_id) DO UPDATE SET phone=excluded.phone,address=excluded.address,revision=excluded.revision,updated=excluded.updated",
            params![host, client_id, phone, address, revision + 1, now()],
        )?;
        Ok(json!({"phone": phone, "address": address, "revision": revision + 1}))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn contacto_y_ubicacion_no_se_pisan() {
        let _db = store::test_db();
        assert_eq!(set_location("h", "*1", &json!({"lat": "18.4861111", "lng": -69.9})).unwrap(), json!({"lat": 18.486111, "lng": -69.9}));
        assert_eq!(save("h", "*1", &json!({"phone": " 8095550123 ", "address": "Calle 1", "revision": 0})).unwrap()["revision"], 1);
        assert_eq!(save("h", "*1", &json!({"phone": "1", "address": "", "revision": 0})).unwrap_err().status, 409);
        let mut snap = json!({"host": "h", "clients": [{"id": "*1"}, {"id": "*2"}]});
        enrich(&mut snap).unwrap();
        assert_eq!(snap["clients"][0]["contact"]["phone"], "8095550123");
        assert_eq!(snap["clients"][0]["location"]["lat"], 18.486111);
        assert!(snap["clients"][1]["location"].is_null());
        assert!(set_location("h", "*1", &json!({"clear": true})).unwrap().is_null());
        for b in [json!({"lat": 91, "lng": 0}), json!({"lat": "x", "lng": 0}), json!({}), json!({"lat": "nan", "lng": 0})] {
            assert!(set_location("h", "*1", &b).is_err());
        }
    }
}
