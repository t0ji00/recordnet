//! Tareas programadas: limpieza de ONUs apagadas, reinicio de ONUs y reinicio de la RB.
//!
//! - Todo se crea desactivado y con vista previa.
//! - La limpieza nunca borra más de `max_per_run` por vez, salta las ONUs enlazadas a una cuenta existente (salvo que
//!   se cambie) y no actúa con datos viejos de la OLT.
//! - La siguiente fecha se guarda ANTES de actuar, para que el reinicio de la RB no entre en bucle.
use crate::router::Rb;
use crate::store::{read, row, rows, write};
use crate::util::*;
use crate::{devices, server};
use chrono::{Datelike, Days};
use parking_lot::Mutex;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

const KINDS: [(&str, &str); 3] = [("olt_cleanup", "Eliminar ONUs fuera de línea"), ("rb_reboot", "Reiniciar la RB principal"), ("onu_reboot", "Reiniciar ONUs")];
/// Con datos de la OLT más viejos que esto no se borra nada.
const MAX_OLT_AGE: f64 = 600.0;

fn label(kind: &str) -> Option<&'static str> {
    KINDS.iter().find(|k| k.0 == kind).map(|k| k.1)
}

// ---------------------------------------------------------------- validación y horario
fn within(v: &Value, min: i64, max: i64, msg: &str) -> R<i64> {
    int(v).filter(|n| (min..=max).contains(n)).ok_or_else(|| Fail::new(msg))
}
fn clean_schedule(raw: &Value) -> R<Value> {
    const BAD: &str = "Elige frecuencia y hora válidas.";
    if !raw.is_object() {
        return err("Horario no válido.");
    }
    let freq = s(raw, "freq");
    let minute = raw.get("minute").map_or(Ok(0), |m| within(m, 0, 59, BAD))?;
    let mut out = json!({"freq": freq, "hour": within(&raw["hour"], 0, 23, BAD)?, "minute": minute});
    match freq {
        "daily" => {}
        "weekly" => out["weekday"] = json!(within(&raw["weekday"], 0, 6, "Elige el día de la semana.")?),
        "monthly" => out["day"] = json!(within(&raw["day"], 1, 28, "El día del mes debe estar entre 1 y 28.")?),
        _ => return err(BAD),
    }
    Ok(out)
}
fn clean_targets(raw: &Value, msg: &str) -> R<Vec<String>> {
    let list: Vec<String> = arr(raw).iter().filter_map(|x| x.as_str()).map(|x| x.trim().to_string()).filter(|x| full(re!(r"[\w.:/@-]{1,64}"), x)).collect();
    if raw.as_array().is_none_or(|a| a.len() != list.len()) || list.len() > 300 {
        return err(msg);
    }
    let mut seen = HashSet::new();
    Ok(list.into_iter().filter(|x| seen.insert(x.clone())).collect())
}
pub fn clean_params(kind: &str, raw: &Value) -> R<Value> {
    let or = |k: &str, d: Value| raw.get(k).cloned().unwrap_or(d);
    match kind {
        "olt_cleanup" => {
            let days = within(&or("offline_days", json!(30)), 1, 365, "Los días fuera de línea deben estar entre 1 y 365.")?;
            let cap = within(&or("max_per_run", json!(10)), 1, 50, "El máximo por ejecución debe estar entre 1 y 50.")?;
            let Some(skip) = or("skip_linked", json!(true)).as_bool() else { return err("Opción no válida.") };
            Ok(json!({"offline_days": days, "max_per_run": cap, "skip_linked": skip}))
        }
        "onu_reboot" => {
            let scope = or("scope", json!("all"));
            let scope = scope.as_str().filter(|x| ["all", "pon", "list", "group"].contains(x)).ok_or_else(|| Fail::new("Alcance no válido."))?;
            let group = int(&raw["group"]).filter(|g| *g >= 1);
            if scope == "group" && group.is_none() {
                return err("Elige un grupo de clientes.");
            }
            let pons = or("pons", json!([]));
            let set: BTreeSet<i64> = arr(&pons).iter().filter_map(int).filter(|p| (1..=16).contains(p)).collect();
            if pons.as_array().is_none_or(|a| a.iter().any(|p| !int(p).is_some_and(|p| set.contains(&p)))) {
                return err("Elige PON válidos.");
            }
            let targets = clean_targets(&or("targets", json!([])), "La lista tiene ONUs o usuarios no válidos (máximo 300).")?;
            if scope == "pon" && set.is_empty() {
                return err("Elige al menos un PON.");
            }
            if scope == "list" && targets.is_empty() {
                return err("Marca al menos una ONU o un cliente.");
            }
            let gap = within(&or("spacing", json!(3)), 0, 60, "La pausa entre reinicios debe estar entre 0 y 60 segundos.")?;
            let mut out = json!({"scope": scope, "pons": set, "targets": targets, "spacing": gap});
            if scope == "group" {
                out["group"] = json!(group);
            }
            Ok(out)
        }
        _ => Ok(json!({})),
    }
}
/// Primera fecha programada estrictamente posterior a `after`.
fn next_run(schedule: &Value, after: f64) -> R<f64> {
    let base = at_tz(after).date_naive();
    (0..400)
        .map(|i| base + Days::new(i))
        .filter(|d| match s(schedule, "freq") {
            "weekly" => d.weekday().num_days_from_monday() as i64 == num(schedule, "weekday"),
            "monthly" => d.day() as i64 == num(schedule, "day"),
            _ => true,
        })
        .map(|d| moment(d, num(schedule, "hour") as u32, num(schedule, "minute") as u32))
        .find(|t| *t > after)
        .ok_or_else(|| Fail::new("No se pudo calcular la próxima ejecución."))
}

// ---------------------------------------------------------------- tareas guardadas
fn task(mut r: Value) -> R<Value> {
    for k in ["params", "schedule"] {
        r[k] = serde_json::from_str(s(&r, k))?;
    }
    r["label"] = json!(label(s(&r, "kind")).unwrap_or(s(&r, "kind")));
    Ok(r)
}
pub fn save(body: &Value) -> R<()> {
    let (kind, at) = (s(body, "kind"), now());
    let Some(label) = label(kind) else { return err("Tipo de tarea no válido.") };
    let given = if empty(&body["name"]) { String::new() } else { text(&body["name"]) };
    let name = Some(cut(given.trim(), 80)).filter(|n| !n.is_empty()).unwrap_or(label.into());
    let Some(enabled) = body.get("enabled").map_or(Some(false), |e| e.as_bool()) else { return err("Estado no válido.") };
    let schedule = clean_schedule(&body["schedule"])?;
    let task_params = clean_params(kind, &body["params"])?;
    if let Some(g) = task_params["group"].as_i64() {
        group(g)?;
    }
    let next = if enabled { Some(next_run(&schedule, at)?) } else { None };
    let (task_params, schedule, id) = (task_params.to_string(), schedule.to_string(), &body["id"]);
    write(|c| {
        if id.is_null() {
            c.execute("INSERT INTO scheduled_tasks(kind,name,enabled,params,schedule,next_run,created,updated) VALUES(?1,?2,?3,?4,?5,?6,?7,?7)", params![kind, name, enabled, task_params, schedule, next, at])?;
        } else {
            let n = c.execute("UPDATE scheduled_tasks SET name=?,enabled=?,params=?,schedule=?,next_run=?,updated=? WHERE id=? AND kind=?", params![name, enabled, task_params, schedule, next, at, int(id), kind])?;
            if n == 0 {
                return err_st(404, "La tarea ya no existe.");
            }
        }
        Ok(())
    })
}
pub fn delete(body: &Value) -> R<()> {
    let Some(id) = int(&body["id"]) else { return err("Tarea no válida.") };
    write(|c| {
        c.execute("DELETE FROM scheduled_tasks WHERE id=?", [id])?;
        Ok(())
    })
}
pub fn get(id: &Value) -> R<Value> {
    match read(|c| row(c, "SELECT * FROM scheduled_tasks WHERE id=?", [int(id)]))? {
        Some(r) => task(r),
        None => err_st(404, "La tarea ya no existe."),
    }
}

// ---------------------------------------------------------------- grupos de clientes
fn as_group(mut r: Value) -> R<Value> {
    r["targets"] = serde_json::from_str(s(&r, "targets"))?;
    Ok(r)
}
fn group(id: i64) -> R<Value> {
    match read(|c| row(c, "SELECT * FROM onu_groups WHERE id=?", [id]))? {
        Some(r) => as_group(r),
        None => err_st(404, "El grupo ya no existe."),
    }
}
pub fn save_group(body: &Value) -> R<()> {
    let name = cut(text(&body["name"]).trim(), 60);
    if name.is_empty() {
        return err("Escribe un nombre para el grupo.");
    }
    const BAD: &str = "Marca entre 1 y 300 ONUs o clientes válidos.";
    let targets = clean_targets(&body["targets"], BAD)?;
    if targets.is_empty() {
        return err(BAD);
    }
    let (targets, id, at) = (json!(targets).to_string(), &body["id"], now());
    write(|c| {
        if row(c, "SELECT id FROM onu_groups WHERE name=? COLLATE NOCASE", [&name])?.is_some_and(|r| r["id"] != *id) {
            return err_st(409, "Ya existe un grupo con ese nombre.");
        }
        if id.is_null() {
            c.execute("INSERT INTO onu_groups(name,targets,created,updated) VALUES(?1,?2,?3,?3)", params![name, targets, at])?;
        } else if c.execute("UPDATE onu_groups SET name=?,targets=?,updated=? WHERE id=?", params![name, targets, at, int(id)])? == 0 {
            return err_st(404, "El grupo ya no existe.");
        }
        Ok(())
    })
}
pub fn delete_group(body: &Value) -> R<()> {
    let Some(id) = int(&body["id"]) else { return err("Grupo no válido.") };
    write(|c| {
        let mut users = vec![];
        for r in rows(c, "SELECT name,params FROM scheduled_tasks WHERE kind='onu_reboot'", [])? {
            let p: Value = serde_json::from_str(s(&r, "params"))?;
            if s(&p, "scope") == "group" && num(&p, "group") == id {
                users.push(s(&r, "name").to_string());
            }
        }
        if !users.is_empty() {
            return err_st(409, format!("Lo usan estas tareas: {}. Cámbialas antes de eliminar el grupo.", users.join(", ")));
        }
        c.execute("DELETE FROM onu_groups WHERE id=?", [id])?;
        Ok(())
    })
}

// ---------------------------------------------------------------- qué haría cada tarea
/// ONUs que la limpieza borraría ahora mismo, y las que se saltan y por qué.
pub fn cleanup_candidates(p: &Value, snapshot: &Value) -> R<Value> {
    let (at, olt) = (now(), devices::olt_state());
    let Some(data) = olt.data.filter(|d| !empty(d)) else { return err_st(409, "La OLT no tiene datos. Conéctala primero.") };
    let stale = at - olt.updated_at.unwrap_or(0.0) > MAX_OLT_AGE;
    let accounts: HashSet<&str> = arr(&snapshot["clients"]).iter().filter(|c| c["enabled"] != json!(false)).map(|c| s(c, "username")).collect();
    let mut linked: HashMap<String, Vec<String>> = HashMap::new();
    for (user, onu) in devices::links() {
        if accounts.contains(user.as_str()) {
            linked.entry(onu).or_default().push(user);
        }
    }
    let mut onus: Vec<&Value> = arr(&data["onus"]).iter().filter(|o| !is_true(o, "online")).collect();
    onus.sort_by_key(|o| (num(o, "pon"), num(o, "onu")));
    let limit = num(p, "offline_days") as f64 * 86400.0;
    let (mut ready, mut skipped, mut waiting) = (vec![], vec![], 0);
    for o in onus {
        let since = devices::offline_since(o);
        let clients = linked.remove(s(o, "id")).unwrap_or_default();
        let mut item = json!({"id": o["id"], "mac": o["mac"], "since": since.map(|x| x as i64), "days": since.map(|x| round_n((at - x) / 86400.0, 1)), "clients": clients});
        if since.is_none_or(|x| at - x < limit) {
            waiting += 1;
        } else if is_true(p, "skip_linked") && !clients.is_empty() {
            item["reason"] = json!(format!("Enlazada a {}", clients.join(", ")));
            skipped.push(item);
        } else {
            ready.push(item);
        }
    }
    let over = ready.len().saturating_sub(num(p, "max_per_run") as usize);
    ready.truncate(num(p, "max_per_run") as usize);
    Ok(json!({"ready": ready, "over_limit": over, "skipped": skipped, "waiting": waiting, "stale": stale, "tracking_since": devices::tracking_since().map(|x| x as i64)}))
}
/// ONUs en línea que el reinicio alcanzaría, y las apagadas o no encontradas.
pub fn reboot_targets(p: &Value, snapshot: &Value) -> Value {
    let data = devices::olt_state().data.unwrap_or_default();
    let onus = arr(&data["onus"]);
    let by_id: HashMap<&str, &Value> = onus.iter().map(|o| (s(o, "id"), o)).collect();
    let (mut chosen, mut missing): (Vec<&Value>, Vec<Value>) = Default::default();
    match s(p, "scope") {
        "all" => chosen.extend(onus),
        "pon" => chosen.extend(onus.iter().filter(|o| arr(&p["pons"]).contains(&o["pon"]))),
        scope => {
            let mut targets = p["targets"].clone();
            if scope == "group" {
                match group(num(p, "group")) {
                    Ok(g) => targets = g["targets"].clone(),
                    Err(_) => return json!({"ready": [], "offline": [], "missing": ["(el grupo ya no existe)"]}),
                }
            }
            let by_user: HashMap<String, &str> = arr(&snapshot["clients"]).iter().map(|c| (s(c, "username").to_lowercase(), s(&c["onu"], "id"))).collect();
            for t in arr(&targets) {
                let name = text(t);
                match by_id.get(name.as_str()).or_else(|| by_id.get(by_user.get(&name.to_lowercase())?)) {
                    Some(o) => chosen.push(o),
                    None => missing.push(t.clone()),
                }
            }
        }
    }
    let mut seen = HashSet::new();
    chosen.retain(|o| seen.insert(s(o, "id")));
    let (ready, offline): (Vec<&Value>, Vec<&Value>) = chosen.into_iter().partition(|o| is_true(o, "online"));
    let list = |l: Vec<&Value>| l.into_iter().map(|o| pick(o, &["id", "mac"])).collect::<Vec<_>>();
    json!({"ready": list(ready), "offline": list(offline), "missing": missing})
}

// ---------------------------------------------------------------- ejecución
type Outcome = (&'static str, String, Vec<Value>);
fn detail(item: &Value, result: impl Into<String>) -> Value {
    json!({"onu": item["id"], "mac": item["mac"], "result": result.into()})
}
/// «, 3 apagada(s)», o nada si no hay.
fn extra(n: usize, what: &str) -> String {
    if n > 0 { format!(", {n} {what}") } else { String::new() }
}
fn run_onu_reboot(p: &Value, snapshot: &Value) -> Outcome {
    let plan = reboot_targets(p, snapshot);
    let (ready, offline, missing) = (arr(&plan["ready"]), arr(&plan["offline"]), arr(&plan["missing"]));
    let (mut done, mut details) = (0, vec![]);
    for (i, item) in ready.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(Duration::from_secs(num(p, "spacing") as u64));
        }
        let result = devices::reboot_onu(s(item, "id"));
        done += result.is_ok() as usize;
        details.push(detail(item, result.map_or_else(|e| format!("error: {}", cut(&e.msg, 200)), |_| "reiniciada".into())));
    }
    details.extend(offline.iter().map(|o| detail(o, "fuera de línea, no se reinició")));
    details.extend(missing.iter().map(|t| json!({"onu": t, "result": "no encontrada"})));
    let summary = format!("{done} ONU(s) reiniciada(s){}{}", extra(offline.len(), "apagada(s)"), extra(missing.len(), "no encontrada(s)"));
    let status = if done == ready.len() && missing.is_empty() {
        "ok"
    } else if done > 0 {
        "partial"
    } else {
        "error"
    };
    (status, summary, details)
}
fn run_cleanup(p: &Value, snapshot: &Value) -> R<Outcome> {
    let plan = cleanup_candidates(p, snapshot)?;
    if is_true(&plan, "stale") {
        return err_st(409, "Los datos de la OLT tienen más de 10 minutos; no se borra nada.");
    }
    let ready = arr(&plan["ready"]);
    let (mut done, mut details) = (0, vec![]);
    for (i, item) in ready.iter().enumerate() {
        // La configuración se guarda solo con la última, para no escribir la memoria de la OLT en cada una.
        let result = devices::delete_onu(s(item, "id"), s(item, "id"), i + 1 == ready.len());
        done += result.is_ok() as usize;
        details.push(detail(item, result.map_or_else(|e| format!("error: {}", cut(&e.msg, 200)), |_| "eliminada".into())));
    }
    let summary = format!("{done} ONU(s) eliminada(s){}{}", extra(arr(&plan["skipped"]).len(), "enlazada(s) a clientes se saltaron"), extra(num(&plan, "over_limit") as usize, "quedan para la próxima"));
    Ok((if done == ready.len() { "ok" } else { "partial" }, summary, details))
}
fn run_reboot(rb: Option<&dyn Rb>) -> R<Outcome> {
    let Some(rb) = rb else { return err_st(409, "La RB principal no está conectada.") };
    match rb.mutate("POST", "system/reboot", Some(&json!({}))) {
        Err(e) if e.status == 403 => return err_st(403, "La RB rechazó el reinicio: el usuario de RecordNet necesita el permiso «reboot» (además de «write»)."),
        Err(e) if e.status != 502 => return Err(e),
        _ => {} // al reiniciar, la RB corta la conexión: es lo esperado
    }
    Ok(("ok", "Orden de reinicio enviada a la RB.".into(), vec![]))
}
fn execute(task: &Value, trigger: &str, rb: Option<&dyn Rb>, snapshot: &Value) -> R<()> {
    let (id, at) = (num(task, "id"), now());
    let next = if num(task, "enabled") != 0 { Some(next_run(&task["schedule"], at)?) } else { None };
    let run = write(|c| {
        c.execute("UPDATE scheduled_tasks SET last_run=?,next_run=?,last_status='running' WHERE id=?", params![at, next, id])?;
        c.execute("INSERT INTO scheduled_runs(task_id,started,status,trigger) VALUES(?,?,'running',?)", params![id, at, trigger])?;
        Ok(c.last_insert_rowid())
    })?;
    let p = &task["params"];
    let result = match s(task, "kind") {
        "olt_cleanup" => run_cleanup(p, snapshot),
        "onu_reboot" => Ok(run_onu_reboot(p, snapshot)),
        "rb_reboot" => run_reboot(rb),
        _ => err("Tarea no disponible."),
    };
    let (status, summary, details) = result.unwrap_or_else(|e| ("error", cut(&e.msg, 300), vec![]));
    write(|c| {
        c.execute("UPDATE scheduled_runs SET finished=?,status=?,summary=?,details=? WHERE id=?", params![now(), status, summary, json!(details).to_string(), run])?;
        c.execute("UPDATE scheduled_tasks SET last_status=? WHERE id=?", params![status, id])?;
        Ok(())
    })
}
static RUNNING: Mutex<BTreeSet<i64>> = Mutex::new(BTreeSet::new());
/// Ejecuta en segundo plano (los reinicios en serie pueden tardar minutos).
pub fn run_async(task: Value, trigger: &'static str) -> R<()> {
    let id = num(&task, "id");
    if !RUNNING.lock().insert(id) {
        return err_st(409, "Esta tarea ya se está ejecutando.");
    }
    std::thread::spawn(move || {
        let run = || {
            let (rb, snap) = (server::rb(), server::snapshot().unwrap_or_default());
            execute(&task, trigger, rb.as_deref().map(|r| r as &dyn Rb), &snap)
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
        RUNNING.lock().remove(&id);
    });
    Ok(())
}
fn due(at: f64) -> R<Vec<Value>> {
    read(|c| rows(c, "SELECT * FROM scheduled_tasks WHERE enabled=1 AND next_run IS NOT NULL AND next_run<=? ORDER BY next_run", [at]))?.into_iter().map(task).collect()
}
pub fn start() {
    every(0.0, |_| 30.0, || {
        for t in due(now()).unwrap_or_default() {
            let _ = run_async(t, "programada");
        }
    });
}
pub fn view(snapshot: &Value) -> R<Value> {
    let (tasks, mut runs, groups) = read(|c| {
        Ok((
            rows(c, "SELECT * FROM scheduled_tasks ORDER BY id", [])?,
            rows(c, "SELECT * FROM scheduled_runs ORDER BY id DESC LIMIT 100", [])?,
            rows(c, "SELECT * FROM onu_groups ORDER BY name COLLATE NOCASE", [])?,
        ))
    })?;
    for r in &mut runs {
        r["details"] = serde_json::from_str(s(r, "details")).unwrap_or(json!([]));
    }
    let mut tasks = tasks.into_iter().map(task).collect::<R<Vec<_>>>()?;
    for t in &mut tasks {
        match s(t, "kind") {
            "olt_cleanup" => t["preview"] = cleanup_candidates(&t["params"], snapshot).unwrap_or_else(|e| json!({"error": e.msg})),
            "onu_reboot" => t["preview"] = reboot_targets(&t["params"], snapshot),
            _ => {}
        }
    }
    let kinds: Vec<Value> = KINDS.iter().map(|k| json!({"kind": k.0, "label": k.1, "available": true})).collect();
    Ok(json!({"tasks": tasks, "runs": runs, "groups": groups.into_iter().map(as_group).collect::<R<Vec<_>>>()?, "kinds": kinds, "now": now()}))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    use crate::store::test_db;
    #[test]
    fn proximas_fechas() {
        let at = |d: &str, h, m| moment(date(d).unwrap(), h, m);
        let next = |v: Value, t| next_run(&clean_schedule(&v).unwrap(), t).unwrap();
        assert_eq!(next(json!({"freq": "daily", "hour": 4}), at("2026-12-26", 4, 0)), at("2026-12-27", 4, 0));
        assert_eq!(next(json!({"freq": "daily", "hour": 4, "minute": 30}), at("2026-12-26", 4, 0)), at("2026-12-26", 4, 30));
        // 26/12/2026 es sábado; 0 = lunes
        assert_eq!(next(json!({"freq": "weekly", "hour": 1, "weekday": 0}), at("2026-12-26", 4, 0)), at("2026-12-28", 1, 0));
        assert_eq!(next(json!({"freq": "monthly", "hour": 1, "day": 5}), at("2026-12-26", 4, 0)), at("2027-01-05", 1, 0));
        for bad in [json!({"freq": "daily"}), json!({"freq": "daily", "hour": 24}), json!({"freq": "x", "hour": 1}), json!({"freq": "monthly", "hour": 1, "day": 29}), json!([]), json!({"freq": "daily", "hour": true})] {
            assert!(clean_schedule(&bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn guarda_ejecuta_y_registra() {
        let _db = test_db();
        let day = json!({"freq": "daily", "hour": 4});
        save(&json!({"kind": "rb_reboot", "schedule": day, "enabled": true})).unwrap();
        let t = get(&json!(1)).unwrap();
        assert_eq!((s(&t, "name"), num(&t, "enabled"), due(now()).unwrap().len(), due(now() + 90000.0).unwrap().len()), ("Reiniciar la RB principal", 1, 0, 1));
        let rb = FakeRb::default();
        execute(&t, "manual", Some(&rb), &Value::Null).unwrap();
        assert_eq!(rb.log()[0].1, "system/reboot");
        execute(&t, "manual", None, &Value::Null).unwrap();
        let v = view(&Value::Null).unwrap();
        assert_eq!((s(&v["runs"][0], "status"), s(&v["runs"][1], "status"), s(&v["tasks"][0], "last_status")), ("error", "ok", "error"));
        assert!(save(&json!({"kind": "rb_reboot", "schedule": day, "id": 9})).is_err() && save(&json!({"kind": "x", "schedule": day})).is_err());
        delete(&json!({"id": 1})).unwrap();
        assert!(get(&json!(1)).is_err() && get(&Value::Null).is_err());
    }
    #[test]
    fn grupos() {
        let _db = test_db();
        save_group(&json!({"name": "Zona", "targets": ["ana", " ana ", "0/1:2"]})).unwrap();
        assert_eq!(group(1).unwrap()["targets"], json!(["ana", "0/1:2"]));
        assert_eq!(save_group(&json!({"name": "zona", "targets": ["x"]})).unwrap_err().status, 409);
        save_group(&json!({"id": 1, "name": "ZONA", "targets": ["leo"]})).unwrap();
        assert!(save_group(&json!({"name": "b", "targets": []})).is_err() && save_group(&json!({"name": "b", "targets": ["a b"]})).is_err());
        save(&json!({"kind": "onu_reboot", "schedule": {"freq": "daily", "hour": 1}, "params": {"scope": "group", "group": 1}})).unwrap();
        assert_eq!(delete_group(&json!({"id": 1})).unwrap_err().status, 409);
        assert!(clean_params("onu_reboot", &json!({"scope": "pon", "pons": [17]})).is_err() && clean_params("onu_reboot", &json!({"scope": "list"})).is_err());
        assert_eq!(clean_params("onu_reboot", &json!({"scope": "pon", "pons": [2, 1, 2]})).unwrap()["pons"], json!([1, 2]));
    }
    #[test]
    fn limpieza_y_reinicio_de_onus() {
        let (_g, _db) = (devices::TEST_GATE.lock(), test_db());
        let old = (now() - 40.0 * 86400.0) as i64;
        let onu = |n: i64, on: bool| json!({"id": format!("0/1:{n}"), "pon": 1, "onu": n, "mac": format!("M{n}"), "online": on});
        devices::set_test_state(
            json!({"onus": [onu(3, false), onu(1, true), onu(2, false), onu(4, false), onu(5, false)]}),
            json!({}),
            json!({"ana": {"onu": "0/1:2"}, "baja": {"onu": "0/1:3"}}),
            json!({"0/1:2|M2": old, "0/1:3|M3": old, "0/1:4|M4": old, "0/1:5|M5": now() as i64}),
        );
        let snap = json!({"clients": [{"username": "ana", "enabled": true, "onu": {"id": "0/1:1"}}, {"username": "baja", "enabled": false}]});
        let v = cleanup_candidates(&clean_params("olt_cleanup", &json!({"max_per_run": 1})).unwrap(), &snap).unwrap();
        assert_eq!((s(&v["ready"][0], "id"), num(&v, "over_limit"), num(&v, "waiting"), &v["stale"]), ("0/1:3", 1, 1, &json!(false)));
        assert_eq!((s(&v["skipped"][0], "reason"), v["ready"][0]["days"].as_f64()), ("Enlazada a ana", Some(40.0)));
        let v = reboot_targets(&json!({"scope": "list", "targets": ["ANA", "0/1:1", "0/1:4", "nadie"]}), &snap);
        assert_eq!(v, json!({"ready": [{"id": "0/1:1", "mac": "M1"}], "offline": [{"id": "0/1:4", "mac": "M4"}], "missing": ["nadie"]}));
        assert_eq!(arr(&reboot_targets(&json!({"scope": "pon", "pons": [1]}), &snap)["offline"]).len(), 4);
    }
}
