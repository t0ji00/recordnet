//! Accesos a la RB: sus usuarios (WinBox/API) y los peers de la VPN WireGuard.
//!
//! Las claves privadas de la VPN nunca pasan por aquí: el navegador genera el par y solo envía la pública.
//! Las contraseñas se envían a la RB; no se guardan ni se devuelven.
use crate::config;
use crate::router::{id_path, keys_are, keys_within, Rb};
use crate::util::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;

const WG: &str = "wg-recordnet";
const RB_VPN_IP: &str = "10.8.0.1";
/// La cuenta con la que RecordNet entra a la RB.
const PROTECTED_USER: &str = "recordnet-api";
/// La VPN del propio servidor de RecordNet.
const PROTECTED_PEER: &str = "servidor-recordnet";
const RDP_LIST: &str = "escritorio-remoto";
const CLIENT_ALLOWED: &str = "10.8.0.1/32, 10.8.0.3/32, 10.20.0.2/32, 192.168.80.0/24, 192.168.50.0/24, 192.168.70.0/24, 192.168.60.0/24, 10.50.1.0/24, 10.50.2.0/24";
const USER_KEYS: [&str; 6] = ["name", "group", "password", "address", "comment", "disabled"];

fn on(v: &Value) -> bool {
    matches!(text(v).to_lowercase().as_str(), "true" | "yes")
}
fn valid_name(t: &str) -> bool {
    full(re!(r"[A-Za-z0-9._@-]{1,40}"), t)
}
fn clean_text(v: &Value) -> R<String> {
    let t = text(v).trim().to_string();
    if t.chars().count() > 80 || has_ctrl(&t, "") {
        return err("Texto no válido.");
    }
    Ok(t)
}
fn yes_no(v: &Value) -> R<Value> {
    v.as_bool().map(|b| json!(if b { "yes" } else { "no" })).ok_or_else(|| Fail::new("Estado no válido."))
}
/// IPs o redes desde donde puede entrar el usuario (vacío = desde cualquier lugar).
fn clean_addresses(v: &Value) -> R<String> {
    let t = text(v);
    let items: Vec<&str> = t.split(|c: char| c == ',' || c.is_whitespace()).filter(|x| !x.is_empty()).collect();
    if items.len() > 10 {
        return err("Máximo 10 direcciones.");
    }
    let nets: R<Vec<String>> = items.iter().map(|x| any_network(x).ok_or_else(|| Fail::new(format!("Dirección no válida: {x}")))).collect();
    Ok(nets?.join(","))
}
fn valid_pubkey(key: &str) -> bool {
    key.len() == 44 && STANDARD.decode(key).is_ok_and(|k| k.len() == 32)
}
fn vpn_ip(t: &str) -> bool {
    full(re!(r"10\.8\.0\.[0-9]{1,3}"), t)
}
fn peer_ip(peer: &Value) -> String {
    let nets = s(peer, "allowed-address").split(',').filter_map(|p| Net::parse(p.trim()));
    nets.filter(|n| n.prefix == 32).map(|n| Ipv4Addr::from(n.addr).to_string()).find(|ip| vpn_ip(ip)).unwrap_or_default()
}

struct All {
    users: Vec<Value>,
    groups: Vec<String>,
    peers: Vec<Value>,
    /// IP -> entrada de la lista de RDP
    rdp: HashMap<String, String>,
    public_key: String,
}
fn read_all(rb: &dyn Rb) -> R<All> {
    let users = rb.get("user", &[".id", "name", "group", "address", "disabled", "comment", "last-logged-in"])?;
    let groups = rb.get("user/group", &["name"])?;
    let mut peers = rb.get("interface/wireguard/peers", &[".id", "name", "comment", "interface", "public-key", "allowed-address", "current-endpoint-address", "last-handshake", "rx", "tx", "disabled"])?;
    peers.retain(|p| s(p, "interface") == WG);
    let list = rb.get("ip/firewall/address-list", &[".id", "list", "address"])?;
    let ifaces = rb.get("interface/wireguard", &["name", "public-key", "listen-port"])?;
    Ok(All {
        users,
        groups: groups.iter().map(|g| s(g, "name").to_string()).filter(|g| !g.is_empty()).collect(),
        peers,
        rdp: list.iter().filter(|e| s(e, "list") == RDP_LIST).map(|e| (s(e, "address").into(), s(e, ".id").into())).collect(),
        public_key: ifaces.iter().find(|w| s(w, "name") == WG).map_or("", |w| s(w, "public-key")).to_string(),
    })
}
impl All {
    fn next_ip(&self) -> R<String> {
        let used: HashSet<String> = self.peers.iter().map(peer_ip).chain([RB_VPN_IP.to_string()]).collect();
        (1..255).map(|n| format!("10.8.0.{n}")).find(|ip| !used.contains(ip)).ok_or_else(|| Fail::new("No quedan direcciones libres en la VPN."))
    }
    fn server(&self) -> Value {
        json!({"public_key": self.public_key, "endpoint": config::vpn_endpoint(), "allowed_ips": CLIENT_ALLOWED})
    }
    fn user(&self, id: &Value) -> R<&Value> {
        self.users.iter().find(|u| u[".id"] == *id).ok_or_else(|| Fail::st(404, "El usuario ya no existe. Actualiza."))
    }
    fn peer(&self, id: &Value) -> R<&Value> {
        self.peers.iter().find(|p| p[".id"] == *id).ok_or_else(|| Fail::st(404, "La VPN ya no existe."))
    }
    /// Debe quedar siempre otro usuario activo con permisos completos.
    fn check_last_full(&self, user: &Value) -> R<()> {
        let another = self.users.iter().any(|u| s(u, "group") == "full" && !on(&u["disabled"]) && u[".id"] != user[".id"]);
        if s(user, "group") == "full" && !another {
            return err_st(409, "Debe quedar al menos un usuario activo con permisos completos (full).");
        }
        Ok(())
    }
}
pub fn view(rb: &dyn Rb) -> R<Value> {
    let all = read_all(rb)?;
    let users: Vec<Value> = all
        .users
        .iter()
        .map(|u| {
            json!({"id": u[".id"], "name": u["name"], "group": u["group"], "address": s(u, "address"), "disabled": on(&u["disabled"]), "comment": s(u, "comment"), "last": s(u, "last-logged-in"),
                "protected": s(u, "name") == PROTECTED_USER})
        })
        .collect();
    let peers: Vec<Value> = all
        .peers
        .iter()
        .map(|p| {
            let ip = peer_ip(p);
            json!({"id": p[".id"], "name": s(p, "name"), "comment": s(p, "comment"), "ip": ip, "public_key": s(p, "public-key"), "endpoint": s(p, "current-endpoint-address"),
                "last_handshake": s(p, "last-handshake"), "rx": text(&p["rx"]), "tx": text(&p["tx"]), "disabled": on(&p["disabled"]), "rdp": all.rdp.contains_key(&ip), "protected": s(p, "name") == PROTECTED_PEER})
        })
        .collect();
    Ok(json!({"users": users, "groups": all.groups, "peers": peers, "next_ip": all.next_ip()?, "server": all.server()}))
}

// ---------------------------------------------------------------- usuarios de la RB
fn user_save(rb: &dyn Rb, body: &Value) -> R<Value> {
    let all = read_all(rb)?;
    let current = if empty(&body["id"]) { None } else { Some(all.user(&body["id"])?) };
    if current.is_some_and(|c| s(c, "name") == PROTECTED_USER) {
        return err_st(409, "La cuenta recordnet-api la usa RecordNet para conectarse a la RB; no se edita desde aquí.");
    }
    let mut fields = json!({});
    let given = |k: &str| current.is_none() || body.get(k).is_some();
    let changed = |k: &str, v: &str| current.is_none_or(|c| s(c, k) != v);
    if given("name") {
        let name = text(&body["name"]).trim().to_string();
        if !valid_name(&name) {
            return err("Usuario no válido: usa letras, números, punto, guion o arroba (máx. 40).");
        }
        if all.users.iter().any(|u| s(u, "name") == name && current.is_none_or(|c| c[".id"] != u[".id"])) {
            return err("Ya existe un usuario con ese nombre.");
        }
        if changed("name", &name) {
            fields["name"] = json!(name);
        }
    }
    if given("group") {
        let group = text(&body["group"]);
        if !all.groups.contains(&group) {
            return err("Grupo no válido.");
        }
        if changed("group", &group) {
            fields["group"] = json!(group);
        }
    }
    if let Some(v) = body.get("address") {
        fields["address"] = json!(clean_addresses(v)?);
    }
    if let Some(v) = body.get("comment") {
        fields["comment"] = json!(clean_text(v)?);
    }
    if let Some(v) = body.get("disabled") {
        fields["disabled"] = yes_no(v)?;
    }
    match &body["password"] {
        Value::Null => {}
        Value::String(p) if p.is_empty() => {}
        Value::String(p) if (8..=64).contains(&p.chars().count()) && !has_ctrl(p, "") => fields["password"] = json!(p),
        _ => return err("La contraseña debe tener entre 8 y 64 caracteres."),
    }
    let Some(current) = current else {
        if fields.get("password").is_none() {
            return err("Pon una contraseña para el usuario nuevo.");
        }
        rb.mutate("PUT", "user", Some(&merge(&json!({"disabled": "no"}), &fields)))?;
        return Ok(json!({"ok": true}));
    };
    if fields.get("group").is_some_and(|g| g != "full") || s(&fields, "disabled") == "yes" {
        all.check_last_full(current)?;
    }
    if !empty(&fields) {
        rb.mutate("PATCH", &format!("user/{}", s(current, ".id")), Some(&fields))?;
    }
    Ok(json!({"ok": true}))
}
fn user_delete(rb: &dyn Rb, body: &Value) -> R<Value> {
    let all = read_all(rb)?;
    let u = all.user(&body["id"])?;
    if s(u, "name") == PROTECTED_USER {
        return err_st(409, "La cuenta recordnet-api la usa RecordNet; no se puede borrar.");
    }
    if body["confirm"] != u["name"] {
        return err("Confirma el nombre del usuario.");
    }
    all.check_last_full(u)?;
    rb.mutate("DELETE", &format!("user/{}", s(u, ".id")), None)?;
    Ok(json!({"ok": true}))
}

// ---------------------------------------------------------------- VPN
fn set_rdp(rb: &dyn Rb, all: &All, ip: &str, wanted: bool, name: &str) -> R<()> {
    match all.rdp.get(ip) {
        None if wanted => rb.mutate("PUT", "ip/firewall/address-list", Some(&json!({"list": RDP_LIST, "address": ip, "comment": format!("vpn {name}")}))),
        Some(id) if !wanted => rb.mutate("DELETE", &format!("ip/firewall/address-list/{id}"), None),
        _ => Ok(()),
    }
}
fn peer_add(rb: &dyn Rb, body: &Value) -> R<Value> {
    let all = read_all(rb)?;
    let name = text(&body["name"]).trim().to_string();
    if !valid_name(&name) {
        return err("Nombre no válido: usa letras, números, punto o guion (máx. 40).");
    }
    if all.peers.iter().any(|p| s(p, "name") == name) {
        return err("Ya existe una VPN con ese nombre.");
    }
    let key = s(body, "public_key");
    if !valid_pubkey(key) {
        return err("Clave pública no válida.");
    }
    if key == all.public_key || all.peers.iter().any(|p| s(p, "public-key") == key) {
        return err("Esa clave ya está en uso.");
    }
    let ip = all.next_ip()?;
    let comment = Some(clean_text(&body["comment"])?).filter(|c| !c.is_empty()).unwrap_or(format!("vpn {name}"));
    rb.mutate("PUT", "interface/wireguard/peers", Some(&json!({"interface": WG, "name": name, "comment": comment, "public-key": key, "allowed-address": format!("{ip}/32")})))?;
    if body["rdp"] == json!(true) {
        set_rdp(rb, &all, &ip, true, &name)?;
    }
    Ok(json!({"ok": true, "ip": ip, "server": all.server()}))
}
fn peer_update(rb: &dyn Rb, body: &Value) -> R<Value> {
    let all = read_all(rb)?;
    let p = all.peer(&body["id"])?;
    let mut fields = json!({});
    if let Some(v) = body.get("comment") {
        fields["comment"] = json!(clean_text(v)?);
    }
    if let Some(v) = body.get("disabled") {
        fields["disabled"] = yes_no(v)?;
        if s(p, "name") == PROTECTED_PEER && *v == json!(true) {
            return err_st(409, "La VPN del servidor la usa RecordNet; no se puede desactivar.");
        }
    }
    if !empty(&fields) {
        rb.mutate("PATCH", &format!("interface/wireguard/peers/{}", s(p, ".id")), Some(&fields))?;
    }
    let ip = peer_ip(p);
    if let (Some(wanted), false) = (body["rdp"].as_bool(), ip.is_empty()) {
        set_rdp(rb, &all, &ip, wanted, s(p, "name"))?;
    }
    Ok(json!({"ok": true}))
}
fn peer_delete(rb: &dyn Rb, body: &Value) -> R<Value> {
    let all = read_all(rb)?;
    let p = all.peer(&body["id"])?;
    if s(p, "name") == PROTECTED_PEER {
        return err_st(409, "La VPN del servidor la usa RecordNet; no se puede borrar.");
    }
    if body["confirm"] != p["name"] {
        return err("Confirma el nombre de la VPN.");
    }
    rb.mutate("DELETE", &format!("interface/wireguard/peers/{}", s(p, ".id")), None)?;
    set_rdp(rb, &all, &peer_ip(p), false, "")?;
    Ok(json!({"ok": true}))
}
pub fn action(rb: &dyn Rb, name: &str, body: &Value) -> R<Value> {
    match name {
        "user-save" => user_save(rb, body),
        "user-delete" => user_delete(rb, body),
        "peer-add" => peer_add(rb, body),
        "peer-update" => peer_update(rb, body),
        "peer-delete" => peer_delete(rb, body),
        _ => err_st(404, "Ruta no disponible."),
    }
}

/// Escrituras que este módulo puede pedir a la RB (parte de la lista blanca de `router`).
pub fn allowed_write(method: &str, path: &str, body: Option<&Value>) -> bool {
    const PEERS: &str = "interface/wireguard/peers";
    const LIST: &str = "ip/firewall/address-list";
    let Some(b) = body else { return method == "DELETE" && ["user", PEERS, LIST].iter().any(|p| id_path(path, p)) };
    let user = keys_within(b, &USER_KEYS) && !empty(b) && s(b, "name") != PROTECTED_USER;
    match (method, path) {
        ("PUT", "user") => user && USER_KEYS[..3].iter().all(|k| b.get(*k).is_some()),
        ("PUT", PEERS) => {
            keys_are(b, &["interface", "name", "comment", "public-key", "allowed-address"]) && s(b, "interface") == WG && valid_pubkey(s(b, "public-key")) && s(b, "allowed-address").strip_suffix("/32").is_some_and(vpn_ip)
        }
        ("PUT", LIST) => keys_are(b, &["list", "address", "comment"]) && s(b, "list") == RDP_LIST && vpn_ip(s(b, "address")),
        ("PATCH", _) if id_path(path, "user") => user,
        ("PATCH", _) if id_path(path, PEERS) => !empty(b) && keys_within(b, &["comment", "disabled"]),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    const KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    fn rb() -> FakeRb {
        FakeRb::default()
            .with("user", json!([{".id": "*1", "name": "admin", "group": "full"}, {".id": "*2", "name": "recordnet-api", "group": "gestion"}, {".id": "*3", "name": "leo", "group": "read"}]))
            .with("user/group", json!([{"name": "full"}, {"name": "read"}]))
            .with("interface/wireguard", json!([{"name": "wg-recordnet", "public-key": "PUB"}]))
            .with("interface/wireguard/peers", json!([{".id": "*A", "name": "servidor-recordnet", "interface": "wg-recordnet", "allowed-address": "10.8.0.3/32"}, {".id": "*B", "name": "cel", "interface": "wg-recordnet", "allowed-address": "10.8.0.2/32"}, {".id": "*C", "interface": "otra"}]))
            .with("ip/firewall/address-list", json!([{".id": "*D", "list": "escritorio-remoto", "address": "10.8.0.2"}]))
    }
    #[test]
    fn usuarios() {
        let rb = rb();
        let act = |n: &str, b: Value| action(&rb, n, &b);
        assert!(act("user-save", json!({"name": "nuevo", "group": "read"})).is_err());
        act("user-save", json!({"name": "nuevo", "group": "read", "password": "12345678", "address": "10.0.0.5 192.168.1.9/24"})).unwrap();
        assert_eq!(rb.log()[0].2, json!({"disabled": "no", "name": "nuevo", "group": "read", "password": "12345678", "address": "10.0.0.5/32,192.168.1.0/24"}));
        for (n, b) in [
            ("user-save", json!({"id": "*2", "comment": "x"})),
            ("user-save", json!({"id": "*1", "disabled": true})),
            ("user-save", json!({"id": "*1", "group": "read"})),
            ("user-save", json!({"id": "*3", "name": "admin"})),
            ("user-save", json!({"id": "*77"})),
            ("user-delete", json!({"id": "*1", "confirm": "admin"})),
            ("user-delete", json!({"id": "*2", "confirm": "recordnet-api"})),
            ("user-delete", json!({"id": "*3", "confirm": "otro"})),
            ("otra", json!({})),
        ] {
            assert!(act(n, b.clone()).is_err(), "{n} {b}");
        }
        act("user-delete", json!({"id": "*3", "confirm": "leo"})).unwrap();
        assert_eq!(rb.log().len(), 2);
    }
    #[test]
    fn vpn() {
        let rb = rb();
        let v = view(&rb).unwrap();
        assert_eq!((s(&v, "next_ip"), arr(&v["peers"]).len(), &v["peers"][1]["rdp"], s(&v["server"], "public_key")), ("10.8.0.4", 2, &json!(true), "PUB"));
        let r = action(&rb, "peer-add", &json!({"name": "pc", "public_key": KEY, "rdp": true})).unwrap();
        assert_eq!((s(&r, "ip"), rb.log().len()), ("10.8.0.4", 2));
        assert!(action(&rb, "peer-add", &json!({"name": "pc2", "public_key": KEY})).is_err());
        assert!(action(&rb, "peer-update", &json!({"id": "*A", "disabled": true})).is_err());
        assert!(action(&rb, "peer-delete", &json!({"id": "*A", "confirm": "servidor-recordnet"})).is_err());
        action(&rb, "peer-delete", &json!({"id": "*B", "confirm": "cel"})).unwrap();
        let log = rb.log();
        assert_eq!((log[2].1.as_str(), log[3].1.as_str()), ("interface/wireguard/peers/*B", "ip/firewall/address-list/*D"));
        assert!(!allowed_write("PATCH", "user/*1", Some(&json!({"name": "recordnet-api"}))) && !allowed_write("PUT", "user", Some(&json!({"name": "x"}))) && !allowed_write("DELETE", "ppp/profile/*1", None));
    }
}
