//! Servidor del panel: rutas de la API, archivos de la interfaz y la última consulta de la RB.
//!
//! Solo atiende peticiones cuyo `Host` y `Origin` sean los del propio panel, y no escribe nada de ellas en ningún registro.
use crate::billing::Zone;
use crate::http::{serve, Request, Response};
use crate::router::{router_config, Rb};
use crate::service::report;
use crate::util::*;
use crate::{
    alerts, billing, billing_worker, client_contacts, client_management, client_usage, config, connection_vault as vault, devices, line_assign, notice_page, plan_catalog, queue_plans, rb_access,
    scheduled_tasks, service_cuts, suspension_plan, whatsapp_sender,
};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

#[derive(Default)]
struct Local {
    router: Option<Arc<dyn Rb>>,
    snapshot: Option<Arc<Value>>,
    reconnecting: bool,
    last_error: String,
}
/// Solo se toma un instante, para leer o cambiar un dato.
static LOCAL: Mutex<Local> = Mutex::new(Local { router: None, snapshot: None, reconnecting: false, last_error: String::new() });
/// Una sola operación a la vez sobre la RB y la facturación (puede durar segundos).
static GATE: Mutex<()> = Mutex::new(());
static ORIGIN: OnceLock<String> = OnceLock::new();

pub fn rb() -> Option<Arc<dyn Rb>> {
    LOCAL.lock().router.clone()
}
pub fn snapshot() -> Option<Arc<Value>> {
    LOCAL.lock().snapshot.clone()
}
fn need_rb(msg: &str) -> R<Arc<dyn Rb>> {
    rb().ok_or_else(|| Fail::st(409, msg))
}
fn main_rb() -> R<Arc<dyn Rb>> {
    need_rb("La RB principal no está conectada.")
}
/// Consulta la RB y guarda los datos nuevos.
fn refresh(rb: &dyn Rb) -> R<Arc<Value>> {
    let new = Arc::new(query(rb, snapshot().as_deref())?);
    LOCAL.lock().snapshot = Some(new.clone());
    Ok(new)
}

// ---------------------------------------------------------------- consulta de la RB
fn bytes(v: &Value) -> Option<i64> {
    to_int(v)
}
fn build_clients(accounts: &[Value], active: &[Value], profiles: &[Value], interfaces: &[Value], previous: &Value, at: f64) -> Vec<Value> {
    let nothing = Value::Null;
    let by_name = |rows: &'_ [Value]| -> HashMap<String, Value> { rows.iter().map(|r| (s(r, "name").to_string(), r.clone())).collect() };
    let (profiles, interfaces) = (by_name(profiles), by_name(&interfaces.iter().filter(|i| s(i, "type") == "pppoe-in").cloned().collect::<Vec<_>>()));
    let old: HashMap<&str, &Value> = arr(&previous["clients"]).iter().map(|c| (s(c, "username"), c)).collect();
    let mut online: HashMap<&str, Vec<&Value>> = HashMap::new();
    let mut records: Map<String, Value> = Map::new();
    for a in accounts.iter().filter(|a| !s(a, "name").is_empty() && matches!(a["service"].as_str().unwrap_or("any"), "pppoe" | "any")) {
        records.insert(s(a, "name").into(), a.clone());
    }
    for x in active.iter().filter(|x| s(x, "service") == "pppoe") {
        let name = s(x, "name");
        online.entry(name).or_default().push(x);
        if !name.is_empty() && !records.contains_key(name) {
            records.insert(name.into(), json!({"name": name, "external": true}));
        }
    }
    let mut out: Vec<Value> = records
        .iter()
        .map(|(name, account)| {
            let sessions = online.get(name.as_str()).map(|l| l.as_slice()).unwrap_or(&[]);
            let first = sessions.first().copied().unwrap_or(&nothing);
            let external = is_true(account, "external");
            let profile = s(account, "profile");
            let iface = if sessions.len() == 1 { interfaces.get(&format!("<pppoe-{name}>")).unwrap_or(&nothing) } else { &nothing };
            let (rx, tx) = (bytes(&iface["rx-byte"]), bytes(&iface["tx-byte"]));
            let old = old.get(name.as_str()).copied().unwrap_or(&nothing);
            let elapsed = at - old["sample_time"].as_f64().unwrap_or(at);
            let same = |now: &Value, k: &str| !empty(now) && *now == old[k];
            let mut bps = (None, None);
            if let (Some(rx), Some(tx), Some(rx0), Some(tx0)) = (rx, tx, old["rx_bytes"].as_i64(), old["tx_bytes"].as_i64()) {
                if same(&first[".id"], "session_id") && same(&iface[".id"], "interface_id") && (1.0..=300.0).contains(&elapsed) && rx >= rx0 && tx >= tx0 {
                    let rate = |a: i64, b: i64| Some(round_n(((a - b) * 8) as f64 / elapsed, 2));
                    bps = (rate(tx, tx0), rate(rx, rx0));
                }
            }
            let own = client_management::SECRET_FIELDS.iter().filter(|k| ![".id", "name", "profile", "comment", "disabled"].contains(k));
            let fields: Map<String, Value> = own.map(|k| (k.to_string(), account.get(*k).cloned().unwrap_or(json!("")))).collect();
            let addresses: Vec<&str> = sessions.iter().map(|x| s(x, "address")).collect();
            json!({
                "id": account[".id"].as_str().map_or(format!("active:{name}"), |i| i.to_string()), "edit_version": if external { None } else { Some(client_management::version(account)) },
                "account": fields, "username": name, "comment": s(account, "comment"), "profile": if profile.is_empty() { "No disponible" } else { profile },
                "rate_limit": profiles.get(profile).map_or("", |p| s(p, "rate-limit")), "enabled": if external { None } else { Some(!matches!(text(&account["disabled"]).to_lowercase().as_str(), "true" | "yes" | "1")) },
                "online": !sessions.is_empty(), "session_count": sessions.len(), "address": addresses.join(", "), "caller_id": s(first, "caller-id"), "uptime": s(first, "uptime"),
                "source": if external { "Sesión activa / externo" } else { "PPP Secrets" }, "rx_bytes": rx, "tx_bytes": tx, "download_bps": bps.0, "upload_bps": bps.1,
                "session_id": first[".id"], "interface_id": iface[".id"], "sample_time": at,
            })
        })
        .collect();
    out.sort_by_cached_key(|c| (!is_true(c, "online"), s(c, "username").to_lowercase()));
    out
}
fn query(rb: &dyn Rb, previous: Option<&Value>) -> R<Value> {
    let resource = rb.get("system/resource", &["board-name", "architecture-name", "version", "uptime", "cpu-load", "free-memory", "total-memory"])?;
    let accounts = rb.get("ppp/secret", &client_management::SECRET_FIELDS)?;
    let active = rb.get("ppp/active", &[".id", "name", "service", "address", "caller-id", "uptime"])?;
    let profiles = rb.get("ppp/profile", &[".id", "name", "rate-limit", "local-address", "remote-address"])?;
    let mut warnings = vec![];
    let ready = rb.get("ip/firewall/filter", &suspension_plan::FILTER_FIELDS).is_ok_and(|f| suspension_plan::ready(&f));
    let queues = rb.get("queue/simple", &queue_plans::FIELDS).ok();
    if queues.is_none() {
        warnings.push("No se pudieron consultar las colas. Los planes por Simple Queue no se actualizaron.");
    }
    let interfaces = rb.get("interface", &[".id", "name", "type", "running", "disabled", "rx-byte", "tx-byte"]).unwrap_or_else(|_| {
        warnings.push("No se pudieron consultar los contadores de interfaces. Los datos PPPoE sí se actualizaron.");
        vec![]
    });
    let at = now();
    let mut out = json!({
        "suspension_ready": ready, "management_enabled": rb.write_enabled(), "clients": build_clients(&accounts, &active, &profiles, &interfaces, previous.unwrap_or(&Value::Null), at), "profiles": profiles,
        "simple_queues": queues, "router": resource.first().cloned().unwrap_or(json!({})), "updated_at": at, "warnings": warnings, "host": rb.host(), "port": rb.port(),
    });
    plan_catalog::enrich(&mut out)?;
    client_contacts::enrich(&mut out)?;
    client_contacts::enrich_history(&mut out)?;
    devices::attach(&mut out);
    Ok(out)
}
/// Solo lectura: reglas con contadores, listas de direcciones y de interfaces, y qué reglas usan cada lista.
fn firewall_view(rb: &dyn Rb) -> R<Value> {
    const FIELDS: [&str; 23] = [
        ".id", "chain", "action", "src-address-list", "dst-address-list", "in-interface", "out-interface", "in-interface-list", "out-interface-list", "src-address", "dst-address", "protocol", "dst-port",
        "connection-state", "new-routing-mark", "routing-mark", "to-addresses", "comment", "disabled", "dynamic", "invalid", "bytes", "packets",
    ];
    fn slot<'a>(map: &'a mut Map<String, Value>, name: &str, new: Value) -> &'a mut Value {
        map.entry(name.to_string()).or_insert(new)
    }
    fn used(v: &mut Value, by: String) {
        if let Some(l) = v["used_by"].as_array_mut() {
            l.push(json!(by));
        }
    }
    let new_list = || json!({"entries": 0, "disabled": 0, "dynamic": 0, "used_by": []});
    let new_iface = || json!({"members": [], "used_by": []});
    let (mut rules, mut lists, mut ifaces): (Map<_, _>, Map<_, _>, Map<_, _>) = Default::default();
    for kind in ["filter", "nat", "mangle", "raw"] {
        rules.insert(kind.into(), json!(rb.get(&format!("ip/firewall/{kind}"), &FIELDS)?));
    }
    for e in rb.get("ip/firewall/address-list", &["list", "disabled", "dynamic"])? {
        let item = slot(&mut lists, s(&e, "list"), new_list());
        for (k, one) in [("entries", true), ("disabled", is_true(&e, "disabled")), ("dynamic", is_true(&e, "dynamic"))] {
            item[k] = json!(num(item, k) + one as i64);
        }
    }
    for m in rb.get("interface/list/member", &["list", "interface", "disabled"])? {
        if let Some(l) = slot(&mut ifaces, s(&m, "list"), new_iface())["members"].as_array_mut() {
            l.push(json!(s(&m, "interface")));
        }
    }
    for l in rb.get("interface/list", &["name", "builtin"])? {
        slot(&mut ifaces, s(&l, "name"), new_iface())["builtin"] = json!(is_true(&l, "builtin"));
    }
    for (kind, rows) in &rules {
        for r in arr(rows) {
            let what = if s(r, "comment").is_empty() { s(r, "action") } else { s(r, "comment") };
            let by = format!("{kind} {} {what}{}", s(r, "chain"), if is_true(r, "disabled") { " (deshabilitada)" } else { "" });
            for k in ["src-address-list", "dst-address-list"].iter().filter(|k| !s(r, k).is_empty()) {
                used(slot(&mut lists, s(r, k).trim_start_matches('!'), new_list()), by.clone());
            }
            for k in ["in-interface-list", "out-interface-list"].iter().filter(|k| !s(r, k).is_empty()) {
                used(slot(&mut ifaces, s(r, k).trim_start_matches('!'), new_iface()), by.clone());
            }
        }
    }
    for p in rb.get("ppp/profile", &["name", "address-list"])?.iter().filter(|p| !s(p, "address-list").is_empty()) {
        used(slot(&mut lists, s(p, "address-list"), new_list()), format!("perfil PPP {}", s(p, "name")));
    }
    Ok(json!({"rules": rules, "address_lists": lists, "interface_lists": ifaces}))
}

// ---------------------------------------------------------------- conexión con la RB
/// Al arrancar y cada 30 s mientras no haya conexión, usa la conexión guardada.
fn restore_connection() {
    let _g = GATE.lock();
    if rb().is_some() || !vault::exists() {
        return;
    }
    LOCAL.lock().reconnecting = true;
    let connect = || -> R<()> {
        let config = Arc::new(router_config(&vault::load()?.unwrap_or_default())?);
        let snap = query(&*config, None).map_err(|_| Fail::internal("consulta"))?;
        let (config, mut l): (Arc<dyn Rb>, _) = (config, LOCAL.lock());
        (l.router, l.snapshot, l.last_error) = (Some(config), Some(Arc::new(snap)), String::new());
        Ok(())
    };
    let result = connect();
    let mut l = LOCAL.lock();
    l.reconnecting = false;
    if let Err(e) = result {
        const RETRY: &str = "No se pudo reconectar a la RB guardada. Se reintentará automáticamente; revisa la red, el certificado o actualiza las credenciales.";
        l.last_error = if e.status == 500 && !e.internal { e.msg } else { RETRY.into() };
    }
}
fn router_action(action: &str, body: &Value) -> R<Value> {
    LOCAL.lock().last_error.clear();
    let _g = GATE.lock();
    match action {
        "disconnect" => {
            vault::forget()?;
            let mut l = LOCAL.lock();
            (l.router, l.snapshot) = (None, None);
            Ok(json!({"ok": true}))
        }
        "connect" => {
            let mut body = body.clone();
            if empty(&body["password"]) {
                // Reutiliza la contraseña guardada (nunca se envía al navegador) para cambiar dirección u opciones.
                if let Some(saved) = vault::load()? {
                    let user = text(&body["username"]).trim().to_string();
                    if !user.is_empty() && user != s(&saved, "username") {
                        return err("Para usar otro usuario escribe su contraseña.");
                    }
                    let ca = if empty(&body["ca"]) { saved.get("ca").cloned().unwrap_or(json!("")) } else { body["ca"].clone() };
                    body = merge(&body, &json!({"username": saved["username"], "password": saved["password"], "ca": ca}));
                }
            }
            let config = Arc::new(router_config(&body)?);
            let snap = Arc::new(query(&*config, None)?);
            if body["remember_connection"] == json!(true) { vault::save(&config) } else { vault::forget() }?;
            let (config, mut l): (Arc<dyn Rb>, _) = (config, LOCAL.lock());
            (l.router, l.snapshot) = (Some(config), Some(snap.clone()));
            Ok(json!({"snapshot": *snap}))
        }
        "refresh" => {
            let rb = need_rb("Conecta tu RB primero.")?;
            let recent = snapshot().filter(|x| now() - x["updated_at"].as_f64().unwrap_or(0.0) < 5.0);
            let snap = recent.map_or_else(|| refresh(&*rb), Ok)?;
            Ok(json!({"snapshot": *snap}))
        }
        _ => no_route(),
    }
}
fn no_route<T>() -> R<T> {
    err_st(404, "Ruta no disponible.")
}

// ---------------------------------------------------------------- clientes
fn find_client(snap: &Value, id: &Value) -> Option<Value> {
    arr(&snap["clients"]).iter().find(|c| c["id"] == *id).cloned()
}
/// Teléfono, dirección o ubicación: se guardan aquí, no en la RB.
fn contact_action(kind: &str, body: &Value) -> R<Value> {
    let _g = GATE.lock();
    let (Some(snap), Some(_)) = (snapshot(), rb()) else { return err_st(409, "Conecta la RB para identificar al cliente.") };
    let Some(client) = find_client(&snap, &body["id"]) else { return err_st(409, "El cliente ya no está en la consulta actual. Actualiza la lista.") };
    let save = if kind == "location" { client_contacts::set_location } else { client_contacts::save };
    let saved = save(s(&snap, "host"), s(&client, "id"), body)?;
    if let Some(snap) = &mut LOCAL.lock().snapshot {
        if let Some(c) = Arc::make_mut(snap)["clients"].as_array_mut().into_iter().flatten().find(|c| c["id"] == body["id"]) {
            c[kind] = saved.clone();
        }
    }
    Ok(json!({ kind: saved }))
}
/// Cómo se aplica en la RB el plan elegido para un cliente.
enum Apply {
    /// Sin cambio de plan, o un plan por perfil (`Some`), o quitar el plan (`None`).
    Profile(Option<Value>),
    Suspend { base: String, variant: String },
    /// Cambiar la velocidad de su cola.
    Queue(Value),
    /// Crearle su cola; `true` si la cuenta también es nueva.
    NewQueue(Value, bool),
}
/// Prepara el perfil que llevará la cuenta según el plan elegido.
fn prepare_plan(rb: &dyn Rb, action: &str, body: &mut Value, target: &mut Option<Value>) -> R<Apply> {
    if !matches!(action, "create" | "update") {
        return err("La asignación de plan requiere crear o editar un cliente.");
    }
    if empty(&body["plan_id"]) {
        return Ok(Apply::Profile(None));
    }
    let plan = plan_catalog::selected(s(body, "plan_id"), &body["plan_revision"], rb.host())?;
    if !body["fields"].is_object() {
        return err("Campos no válidos.");
    }
    *target = snapshot().and_then(|x| find_client(&x, &body["id"]));
    let use_profile = |body: &mut Value, p: &str| body["fields"]["profile"] = json!(p);
    match s(&plan, "binding_kind") {
        "suspension" => {
            let Some(client) = target.as_ref().filter(|_| action == "update") else { return err_st(409, "El plan No Internet se asigna desde la ficha de una cuenta existente.") };
            if s(&body["fields"], "disabled") == "true" {
                return err("No Internet conserva la cuenta habilitada; no selecciones Deshabilitada.");
            }
            let (base, variant) = suspension_plan::prepare(rb, client)?;
            use_profile(body, &variant);
            Ok(Apply::Suspend { base, variant })
        }
        "queue" if action == "create" => {
            // Cliente nuevo: necesita IP fija; se crea en el perfil sin límite y luego su cola.
            let f = &body["fields"];
            let base = if empty(&f["profile"]) { json!("default") } else { f["profile"].clone() };
            let new = json!({"username": text(&f["name"]), "profile": base, "account": {"remote-address": text(&f["remote-address"]).trim()}});
            if queue_plans::fixed_ip(&new).is_none() {
                return err_st(409, "Para asignar un plan a un cliente nuevo, ponle una IP fija (IP remota).");
            }
            use_profile(body, queue_plans::ensure_plan_profile(rb, &new)?);
            *target = Some(new);
            Ok(Apply::NewQueue(plan, true))
        }
        "queue" => {
            let Some(client) = target.as_ref() else { return err_st(409, "No encontré la cuenta. Actualiza e inténtalo de nuevo.") };
            if !empty(&client["queue_binding"]) {
                if !body["queue_version"].is_string() {
                    return err_st(409, "Actualiza la ficha del cliente antes de cambiar el plan.");
                }
                use_profile(body, &suspension_plan::original(rb.host(), client)?);
                return Ok(Apply::Queue(plan));
            }
            // Sin cola propia (velocidad por perfil): se le crea su cola y pasa a un perfil sin límite.
            if queue_plans::fixed_ip(client).is_none() {
                return err_st(409, "Este cliente no tiene IP fija: ponle una IP fija para poder asignarle un plan.");
            }
            use_profile(body, queue_plans::ensure_plan_profile(rb, client)?);
            Ok(Apply::NewQueue(plan, false))
        }
        _ => {
            use_profile(body, s(&plan, "profile"));
            Ok(Apply::Profile(Some(plan)))
        }
    }
}
/// Después de guardar la cuenta: cola, suspensión, reconexión y plan comercial. Puede cambiar el mensaje final.
fn finish_plan(rb: &dyn Rb, body: &Value, apply: Option<&Apply>, target: Option<&Value>, message: &mut String) -> R<Arc<Value>> {
    let user = body["fields"]["name"].as_str().or(target.map(|c| s(c, "username"))).unwrap_or("");
    let suspended = target.is_some_and(|c| !empty(&c["suspended"]));
    let changing = apply.is_some_and(|a| !matches!(a, Apply::Profile(None)));
    if let (Some(Apply::Suspend { base, variant }), Some(client)) = (apply, target) {
        suspension_plan::mark(rb.host(), client, base, variant)?;
        suspension_plan::reconnect(rb, user, true, s(&client["account"], "remote-address"))?;
        *message = "Plan No Internet aplicado. La cuenta permanece habilitada; su sesión se reinicia para activar el bloqueo.".into();
    } else if let (true, true, Some(client)) = (changing, suspended, target) {
        suspension_plan::clear(rb.host(), s(client, "id"))?;
    }
    match (apply, target) {
        (Some(Apply::Queue(plan)), Some(client)) => queue_plans::apply_to_client(rb, client, plan)?,
        (Some(Apply::NewQueue(plan, true)), Some(client)) => {
            queue_plans::create_queue(rb, client, plan)?;
            *message = "Cliente creado con su plan: se creó su cola en la RB.".into();
        }
        (Some(Apply::NewQueue(plan, false)), Some(client)) => {
            queue_plans::create_queue(rb, client, plan)?;
            suspension_plan::reconnect(rb, user, false, "")?;
            *message = "Plan aplicado: se creó su cola en la RB y su conexión se reinició unos segundos para tomar la nueva velocidad.".into();
        }
        _ => {}
    }
    if changing && suspended && !matches!(apply, Some(Apply::Suspend { .. })) {
        suspension_plan::reconnect(rb, user, false, "")?;
    }
    let mut snap = query(rb, snapshot().as_deref())?;
    if let Some(Apply::Profile(plan)) = apply {
        let found = arr(&snap["clients"]).iter().find(|c| if empty(&body["id"]) { c["username"] == body["fields"]["name"] } else { c["id"] == body["id"] });
        let Some(client) = found else { return err_st(502, "La RB cambió, pero no se pudo identificar la cuenta para guardar su plan comercial.") };
        match plan {
            Some(p) => plan_catalog::assign(rb.host(), s(client, "id"), s(client, "username"), p)?,
            None => plan_catalog::unassign(rb.host(), s(client, "id"))?,
        }
        plan_catalog::enrich(&mut snap)?;
    }
    let snap = Arc::new(snap);
    LOCAL.lock().snapshot = Some(snap.clone());
    Ok(snap)
}
/// Crear, editar, eliminar o desconectar una cuenta PPPoE, con su plan.
fn client_action(action: &str, body: &Value) -> R<Value> {
    let _g = GATE.lock();
    let rb = need_rb("Conecta tu RB primero.")?;
    let (mut body, mut target) = (body.clone(), None);
    let apply = if body.get("plan_id").is_some() { Some(prepare_plan(&*rb, action, &mut body, &mut target)?) } else { None };
    let mut message = client_management::perform(&*rb, action, &body)?;
    match finish_plan(&*rb, &body, apply.as_ref(), target.as_ref(), &mut message) {
        Ok(snap) => Ok(json!({"ok": true, "message": message, "snapshot": *snap})),
        Err(e) => {
            let why = if e.internal { "no se pudo guardar en la base de datos." } else { &e.msg };
            Ok(json!({"ok": true, "message": message, "snapshot": null,
                "refresh_error": format!("La cuenta se guardó en la RB, pero no se pudo completar el plan: {why} Actualiza y verifica el plan antes de continuar.")}))
        }
    }
}

// ---------------------------------------------------------------- resto de acciones
fn billing_view() -> R<Value> {
    billing::view()
}
fn billing_action(action: &str, body: &Value) -> R<Value> {
    let _g = GATE.lock();
    let snap = snapshot();
    match action {
        "zones" => {
            billing::save_zone_rules(&body["records"])?;
            billing::sync_zones(snap.as_deref())?;
        }
        "settings" => {
            billing::save_settings(body)?;
        }
        "whatsapp-token" => whatsapp_sender::configure(&body["token"])?,
        "enroll" => {
            let Some(snap) = snap else { return err_st(409, "Conecta la RB para identificar los clientes.") };
            let Some(client) = find_client(&snap, &body["client_id"]) else { return err_st(409, "Cliente no encontrado. Actualiza los datos.") };
            billing::enroll(body, &client, s(&snap, "host"))?;
        }
        "generate" => {
            let Some(snap) = snap else { return err_st(409, "Conecta la RB para generar facturas.") };
            billing::generate(&snap, today(), true)?;
        }
        "pay" => {
            billing::record_payment(body)?;
        }
        "retry" => billing::retry(body)?,
        "cut" => billing::request_cut(body)?,
        _ => return no_route(),
    }
    billing_view()
}
fn zone_action(body: &Value) -> R<Value> {
    let updated = {
        let _g = GATE.lock();
        let zone = if body["remove"] == json!(true) {
            Zone::Removed
        } else if !empty(&body["auto"]) || !empty(&body["remove"]) {
            Zone::Automatic
        } else {
            Zone::Set(&body["zone"], &body["due_day"])
        };
        billing::assign_zone(&body["usernames"], zone, snapshot().as_deref())?
    };
    Ok(json!({"updated": updated, "billing": billing_view()?, "cuts": service_cuts::view(snapshot().as_deref())?}))
}
fn cut_action(action: &str, body: &Value) -> R<Value> {
    let result = if action == "settings" {
        service_cuts::save_settings(body)?;
        json!({})
    } else {
        let (rb, snap) = (main_rb()?, snapshot().unwrap_or_default());
        let (user, undo) = (text(&body["username"]), body["undo"] == json!(true));
        match action {
            "pay" => service_cuts::pay(&*rb, &snap, &user, undo)?,
            "extend" => service_cuts::extend(&*rb, &snap, &user, undo, &body["days"])?,
            "suspend" => json!({"results": service_cuts::set_suspended(&*rb, &snap, &body["usernames"], true, "manual")?}),
            "reactivate" => json!({"results": service_cuts::set_suspended(&*rb, &snap, &body["usernames"], false, "reactivado a mano")?}),
            _ => return no_route(),
        }
    };
    Ok(merge(&result, &json!({"cuts": service_cuts::view(snapshot().as_deref())?})))
}
fn line_action(body: &Value) -> R<Value> {
    let rb = main_rb()?;
    let result = line_assign::apply(&*rb, &snapshot().unwrap_or_default(), &devices::line_options(), &body["usernames"], &body["option"])?;
    if let Some(snap) = &mut LOCAL.lock().snapshot {
        devices::attach(Arc::make_mut(snap));
    }
    Ok(result)
}
fn alert_action(action: &str, body: &Value) -> R<Value> {
    match action {
        "clear" => {
            let cleared = alerts::clear(body)?;
            Ok(merge(&alerts::view()?, &json!({"result": {"cleared": cleared}})))
        }
        "settings" => alerts::save_settings(body).and_then(|_| alerts::view()),
        _ => no_route(),
    }
}
fn schedule_action(action: &str, body: &Value) -> R<Value> {
    let view = || scheduled_tasks::view(&snapshot().unwrap_or_default());
    match action {
        "save" => scheduled_tasks::save(body)?,
        "delete" => scheduled_tasks::delete(body)?,
        "group-save" => scheduled_tasks::save_group(body)?,
        "group-delete" => scheduled_tasks::delete_group(body)?,
        "run" => {
            let task = scheduled_tasks::get(&body["id"])?;
            if text(&body["confirm"]).trim().to_uppercase() != "EJECUTAR" {
                return err("Para ejecutar ahora escribe EJECUTAR.");
            }
            scheduled_tasks::run_async(task, "manual")?;
            std::thread::sleep(Duration::from_millis(1500));
            return Ok(merge(&view()?, &json!({"result": {"summary": "Tarea en marcha. El resultado aparecerá en el historial."}})));
        }
        "preview" => {
            let kind = if s(body, "kind") == "onu_reboot" { "onu_reboot" } else { "olt_cleanup" };
            let (params, snap) = (scheduled_tasks::clean_params(kind, &body["params"])?, snapshot().unwrap_or_default());
            return if kind == "onu_reboot" { Ok(scheduled_tasks::reboot_targets(&params, &snap)) } else { scheduled_tasks::cleanup_candidates(&params, &snap) };
        }
        _ => return no_route(),
    }
    view()
}
fn device_action(action: &str, body: &Value) -> R<Value> {
    let (id, confirm) = (text(&body["onu_id"]), text(&body["confirm"]));
    match action {
        "connect" => devices::connect(body),
        "disconnect" => devices::disconnect(&body["kind"]),
        "olt/reboot-onu" if confirm.trim() != id.trim() => err("Para confirmar, escribe exactamente el ID de la ONU."),
        "olt/reboot-onu" => devices::reboot_onu(&id),
        "olt/delete-onu" => devices::delete_onu(&id, &confirm, body["save"] != json!(false)),
        "refresh" if now() - devices::olt_state().updated_at.unwrap_or(0.0) < 15.0 => Ok(devices::view()),
        "refresh" => Ok(devices::poll(rb().as_deref())),
        _ => return no_route(),
    }
    .map_err(|e| Fail { status: 502, ..e })
}
fn save_plan(body: &Value) -> R<Value> {
    let _g = GATE.lock();
    let rb = need_rb("Conecta la RB para seleccionar sus perfiles.")?;
    if s(&body["plan"], "id").starts_with("queue-") {
        queue_plans::save(&*rb, &body["plan"])?;
        let _ = refresh(&*rb);
        return plan_catalog::catalog();
    }
    let profiles: HashSet<String> = rb.get("ppp/profile", &["name"])?.iter().map(|p| s(p, "name").to_string()).collect();
    plan_catalog::save(body, Some(rb.host()), &profiles)
}

// ---------------------------------------------------------------- rutas
fn post(path: &str, body: &Value) -> R<Value> {
    let route = path.strip_prefix("/api/").unwrap_or("");
    match route {
        "routers/save" => {
            let _g = GATE.lock();
            let saved = billing::save_router_records(&body["records"])?;
            billing::sync_zones(snapshot().as_deref())?;
            return Ok(saved);
        }
        "plans/save" => return save_plan(body),
        "clients/zone" => return zone_action(body),
        "clients/line" => return line_action(body),
        "clients/location" => return contact_action("location", body),
        "clients/contact" => return contact_action("contact", body),
        _ => {}
    }
    let Some((group, action)) = route.split_once('/') else { return no_route() };
    match group {
        "billing" => billing_action(action, body),
        "access" => {
            let rb = main_rb()?;
            let result = {
                let _g = GATE.lock();
                rb_access::action(&*rb, action, body)?
            };
            Ok(merge(&result, &json!({"access": rb_access::view(&*rb)?})))
        }
        "cuts" => cut_action(action, body),
        "alerts" => alert_action(action, body),
        "schedules" => schedule_action(action, body),
        "devices" => device_action(action, body),
        "clients" => client_action(action, body),
        "router" => router_action(action, body).inspect_err(|e| {
            if !e.internal {
                LOCAL.lock().last_error = e.msg.clone();
            }
        }),
        _ => no_route(),
    }
}
/// Valor de un parámetro de la dirección, ya descodificado.
fn param(query: &str, name: &str) -> Option<String> {
    let decode = |t: &str| {
        let (b, mut out, mut i) = (t.as_bytes(), vec![], 0);
        while i < b.len() {
            let hex = (b[i] == b'%').then(|| b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
            out.push(hex.unwrap_or(if b[i] == b'+' { b' ' } else { b[i] }));
            i += if hex.is_some() { 3 } else { 1 };
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    query.split('&').filter_map(|p| p.split_once('=')).find(|(k, v)| decode(k) == name && !v.is_empty()).map(|(_, v)| decode(v))
}
fn get(target: &str) -> R<Value> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    match (path, query) {
        ("/api/clients/usage", q) if !q.is_empty() => {
            let user = param(q, "user").filter(|u| u.chars().count() <= 120).ok_or_else(|| Fail::new("Falta el cliente."))?;
            return Ok(client_usage::usage_view(&user, &devices::onu_users()));
        }
        ("/api/clients/usage-summary", q) if !q.is_empty() => {
            let days = |k: &str| param(q, k).and_then(|v| v.parse().ok()).filter(|n| [1, 7, 30].contains(n)).unwrap_or(1);
            return Ok(client_usage::summary(days("usage"), days("drops"), &devices::onu_users()));
        }
        ("/api/clients/live", "spark=1") => return Ok(merge(&devices::clients_live_view(), &client_usage::live_extra())),
        (_, "") => {}
        _ => return err_st(404, "No encontrado."),
    }
    match path {
        "/api/billing" => {
            {
                let _g = GATE.lock();
                billing::sync_zones(snapshot().as_deref())?;
            }
            let worker = billing_worker::status();
            Ok(merge(&billing_view()?, &json!({"worker_error": worker["last_error"], "last_tick": worker["last_tick"]})))
        }
        "/api/routers" => billing::router_records(),
        "/api/plans" => plan_catalog::catalog(),
        "/api/status" => {
            let l = LOCAL.lock();
            Ok(json!({"connected": l.router.is_some(), "access": "local-only", "router_ca_ready": config::data_dir().join("router-ca.crt").is_file(), "connection_saved": vault::exists(),
                "reconnecting": l.reconnecting, "last_error": l.last_error}))
        }
        "/api/devices" => Ok(devices::view()),
        "/api/devices/live" => Ok(devices::live_view()),
        "/api/clients/live" => Ok(devices::clients_live_view()),
        "/api/schedules" => scheduled_tasks::view(&snapshot().unwrap_or_default()),
        "/api/access" => rb_access::view(&*main_rb()?),
        "/api/cuts" => service_cuts::view(snapshot().as_deref()),
        "/api/alerts" => alerts::view(),
        "/api/firewall" => firewall_view(&*need_rb("Conecta tu RB primero.")?),
        "/api/snapshot" => Ok(json!({"snapshot": snapshot().as_deref()})),
        _ => err_st(404, "No encontrado."),
    }
}
fn read_body(req: &mut Request) -> R<Value> {
    if req.header("Origin") != ORIGIN.get().map(|o| o.as_str()) || req.header("X-Nexo-Request") != Some("1") {
        return err_st(403, "Origen no permitido.");
    }
    if req.header("Content-Type").and_then(|t| t.split(';').next()) != Some("application/json") {
        return err_st(415, "Se requiere JSON.");
    }
    let size = req.header("Content-Length").and_then(|n| n.parse().ok()).filter(|n| (1..=65536).contains(n));
    let raw = size.and_then(|n| req.read_body(n).ok());
    let body = raw.and_then(|r| serde_json::from_slice::<Value>(&r).ok()).filter(|b| b.is_object());
    body.ok_or_else(|| Fail::new("Solicitud no válida o demasiado grande."))
}
fn respond(result: R<Value>) -> Response {
    match result {
        Ok(v) => Response::json(200, &v),
        Err(e) if e.internal => Response::json(500, &json!({"error": "No se pudo completar la operación local. Revisa la configuración e inténtalo otra vez."})),
        Err(e) => Response::json(e.status, &json!({"error": e.msg})),
    }
}
fn handle(req: &mut Request) -> Response {
    let origin = ORIGIN.get().map_or("", |o| o.as_str());
    if req.header("Host") != origin.strip_prefix("http://") {
        return respond(err_st(403, "Host no permitido. Abre la dirección local indicada al iniciar."));
    }
    let target = req.target.clone();
    match req.method.as_str() {
        "GET" => {
            let file = match target.as_str() {
                "/" | "/index.html" => Some(("index.html", "text/html")),
                "/app.js" => Some(("app.js", "text/javascript")),
                "/styles.css" => Some(("styles.css", "text/css")),
                "/vendor/leaflet.js" => Some(("vendor/leaflet.js", "text/javascript")),
                "/vendor/leaflet.css" => Some(("vendor/leaflet.css", "text/css")),
                _ => None,
            };
            match file {
                Some((name, kind)) => match std::fs::read(config::root().join("local").join(name)) {
                    Ok(raw) => Response::new(200, &format!("{kind}; charset=utf-8"), raw),
                    Err(e) => respond(Err(e.into())),
                },
                None => respond(get(&target)),
            }
        }
        "POST" => respond(read_body(req).and_then(|b| post(&target, &b))),
        _ => respond(err_st(501, "Método no disponible.")),
    }
}
fn guarded(req: &mut Request) -> Response {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(req))).unwrap_or_else(|_| respond(Err(Fail::internal("fallo"))));
    res.with(&[
        ("Cache-Control", "no-store"),
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "no-referrer"),
        ("X-Frame-Options", "DENY"),
        ("Content-Security-Policy", "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https://tile.openstreetmap.org https://server.arcgisonline.com; connect-src 'self' https://nominatim.openstreetmap.org; frame-ancestors 'none'; form-action 'self'; base-uri 'none'"),
    ])
}

/// Arranca el panel y todos los ciclos en segundo plano. Solo vuelve si no puede escuchar en esa dirección.
pub fn run(bind: Ipv4Addr, port: u16, notice_port: u16) -> R<()> {
    let listener = TcpListener::bind((bind, port)).map_err(|e| Fail::new(format!("No se pudo escuchar en {bind}:{port}: {e}")))?;
    let origin = ORIGIN.get_or_init(|| format!("http://{bind}:{port}"));
    crate::store::open()?;
    billing_worker::start(billing_worker::context(&GATE, &rb, &snapshot, &refresh))?;
    report(&format!("RecordNet: {origin}"));
    report(&if bind.is_loopback() { "Solo este equipo.".into() } else { format!("Escuchando solo en {bind}: accesible únicamente por la VPN.") });
    every(0.0, |_| 30.0, restore_connection);
    devices::start();
    scheduled_tasks::start();
    alerts::start();
    line_assign::start();
    service_cuts::start();
    notice_page::start(notice_port);
    serve(listener, "RecordNetLocal/1.0", guarded);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    use crate::store::test_db;
    #[test]
    fn clientes_y_velocidad() {
        let accounts = [json!({".id": "*1", "name": "ana", "profile": "p", "service": "pppoe"}), json!({".id": "*2", "name": "Bea", "disabled": "true"}), json!({".id": "*3", "name": "vpn", "service": "l2tp"})];
        let active = [json!({".id": "*A", "name": "ana", "service": "pppoe", "address": "1.1.1.1"}), json!({".id": "*B", "name": "zoe", "service": "pppoe"})];
        let ifaces = |n: i64| [json!({".id": "*F", "name": "<pppoe-ana>", "type": "pppoe-in", "rx-byte": n.to_string(), "tx-byte": (n * 10).to_string()})];
        let profiles = [json!({"name": "p", "rate-limit": "5M/5M"})];
        let first = json!({"clients": build_clients(&accounts, &active, &profiles, &ifaces(1000), &Value::Null, 100.0)});
        let c = build_clients(&accounts, &active, &profiles, &ifaces(2000), &first, 104.0);
        assert_eq!(c.iter().map(|c| s(c, "username")).collect::<Vec<_>>(), ["ana", "zoe", "Bea"]);
        assert_eq!((c[0]["upload_bps"].as_f64(), c[0]["download_bps"].as_f64(), s(&c[0], "rate_limit")), (Some(2000.0), Some(20000.0), "5M/5M"));
        assert_eq!((s(&c[1], "id"), &c[1]["enabled"], &c[1]["edit_version"], &c[2]["enabled"]), ("active:zoe", &Value::Null, &Value::Null, &json!(false)));
        let reset = build_clients(&accounts, &active, &profiles, &ifaces(5), &first, 104.0);
        assert!(reset[0]["upload_bps"].is_null());
    }
    #[test]
    fn parametros() {
        assert_eq!(param("user=ana+mar%C3%ADa&x=", "user").unwrap(), "ana maría");
        assert_eq!(param("user=100%", "user").unwrap(), "100%");
        assert!(param("user=", "user").is_none() && param("", "user").is_none());
    }
    #[test]
    fn firewall() {
        let rb = FakeRb::default()
            .with("ip/firewall/filter", json!([{"chain": "forward", "action": "drop", "src-address-list": "!lan", "in-interface-list": "WAN", "disabled": "true"}]))
            .with("ip/firewall/address-list", json!([{"list": "lan"}, {"list": "lan", "dynamic": "true"}]))
            .with("interface/list", json!([{"name": "WAN", "builtin": "false"}]))
            .with("interface/list/member", json!([{"list": "WAN", "interface": "ether1"}]))
            .with("ppp/profile", json!([{"name": "x", "address-list": "lan"}]));
        let v = firewall_view(&rb).unwrap();
        assert_eq!(v["address_lists"]["lan"], json!({"entries": 2, "disabled": 0, "dynamic": 1, "used_by": ["filter forward drop (deshabilitada)", "perfil PPP x"]}));
        assert_eq!(v["interface_lists"]["WAN"], json!({"members": ["ether1"], "used_by": ["filter forward drop (deshabilitada)"], "builtin": false}));
    }
    #[test]
    fn crea_un_cliente_y_cambia_su_ficha() {
        let (_g, _db) = (devices::TEST_GATE.lock(), test_db());
        LOCAL.lock().router = Some(Arc::new(FakeRb::default().with("ppp/profile", json!([{".id": "*1", "name": "default"}]))));
        let r = client_action("create", &json!({"fields": {"name": "nuevo", "password": "clave12345", "profile": "default", "service": "pppoe"}})).unwrap();
        assert!(r["refresh_error"].is_null(), "{r}");
        let id = r["snapshot"]["clients"][0]["id"].clone();
        contact_action("contact", &json!({"id": id, "phone": "8095551234", "address": "Calle 1", "revision": 0})).unwrap();
        assert_eq!(snapshot().unwrap()["clients"][0]["contact"]["phone"].as_str().map(|p| p.contains("5551234")), Some(true));
        assert!(contact_action("contact", &json!({"id": "*99"})).is_err());
        let mut l = LOCAL.lock();
        (l.router, l.snapshot) = (None, None);
    }
}
