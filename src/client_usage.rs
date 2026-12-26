//! Consumo y caídas de cada cliente: gráfica corta en memoria, total diario guardado y causa probable de cada caída.
//!
//! Se alimenta de la lectura de interfaces PPPoE que ya se hace cada 2 s, así que no añade consultas a la RB.
use crate::store::{read, rows, write};
use crate::util::*;
use chrono::{Local, TimeZone};
use parking_lot::Mutex;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// 90 muestras de 2 s = 3 minutos de gráfica.
const HIST: usize = 90;
/// En la lista se envían los últimos 60 s.
const SPARK: usize = 30;
const FLUSH_SECONDS: f64 = 60.0;
const KEEP_DAYS: f64 = 400.0;
const DAY: f64 = 86400.0;

/// bajada, subida (bytes) y sus picos (bit/s)
type Totals = [i64; 4];
#[derive(Default)]
struct State {
    hist: HashMap<String, VecDeque<(i64, i64, i64)>>,
    day: String,
    today: HashMap<String, Totals>,
    pending: HashMap<(String, String), Totals>,
    flushed: f64,
    pruned: String,
}
static STATE: std::sync::LazyLock<Mutex<State>> = std::sync::LazyLock::new(Default::default);

fn day_of(t: f64) -> String {
    local_time(t, "%Y-%m-%d")
}
fn add(a: &mut Totals, b: &Totals) {
    *a = [a[0] + b[0], a[1] + b[1], a[2].max(b[2]), a[3].max(b[3])];
}
fn totals(r: &Value) -> Totals {
    ["down_bytes", "up_bytes", "peak_down", "peak_up"].map(|k| num(r, k))
}
fn load_day(day: &str) -> HashMap<String, Totals> {
    let r = read(|c| rows(c, "SELECT username,down_bytes,up_bytes,peak_down,peak_up FROM client_usage WHERE day=?", [day]));
    r.unwrap_or_default().iter().map(|r| (s(r, "username").to_string(), totals(r))).collect()
}
fn flush(st: &mut State, at: f64) {
    let pending = std::mem::take(&mut st.pending);
    st.flushed = at;
    if pending.is_empty() {
        return;
    }
    let today = day_of(at);
    let prune = st.pruned != today;
    let saved = write(|con| {
        let mut q = con.prepare("INSERT INTO client_usage(username,day,down_bytes,up_bytes,peak_down,peak_up) VALUES(?,?,?,?,?,?) ON CONFLICT(username,day) DO UPDATE SET down_bytes=down_bytes+excluded.down_bytes,up_bytes=up_bytes+excluded.up_bytes,peak_down=max(peak_down,excluded.peak_down),peak_up=max(peak_up,excluded.peak_up)")?;
        for ((u, d), v) in &pending {
            q.execute(params![u, d, v[0], v[1], v[2], v[3]])?;
        }
        if prune {
            let old = at - KEEP_DAYS * DAY;
            con.execute("DELETE FROM client_usage WHERE day<?", [day_of(old)])?;
            con.execute("DELETE FROM client_drops WHERE at<?", [old])?;
            con.execute("DELETE FROM client_actions WHERE at<?", [old])?;
        }
        Ok(())
    });
    if saved.is_ok() {
        st.pruned = today;
    } else {
        // Base ocupada: se reintenta en el próximo minuto sin perder lo acumulado.
        for (k, v) in pending {
            add(st.pending.entry(k).or_default(), &v);
        }
    }
}
/// Una muestra de un cliente: bytes desde la anterior y velocidad en bit/s.
pub fn record(user: &str, at: f64, down_bytes: i64, up_bytes: i64, down_bps: i64, up_bps: i64) {
    if down_bytes < 0 || up_bytes < 0 {
        return;
    }
    let mut st = STATE.lock();
    let day = day_of(at);
    if st.day != day {
        flush(&mut st, at);
        st.today = load_day(&day);
        st.day = day.clone();
    }
    let h = st.hist.entry(user.to_string()).or_default();
    if h.len() == HIST {
        h.pop_front();
    }
    h.push_back((at as i64, down_bps, up_bps));
    let v = [down_bytes, up_bytes, down_bps, up_bps];
    add(st.today.entry(user.to_string()).or_default(), &v);
    add(st.pending.entry((user.to_string(), day)).or_default(), &v);
}
pub fn maybe_flush(at: f64) {
    let mut st = STATE.lock();
    if at - st.flushed >= FLUSH_SECONDS {
        flush(&mut st, at);
    }
    // Quita la gráfica de quien lleva más de 10 minutos sin datos.
    st.hist.retain(|_, h| h.back().is_some_and(|x| at - x.0 as f64 <= 600.0));
}
pub fn flush_now() {
    flush(&mut STATE.lock(), now());
}
/// Para la lista en vivo: velocidad de los últimos 60 s y consumo de hoy.
pub fn live_extra() -> Value {
    let at = now();
    let day = day_of(at);
    let st = STATE.lock();
    let spark: HashMap<&String, Vec<[i64; 2]>> = st
        .hist
        .iter()
        .filter(|(_, h)| h.back().is_some_and(|x| at - (x.0 as f64) < 30.0))
        .map(|(u, h)| (u, h.iter().skip(h.len().saturating_sub(SPARK)).map(|x| [x.1, x.2]).collect()))
        .collect();
    let today: HashMap<&String, [i64; 2]> = st.today.iter().filter(|_| st.day == day).map(|(u, v)| (u, [v[0], v[1]])).collect();
    json!({"spark": spark, "today": today, "day": day})
}
/// Detalle de un cliente: gráfica de 3 minutos, consumo de hoy y de los últimos 30 días, y sus caídas.
pub fn usage_view(user: &str, onu_users: &HashSet<String>) -> Value {
    const DAYS: i64 = 30;
    let at = now();
    let (key, since) = (day_of(at), day_of(at - (DAYS - 1) as f64 * DAY));
    let (hist, today, pending) = {
        let st = STATE.lock();
        let hist: Vec<_> = st.hist.get(user).into_iter().flatten().copied().collect();
        let today = st.today.get(user).copied().filter(|_| st.day == key).unwrap_or_default();
        let pending: Vec<_> = st.pending.iter().filter(|((u, _), _)| u == user).map(|((_, d), v)| (d.clone(), *v)).collect();
        (hist, today, pending)
    };
    let saved = read(|c| rows(c, "SELECT day,down_bytes,up_bytes,peak_down,peak_up FROM client_usage WHERE username=? AND day>=?", [user, &since])).unwrap_or_default();
    let mut by_day: HashMap<String, Totals> = saved.iter().map(|r| (s(r, "day").to_string(), totals(r))).collect();
    for (d, v) in pending.iter().filter(|(d, _)| *d >= since && *d != key) {
        add(by_day.entry(d.clone()).or_default(), v);
    }
    by_day.insert(key, today);
    let one = |v: &Totals| json!({"down": v[0], "up": v[1], "peak_down": v[2], "peak_up": v[3]});
    let days: Vec<Value> = (0..DAYS)
        .rev()
        .map(|i| {
            let d = day_of(at - i as f64 * DAY);
            merge(&json!({"day": d}), &one(&by_day.get(&d).copied().unwrap_or_default()))
        })
        .collect();
    let avg = (!hist.is_empty()).then(|| round0(hist.iter().map(|x| x.1).sum::<i64>() as f64 / hist.len() as f64));
    let mut drops = json!({});
    for n in [1, 7, 30] {
        drops[n.to_string()] = drop_counts(n, at, Some(user)).remove(user).unwrap_or(json!({"pppoe": 0, "onu": 0, "down_seconds": 0}));
    }
    let mut recent = explain_drops(at - 30.0 * DAY, Some(user), onu_users).unwrap_or_default();
    recent.truncate(20);
    json!({"user": user, "hist": hist, "seconds": 2, "today": one(&today), "avg_down": avg, "max_down": hist.iter().map(|x| x.1).max(), "days": days,
        "drops": drops, "recent_drops": recent.iter().map(|d| d.json(true)).collect::<Vec<_>>()})
}

// ---------------------------------------------------------------- caídas
/// Registra una caída ('pppoe' = se cerró la sesión; 'onu' = la ONU se apagó o perdió la fibra).
/// Con `back_at` (reconectó en el mismo intervalo) queda cerrada de una vez.
pub fn went_down(user: &str, kind: &str, at: f64, back_at: Option<f64>) {
    let _ = write(|con| {
        con.execute("INSERT INTO client_drops(username,kind,at,back_at) SELECT ?1,?2,?3,?4 WHERE ?4 IS NOT NULL OR NOT EXISTS(SELECT 1 FROM client_drops WHERE username=?1 AND kind=?2 AND back_at IS NULL)", params![user, kind, at, back_at])?;
        Ok(())
    });
}
pub fn came_back(user: &str, kind: &str, at: f64) {
    let _ = write(|con| {
        con.execute("UPDATE client_drops SET back_at=? WHERE id=(SELECT id FROM client_drops WHERE username=? AND kind=? AND back_at IS NULL ORDER BY at DESC LIMIT 1)", params![at, user, kind])?;
        Ok(())
    });
}
pub fn came_back_many(users: &[String], kind: &str, at: f64) {
    let _ = write(|con| {
        let mut q = con.prepare("UPDATE client_drops SET back_at=? WHERE username=? AND kind=? AND back_at IS NULL")?;
        for u in users {
            q.execute(params![at, u, kind])?;
        }
        Ok(())
    });
}
/// Anota que la desconexión la provocó el panel ('disconnect', 'service' o 'reboot').
pub fn note_action(target: &str, action: &str) {
    let _ = write(|con| {
        con.execute("INSERT INTO client_actions(target,action,at) VALUES(?,?,?)", params![target, action, now()])?;
        Ok(())
    });
}
/// Inicio del día (hora local) de hace `back` días.
fn day_start(back: i64, at: f64) -> f64 {
    let midnight = Local.timestamp_opt(at as i64, 0).earliest().and_then(|d| Local.from_local_datetime(&d.date_naive().and_hms_opt(0, 0, 0)?).earliest());
    midnight.map_or(at, |d| d.timestamp() as f64) - back as f64 * DAY
}
/// Caídas por cliente en los últimos `days` días (hoy incluido).
fn drop_counts(days: i64, at: f64, user: Option<&str>) -> HashMap<String, Value> {
    let found = read(|c| rows(c, "SELECT username,kind,COUNT(*) AS n,SUM(COALESCE(back_at,?1)-at) AS secs FROM client_drops WHERE at>=?2 AND (?3 IS NULL OR username=?3) GROUP BY username,kind", params![at, day_start(days - 1, at), user]));
    let mut out = HashMap::new();
    for r in found.unwrap_or_default() {
        let d = out.entry(s(&r, "username").to_string()).or_insert(json!({"pppoe": 0, "onu": 0, "down_seconds": 0}));
        d[s(&r, "kind")] = r["n"].clone();
        if s(&r, "kind") == "pppoe" {
            d["down_seconds"] = json!(round0(r["secs"].as_f64().unwrap_or(0.0)));
        }
    }
    out
}
/// Guarda el motivo de la OLT en la última caída de fibra: (usuario, motivo, volvió a las).
/// La OLT solo recuerda la última caída, así que la hora de regreso debe coincidir.
pub fn set_onu_reasons(items: &[(String, String, Option<f64>)]) {
    let _ = write(|con| {
        let last = rows(con, "SELECT d.id,d.username,d.back_at,d.reason FROM client_drops d JOIN (SELECT MAX(id) AS id FROM client_drops WHERE kind='onu' GROUP BY username) x ON x.id=d.id WHERE d.reason IS NULL", [])?;
        let last: HashMap<&str, &Value> = last.iter().map(|r| (s(r, "username"), r)).collect();
        for (user, reason, back) in items.iter().filter(|i| !i.1.is_empty()) {
            let Some(r) = last.get(user.as_str()) else { continue };
            let same = match (r["back_at"].as_f64(), back) {
                (None, None) => true,
                (Some(a), Some(b)) => (a - b).abs() <= 120.0,
                _ => false,
            };
            if same {
                con.execute("UPDATE client_drops SET reason=? WHERE id=?", params![reason, num(r, "id")])?;
            }
        }
        Ok(())
    });
}

/// Tantos clientes caídos a la vez se consideran un corte general.
const MASS_CLIENTS: usize = 10;
const MASS_SECONDS: f64 = 90.0;
fn label(cause: &str) -> &'static str {
    match cause {
        "panel" => "Hecho desde RecordNet",
        "power" => "Sin corriente",
        "fiber" => "Fibra o ONU sin respuesta",
        "router" => "Router del cliente",
        "network" => "Corte general de red",
        "session" => "Sesión cerrada",
        _ => "Motivo no registrado",
    }
}
fn olt_cause(reason: Option<&str>) -> Option<&'static str> {
    match reason? {
        "" => None,
        "Dying_gasp" => Some("power"),
        "TIMEOUT" => Some("fiber"),
        "OLT-init" => Some("network"),
        _ => Some("unknown"),
    }
}
#[derive(Clone)]
struct Drop {
    user: String,
    kind: String,
    at: f64,
    back_at: Option<f64>,
    reason: Option<String>,
}
struct Explained {
    drop: Drop,
    cause: &'static str,
    together: usize,
    text: String,
}
impl Explained {
    fn json(&self, full: bool) -> Value {
        let mut v = json!({"at": self.drop.at, "back_at": self.drop.back_at, "cause": self.cause, "label": label(self.cause), "together": self.together, "text": self.text});
        if full {
            v["user"] = json!(self.drop.user);
            v["kind"] = json!(self.drop.kind);
        }
        v
    }
}
fn near(list: &[Drop], at: f64) -> &[Drop] {
    &list[list.partition_point(|d| d.at < at - MASS_SECONDS)..list.partition_point(|d| d.at <= at + MASS_SECONDS)]
}
/// Causa probable de una caída: (causa, clientes afectados a la vez, explicación).
fn describe(d: &Drop, onu: Option<&Drop>, actions: &HashMap<String, Vec<(String, f64)>>, sessions: &[Drop], onus: &[Drop], onu_users: &HashSet<String>) -> (&'static str, usize, String) {
    for (action, when) in actions.get(&d.user).into_iter().flatten() {
        if (-15.0..=60.0).contains(&(d.at - when)) {
            let text = match action.as_str() {
                "disconnect" => "La sesión se desconectó desde RecordNet.",
                "reboot" => "La ONU se reinició desde RecordNet.",
                _ => "RecordNet cerró la sesión para aplicar un corte, una reactivación o un cambio de servicio.",
            };
            return ("panel", 1, text.into());
        }
    }
    let cause = onu.and_then(|o| olt_cause(o.reason.as_deref()));
    let together = near(sessions, d.at).iter().map(|x| &x.user).collect::<HashSet<_>>().len();
    if together >= MASS_CLIENTS {
        let around = near(onus, d.at);
        let known: Vec<&str> = around.iter().filter_map(|x| olt_cause(x.reason.as_deref())).collect();
        let (cause, text) = if cause == Some("power") || cause.is_none() && known.iter().filter(|c| **c == "power").count() * 2 > known.len() {
            ("power", "Los equipos se quedaron sin corriente: apagón en la zona.")
        } else if cause == Some("fiber") {
            ("fiber", "La OLT dejó de ver las ONUs sin aviso de apagado: revisar fibra troncal o PON.")
        } else if around.len() * 2 < together {
            ("network", "Las ONUs siguieron encendidas: revisar RB, OLT o el enlace entre ellas.")
        } else {
            ("unknown", "Las ONUs también se apagaron; el motivo exacto no quedó registrado.")
        };
        return (cause, together, format!("Corte general: {together} clientes cayeron a la vez. {text}"));
    }
    let (cause, text) = match (onu, cause) {
        (Some(_), Some("power")) => ("power", "Su ONU se quedó sin corriente: se fue la luz, la desenchufaron o la reiniciaron."),
        (Some(_), Some("fiber")) => ("fiber", "La OLT dejó de ver la ONU sin aviso de apagado: posible fibra doblada, conector sucio o ONU trabada."),
        (Some(_), Some("network")) => ("network", "La OLT reinició el enlace con la ONU."),
        (Some(_), _) => ("unknown", "La ONU se apagó o perdió la fibra; la OLT no dejó un motivo claro."),
        (None, _) if !onu_users.contains(&d.user) => ("session", "Se cerró la sesión. Este cliente no tiene ONU en la OLT, así que no se puede saber si fue luz, enlace o router."),
        _ => ("router", "La fibra siguió encendida: el router se reinició, se trabó o perdió la sesión."),
    };
    (cause, 1, text.into())
}
/// Caídas desde `since` con su causa, de la más reciente a la más vieja.
/// La caída de la ONU y la de la sesión que provoca se muestran como una sola.
fn explain_drops(since: f64, user: Option<&str>, onu_users: &HashSet<String>) -> R<Vec<Explained>> {
    let (found, acts) = read(|c| {
        Ok((
            rows(c, "SELECT username,kind,at,back_at,reason FROM client_drops WHERE at>=? ORDER BY at", [since - 600.0])?,
            rows(c, "SELECT target,action,at FROM client_actions WHERE at>=? ORDER BY at", [since - 600.0])?,
        ))
    })?;
    let mut actions: HashMap<String, Vec<(String, f64)>> = HashMap::new();
    for a in &acts {
        actions.entry(s(a, "target").into()).or_default().push((s(a, "action").into(), a["at"].as_f64().unwrap_or(0.0)));
    }
    let all = found.iter().map(|r| Drop { user: s(r, "username").into(), kind: s(r, "kind").into(), at: r["at"].as_f64().unwrap_or(0.0), back_at: r["back_at"].as_f64(), reason: r["reason"].as_str().map(Into::into) });
    let (onus, sessions): (Vec<Drop>, Vec<Drop>) = all.partition(|d| d.kind == "onu");
    let mut by_user: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, o) in onus.iter().enumerate() {
        by_user.entry(&o.user).or_default().push(i);
    }
    let wanted = |d: &Drop| d.at >= since && user.is_none_or(|u| u == d.user);
    let explain = |d: &Drop, onu: Option<&Drop>| {
        let (cause, together, text) = describe(d, onu, &actions, &sessions, &onus, onu_users);
        Explained { drop: d.clone(), cause, together, text }
    };
    let (mut used, mut out) = (HashSet::new(), vec![]);
    for d in &sessions {
        let onu = by_user.get(d.user.as_str()).into_iter().flatten().rev().copied().find(|i| {
            let o = &onus[*i];
            !used.contains(i) && ((-60.0..=180.0).contains(&(d.at - o.at)) || o.at <= d.at && o.back_at.is_none_or(|b| d.at <= b + 30.0))
        });
        used.extend(onu);
        if wanted(d) {
            out.push(explain(d, onu.map(|i| &onus[i])));
        }
    }
    out.extend(onus.iter().enumerate().filter(|(i, o)| !used.contains(i) && wanted(o)).map(|(_, o)| explain(o, Some(o))));
    out.sort_by(|a, b| b.drop.at.total_cmp(&a.drop.at));
    Ok(out)
}
/// Consumo de cada cliente en los últimos `days` días (hoy incluido): [bajada, subida] en bytes.
fn usage_totals(days: i64, at: f64) -> BTreeMap<String, [i64; 2]> {
    let (today, since) = (day_of(at), day_of(day_start(days - 1, at) + 3600.0));
    let saved = read(|c| rows(c, "SELECT username,SUM(down_bytes) AS d,SUM(up_bytes) AS u FROM client_usage WHERE day>=? AND day<? GROUP BY username", [&since, &today])).unwrap_or_default();
    let mut out: BTreeMap<String, [i64; 2]> = saved.iter().map(|r| (s(r, "username").to_string(), [num(r, "d"), num(r, "u")])).collect();
    let st = STATE.lock();
    let now_today = st.today.iter().filter(|_| st.day == today);
    let earlier = st.pending.iter().filter(|((_, d), _)| *d >= since && *d < today).map(|((u, _), v)| (u, v));
    for (u, v) in now_today.chain(earlier) {
        let cur = out.entry(u.clone()).or_default();
        *cur = [cur[0] + v[0], cur[1] + v[1]];
    }
    out
}
pub fn summary(usage_days: i64, drop_days: i64, onu_users: &HashSet<String>) -> Value {
    let at = now();
    let mut causes = json!({});
    for d in explain_drops(day_start(drop_days - 1, at), None, onu_users).unwrap_or_default() {
        let user = &d.drop.user;
        if causes.get(user).is_none() {
            causes[user] = json!({"last": d.json(false), "causes": {}});
        }
        let n = &mut causes[user]["causes"][label(d.cause)];
        *n = json!(n.as_i64().unwrap_or(0) + 1);
    }
    json!({"usage_days": usage_days, "drop_days": drop_days, "usage": usage_totals(usage_days, at), "drops": drop_counts(drop_days, at, None), "causes": causes})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_db;
    fn users(list: &[&str]) -> HashSet<String> {
        list.iter().map(|u| u.to_string()).collect()
    }
    #[test]
    fn suma_y_guarda_el_consumo() {
        let _db = test_db();
        let at = now();
        let user = format!("ana-{}", uuid4());
        record(&user, at - 2.0, 1000, 100, 4000, 400);
        record(&user, at, 3000, 100, 12000, 400);
        record(&user, at, -5, 0, 0, 0);
        flush_now();
        let v = usage_view(&user, &users(&[]));
        assert_eq!(v["today"], json!({"down": 4000, "up": 200, "peak_down": 12000, "peak_up": 400}));
        assert_eq!((v["avg_down"].as_i64(), v["max_down"].as_i64(), arr(&v["days"]).len()), (Some(8000), Some(12000), 30));
        let saved = read(|c| rows(c, "SELECT down_bytes,peak_down FROM client_usage WHERE username=?", [&user])).unwrap();
        assert_eq!(saved, [json!({"down_bytes": 4000, "peak_down": 12000})]);
        assert_eq!(live_extra()["today"][&user], json!([4000, 200]));
    }
    #[test]
    fn explica_las_caidas() {
        let _db = test_db();
        let t = now() - 5000.0;
        went_down("luz", "onu", t, None);
        went_down("luz", "onu", t + 1.0, None);
        went_down("luz", "pppoe", t + 40.0, Some(t + 300.0));
        came_back("luz", "onu", t + 200.0);
        set_onu_reasons(&[("luz".into(), "Dying_gasp".into(), Some(t + 230.0)), ("luz".into(), "TIMEOUT".into(), None)]);
        went_down("router", "pppoe", t + 1000.0, Some(t + 1030.0));
        went_down("sin", "pppoe", t + 2000.0, None);
        write(|c| Ok(c.execute("INSERT INTO client_actions VALUES('panel','disconnect',?)", [t + 2990.0])?)).unwrap();
        went_down("panel", "pppoe", t + 3000.0, None);
        let all = explain_drops(t - 1.0, None, &users(&["luz", "router", "panel"])).unwrap();
        assert_eq!(all.iter().map(|d| (d.drop.user.as_str(), d.cause)).collect::<Vec<_>>(), [("panel", "panel"), ("sin", "session"), ("router", "router"), ("luz", "power")]);
        assert_eq!(drop_counts(30, now(), Some("luz"))["luz"], json!({"pppoe": 1, "onu": 1, "down_seconds": 260}));
    }
    #[test]
    fn reconoce_un_corte_general() {
        let _db = test_db();
        let t = now() - 5000.0;
        for i in 0..12 {
            went_down(&format!("c{i}"), "pppoe", t + i as f64, Some(t + 100.0));
        }
        let sum = summary(1, 30, &users(&[]));
        assert_eq!(sum["causes"]["c3"]["last"]["cause"], "network");
        assert_eq!(sum["causes"]["c3"]["last"]["together"], 12);
        assert_eq!(sum["causes"]["c3"]["causes"], json!({"Corte general de red": 1}));
    }
}
