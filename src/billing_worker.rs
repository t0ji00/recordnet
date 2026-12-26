//! Ciclo de facturación: facturas, mensajes y cortes. Solo trabaja mientras RecordNet está abierto.
use crate::router::Rb;
use crate::util::*;
use crate::{billing, plan_catalog, suspension_plan, whatsapp_sender as wa};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::Arc;

/// (último ciclo, último error)
static LAST: Mutex<(Option<f64>, &str)> = Mutex::new((None, ""));

/// Acceso a la RB conectada y a sus datos.
pub struct Ctx<'a> {
    pub gate: &'a Mutex<()>,
    pub rb: &'a (dyn Fn() -> Option<Arc<dyn Rb>> + Sync),
    pub snapshot: &'a (dyn Fn() -> Option<Arc<Value>> + Sync),
    /// Consulta la RB y guarda los datos nuevos.
    pub refresh: &'a (dyn Fn(&dyn Rb) -> R<Arc<Value>> + Sync),
    pub send: &'a (dyn Fn(&Value, &Value) -> R<String> + Sync),
    pub can_send: &'a (dyn Fn() -> bool + Sync),
}
pub fn status() -> Value {
    let last = LAST.lock();
    json!({"last_tick": last.0, "last_error": last.1})
}
fn on(cfg: &Value, k: &str) -> bool {
    cfg[k] == json!(true)
}
pub fn tick(ctx: &Ctx) -> R<()> {
    {
        let _g = ctx.gate.lock();
        billing::sync_zones((ctx.snapshot)().as_deref())?;
    }
    let cfg = billing::settings()?;
    *LAST.lock() = (Some(now()), "");
    if on(&cfg, "automation_enabled") || on(&cfg, "invoicing_enabled") {
        let _g = ctx.gate.lock();
        if let Some(snap) = (ctx.snapshot)() {
            billing::generate(&snap, today(), false)?;
        }
    }
    if on(&cfg, "automation_enabled") {
        billing::plan_notifications(today())?;
        billing::plan_cuts(now())?;
    }
    for _ in 0..10 {
        let _g = ctx.gate.lock();
        let cfg = billing::settings()?;
        if !on(&cfg, "whatsapp_enabled") || !(ctx.can_send)() {
            break;
        }
        let Some(job) = billing::next_message(now())? else { break };
        match (ctx.send)(&job, &cfg) {
            Ok(id) => billing::finish_message(&job, "sent", Some(&id), None)?,
            Err(e) if e.internal => billing::finish_message(&job, "unknown", None, Some("No se pudo confirmar el envío; verifica antes de reintentar."))?,
            Err(e) => billing::finish_message(&job, if e.unknown { "unknown" } else { "failed" }, None, Some(&e.msg))?,
        }
    }
    for _ in 0..5 {
        let _g = ctx.gate.lock();
        let Some(rb) = (ctx.rb)() else { break };
        let cfg = billing::settings()?;
        let cuts = on(&cfg, "automation_enabled") && on(&cfg, "whatsapp_enabled") && (ctx.can_send)();
        let Some(job) = billing::next_action(rb.host(), cuts)? else { break };
        if s(&job, "kind") == "restore" && billing::other_overdue(&job)? {
            billing::finish_action(&job, "waiting_payment", Some("Quedan facturas vencidas pendientes de pago."), None)?;
            continue;
        }
        let mut original = job["original_plan_id"].as_str().map(String::from);
        if act(ctx, &*rb, &job, &mut original).is_err() {
            billing::finish_action(&job, "unknown", Some("No se confirmó la operación completa. Revisa el cliente en la RB antes de reintentar."), original.as_deref())?;
        }
    }
    Ok(())
}
fn act(ctx: &Ctx, rb: &dyn Rb, job: &Value, original: &mut Option<String>) -> R<()> {
    let fresh = (ctx.refresh)(rb)?;
    let Some(client) = arr(&fresh["clients"]).iter().find(|c| c["id"] == job["client_id"]) else { return err("El cliente no aparece en la RB; requiere revisión.") };
    let suspended = !empty(&client["suspended"]);
    let cut = s(job, "kind") == "cut";
    let target = if cut {
        if suspended {
            return err("La cuenta ya estaba suspendida fuera de esta acción. Revisa antes de reintentar.");
        }
        *original = client["commercial_plan"]["plan_id"].as_str().map(String::from);
        if original.as_ref().is_none_or(|o| o.is_empty() || o == suspension_plan::PLAN_ID) {
            return err("No se pudo identificar el plan para restaurarlo después.");
        }
        suspension_plan::plan(rb.host())
    } else {
        if !suspended {
            return billing::finish_action(job, "done", None, None);
        }
        if s(&client["commercial_plan"], "binding_kind") != "suspension" {
            return err("El estado del cliente cambió manualmente; requiere revisión.");
        }
        let all = plan_catalog::catalog()?;
        let found = arr(&all["plans"]).iter().find(|p| p["id"].as_str() == original.as_deref() && s(p, "host") == rb.host() && !empty(&p["active"]));
        found.cloned().ok_or_else(|| Fail::new("El plan original ya no está activo. Restaura el servicio desde la ficha del cliente."))?
    };
    // Se anota antes de escribir en la RB: si se interrumpe, queda como «sin confirmar».
    billing::finish_action(job, "running", None, original.as_deref())?;
    billing::change_plan(rb, client, &target)?;
    (ctx.refresh)(rb)?;
    billing::finish_action(job, "done", None, original.as_deref())?;
    if cut {
        billing::queue_cut_notice(num(job, "invoice_id"))?;
    }
    Ok(())
}
pub fn start(ctx: Ctx<'static>) -> R<()> {
    billing::recover_interrupted()?;
    every(0.0, |_| 30.0, move || {
        if tick(&ctx).is_err() {
            LAST.lock().1 = "El ciclo no se completó. Revisa la configuración y los registros de facturación.";
        }
    });
    Ok(())
}
pub fn context(gate: &'static Mutex<()>, rb: &'static (dyn Fn() -> Option<Arc<dyn Rb>> + Sync), snapshot: &'static (dyn Fn() -> Option<Arc<Value>> + Sync), refresh: &'static (dyn Fn(&dyn Rb) -> R<Arc<Value>> + Sync)) -> Ctx<'static> {
    Ctx { gate, rb, snapshot, refresh, send: &wa::send, can_send: &wa::ready }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::fake::FakeRb;
    use crate::store::{read, rows, test_db, write};
    #[test]
    fn corta_y_restaura_con_la_rb_falsa() {
        let _db = test_db();
        let filters = json!([
            {".id": "*1", "chain": "forward", "action": "drop", "src-address-list": suspension_plan::LIST, "comment": "RecordNet No Internet SRC"},
            {".id": "*2", "chain": "forward", "action": "drop", "dst-address-list": suspension_plan::LIST, "comment": "RecordNet No Internet DST"}]);
        let secret = json!({".id": "*A", "name": "ana", "profile": "30M", "service": "pppoe", "disabled": "false"});
        let rb = Arc::new(FakeRb::default().with("ip/firewall/filter", filters).with("ppp/profile", json!([{".id": "*P", "name": "30M"}])).with("ppp/secret", json!([secret])));
        write(|c| {
            c.execute("INSERT INTO plans VALUES('p1','Hogar','router.example','30M',150000,'DOP',1,1,0)", [])?;
            c.execute("INSERT INTO suspension_hosts VALUES('router.example')", [])?;
            c.execute("INSERT INTO invoices(host,client_id,username,customer_name,phone,period,due_date,cut_date,notice_date,amount_cents,currency,plan_id,plan_name,created) VALUES('router.example','*A','ana','Ana','18095550123','2026-01','2026-01-15','2026-01-21','2026-01-13',150000,'DOP','p1','Hogar',0)", [])?;
            Ok(())
        })
        .unwrap();
        plan_catalog::assign("router.example", "*A", "ana", &json!({"id": "p1", "profile": "30M", "price_cents": 150000, "currency": "DOP"})).unwrap();
        let snap = |rb: &dyn Rb| -> R<Arc<Value>> {
            let sec = rb.get("ppp/secret", &[])?;
            let clients: Vec<Value> = sec.iter().map(|x| json!({"id": x[".id"], "username": x["name"], "profile": x["profile"], "source": "PPP Secrets", "enabled": true, "edit_version": crate::client_management::version(x)})).collect();
            let mut v = json!({"host": "router.example", "clients": clients});
            plan_catalog::enrich(&mut v)?;
            Ok(Arc::new(v))
        };
        let gate = Mutex::new(());
        let conn = rb.clone();
        let get = move || Some(conn.clone() as Arc<dyn Rb>);
        let ctx = Ctx { gate: &gate, rb: &get, snapshot: &|| None, refresh: &snap, send: &|_, _| Ok("m1".into()), can_send: &|| false };
        billing::request_cut(&json!({"invoice_id": 1})).unwrap();
        assert!(billing::request_cut(&json!({"invoice_id": 1})).is_err());
        tick(&ctx).unwrap();
        let actions = || read(|c| rows(c, "SELECT kind,status,error FROM billing_actions ORDER BY id", [])).unwrap();
        assert_eq!(actions(), [json!({"kind": "cut", "status": "done", "error": null})]);
        assert_eq!(rb.get("ppp/secret", &[]).unwrap()[0]["profile"], suspension_plan::variant_name("30M").as_str());
        billing::record_payment(&json!({"invoice_id": 1, "method": "cash"})).unwrap();
        tick(&ctx).unwrap();
        assert_eq!(actions()[1], json!({"kind": "restore", "status": "done", "error": null}));
        assert_eq!(rb.get("ppp/secret", &[]).unwrap()[0]["profile"], "30M");
    }
}
