//! Plantillas editables de WhatsApp. El operador escribe {cliente}; Meta recibe {{1}}, {{2}}… en el mismo orden.
use crate::util::*;
use regex::Captures;
use serde_json::{json, Map, Value};

/// Orden en el editor y en el flujo.
pub const KINDS: [&str; 5] = ["upcoming", "reminder", "cut_notice", "receipt", "payment_receipt"];
pub fn paid_kind(kind: &str) -> bool {
    matches!(kind, "receipt" | "payment_receipt")
}
/// tipo, título, cuándo se envía, plazo configurable
const INFO: [(&str, &str, &str, Option<&str>); 5] = [
    ("upcoming", "Recordatorio de pago", "Días antes del vencimiento", Some("notice_days")),
    ("reminder", "Recordatorio · Día de pago", "El día del vencimiento, si sigue pendiente", None),
    ("cut_notice", "Aviso de corte", "Días después del vencimiento, al aplicar No Internet", Some("cut_days")),
    ("receipt", "Confirmación de pago", "Al registrar el pago", None),
    ("payment_receipt", "Recibo", "Al registrar el pago, después de la confirmación", None),
];
/// variable, descripción, ejemplo
const VARIABLES: [(&str, &str, &str); 12] = [
    ("cliente", "Nombre del cliente", "María Pérez"),
    ("usuario", "Usuario PPPoE", "maria12"),
    ("monto", "Monto de la factura", "DOP 1,500.00"),
    ("plan", "Plan de internet", "30 Mbps Hogar"),
    ("periodo", "Período facturado", "noviembre 2026"),
    ("factura", "Número de factura", "RN-202611-00001"),
    ("fecha_vencimiento", "Fecha de vencimiento", "15/11/2026"),
    ("fecha_corte", "Fecha de corte", "20/11/2026"),
    ("fecha_pago", "Fecha de pago", "14/11/2026"),
    ("metodo_pago", "Forma de pago", "Transferencia"),
    ("referencia", "Referencia del pago", "TRX-55821"),
    ("empresa", "Nombre de tu empresa", "RecordNet"),
];
/// tipo, nombre en Meta, texto
const DEFAULTS: [(&str, &str, &str); 5] = [
    ("upcoming", "recordnet_aviso_pago", "Hola {cliente}, te recordamos que tu factura {factura} por {monto} del plan {plan} vence el {fecha_vencimiento}. Puedes realizar tu pago desde ahora para mantener tu servicio activo. Gracias por confiar en {empresa} para tu conexión."),
    ("reminder", "recordnet_recordatorio_pago", "Hola {cliente}, hoy {fecha_vencimiento} vence tu factura {factura} por {monto}. Realiza tu pago para evitar la suspensión del servicio. Si ya pagaste, puedes ignorar este mensaje."),
    ("cut_notice", "recordnet_aviso_corte", "Hola {cliente}, tu servicio de internet fue suspendido el {fecha_corte} por falta de pago de la factura {factura} por {monto}. Al realizar tu pago, el servicio se restablecerá. Si ya pagaste, comunícate con nosotros."),
    ("receipt", "recordnet_pago_recibido", "Hola {cliente}, confirmamos que recibimos tu pago de {monto} el {fecha_pago}. Tu servicio con {empresa} está al día. ¡Gracias por tu pago!"),
    ("payment_receipt", "recordnet_recibo_pago", "Recibo de pago\nCliente: {cliente}\nFactura: {factura}\nPeríodo: {periodo}\nPlan: {plan}\nMonto pagado: {monto}\nFecha de pago: {fecha_pago}\nForma de pago: {metodo_pago}\nReferencia: {referencia}\nGracias por tu pago."),
];
pub const MONTHS: [&str; 12] = ["enero", "febrero", "marzo", "abril", "mayo", "junio", "julio", "agosto", "septiembre", "octubre", "noviembre", "diciembre"];
const TOKEN: &str = r"\{([a-z_]+)\}";

pub fn defaults() -> Value {
    DEFAULTS.iter().map(|(k, name, body)| (k.to_string(), json!({"enabled": true, "meta_name": name, "body": body}))).collect::<Map<_, _>>().into()
}
/// Acepta el formato anterior (tipo -> nombre en Meta) y completa lo que falte.
pub fn migrate(value: &Value) -> Value {
    let mut out = defaults();
    for (k, v) in value.as_object().into_iter().flatten() {
        let Some(t) = out.get_mut(k) else { continue };
        if v.is_string() {
            t["meta_name"] = v.clone();
        }
        for f in ["enabled", "meta_name", "body"] {
            if let Some(x) = v.get(f) {
                t[f] = x.clone();
            }
        }
    }
    out
}
pub fn valid_name(name: &str) -> bool {
    full(re!(r"[a-z][a-z0-9_]{0,511}"), name)
}
pub fn validate(value: &Value) -> R<Value> {
    if !crate::router::keys_are(value, &KINDS) {
        return err("Faltan plantillas por configurar.");
    }
    let mut clean = json!({});
    for (kind, title, ..) in INFO {
        let t = &value[kind];
        let Some(enabled) = t["enabled"].as_bool() else { return err(format!("{title}: estado no válido.")) };
        let Some(name) = t["meta_name"].as_str().filter(|n| valid_name(n)) else {
            return err(format!("{title}: el nombre en Meta solo admite minúsculas, números y guion bajo."));
        };
        let body = s(t, "body").replace("\r\n", "\n").trim().to_string();
        if body.is_empty() {
            return err(format!("{title}: el texto no puede quedar vacío."));
        }
        if body.chars().count() > 1024 {
            return err(format!("{title}: Meta admite hasta 1024 caracteres."));
        }
        let mut unknown: Vec<String> = re!(TOKEN).captures_iter(&body).map(|c| c[1].to_string()).filter(|v| !VARIABLES.iter().any(|x| x.0 == v)).collect();
        unknown.sort();
        if let Some(v) = unknown.first() {
            return err(format!("{title}: variable desconocida {{{v}}}."));
        }
        if body.contains("{{") || body.contains("}}") {
            return err(format!("{title}: usa variables como {{cliente}}, no {{{{1}}}}."));
        }
        clean[kind] = json!({"enabled": enabled, "meta_name": name, "body": body});
    }
    Ok(clean)
}
/// (texto con {{n}}, variables en orden). Cada aparición lleva su propio número.
pub fn to_meta(body: &str) -> (String, Vec<String>) {
    let mut keys = vec![];
    let text = re!(TOKEN).replace_all(body, |c: &Captures| {
        keys.push(c[1].to_string());
        format!("{{{{{}}}}}", keys.len())
    });
    (text.into_owned(), keys)
}
fn warnings(body: &str) -> Vec<&'static str> {
    let body = body.trim();
    let mut out = vec![];
    if re!(r"\A\{[a-z_]+\}").is_match(body) {
        out.push("Meta no acepta plantillas que empiezan con una variable.");
    }
    if re!(r"\{[a-z_]+\}[\s.!?¡¿,;:]*\z").is_match(body) {
        out.push("Meta puede rechazar plantillas que terminan con una variable; agrega texto al final.");
    }
    out
}
fn fmt_date(v: &Value) -> String {
    date(v.as_str().unwrap_or("")).map(|d| d.format("%d/%m/%Y").to_string()).unwrap_or_default()
}
/// Valor de cada variable para un mensaje. Meta rechaza valores vacíos o con saltos de línea.
pub fn values(job: &Value, company: &str) -> Value {
    let period = s(job, "period");
    let period_text = period
        .split_once('-')
        .and_then(|(y, m)| Some(format!("{} {y}", MONTHS.get(m.parse::<usize>().ok()?.checked_sub(1)?)?)))
        .unwrap_or(period.to_string());
    let customer = Some(s(job, "customer_name")).filter(|t| !t.is_empty()).unwrap_or(s(job, "username"));
    let method = match s(job, "method") {
        "cash" => "Efectivo",
        "transfer" => "Transferencia",
        "card" => "Tarjeta",
        "other" => "Otra",
        _ => "",
    };
    let raw = [
        ("cliente", customer.to_string()),
        ("usuario", s(job, "username").into()),
        ("monto", format!("{} {}", s(job, "currency"), fmt_money(num(job, "amount_cents")))),
        ("plan", s(job, "plan_name").into()),
        ("periodo", period_text),
        ("factura", s(job, "invoice_number").into()),
        ("fecha_vencimiento", fmt_date(&job["due_date"])),
        ("fecha_corte", fmt_date(&job["cut_date"])),
        ("fecha_pago", fmt_date(&job["paid_date"])),
        ("metodo_pago", method.into()),
        ("referencia", s(job, "reference").into()),
        ("empresa", company.into()),
    ];
    raw.into_iter()
        .map(|(k, v)| {
            let v = cut(&split_ws(&v), 300);
            (k.to_string(), json!(if v.is_empty() { "N/A" } else { &v }))
        })
        .collect::<Map<_, _>>()
        .into()
}
pub fn render(body: &str, vals: &Value) -> String {
    re!(TOKEN).replace_all(body, |c: &Captures| vals[&c[1]].as_str().unwrap_or(&c[0]).to_string()).into_owned()
}
pub fn parameters(body: &str, vals: &Value) -> Vec<Value> {
    to_meta(body).1.iter().map(|k| vals[k].clone()).collect()
}
/// Datos para el editor: títulos, texto para Meta y vista previa de cada plantilla.
pub fn catalog(templates: &Value, company: &str) -> Value {
    let map = |it: Vec<(&str, Value)>| Value::Object(it.into_iter().map(|(k, v)| (k.to_string(), v)).collect());
    let mut sample = map(VARIABLES.iter().map(|v| (v.0, json!(v.2))).collect());
    if !company.is_empty() {
        sample["empresa"] = json!(company);
    }
    let meta = |k: &str| {
        let body = s(&templates[k], "body");
        let (text, vars) = to_meta(body);
        json!({"text": text, "variables": vars, "preview": render(body, &sample), "warnings": warnings(body)})
    };
    json!({
        "kinds": KINDS,
        "info": map(INFO.iter().map(|i| (i.0, json!({"title": i.1, "when": i.2, "timing": i.3}))).collect()),
        "variables": map(VARIABLES.iter().map(|v| (v.0, json!({"label": v.1, "sample": v.2}))).collect()),
        "defaults": defaults(),
        "meta": map(KINDS.iter().map(|k| (*k, meta(k))).collect()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numera_y_rellena_en_orden() {
        let (t, k) = to_meta("Hola {cliente}, {monto} de {cliente}.");
        assert_eq!(t, "Hola {{1}}, {{2}} de {{3}}.");
        assert_eq!(k, ["cliente", "monto", "cliente"]);
        let job = json!({"username": "ana", "customer_name": "Ana\n Díaz", "amount_cents": 150000, "currency": "DOP", "period": "2026-11", "due_date": "2026-11-15"});
        let v = values(&job, "RecordNet");
        assert_eq!(parameters("{cliente} {monto} {periodo} {fecha_vencimiento} {referencia}", &v), [json!("Ana Díaz"), json!("DOP 1,500.00"), json!("noviembre 2026"), json!("15/11/2026"), json!("N/A")]);
        assert_eq!(render("{cliente} {nada}", &v), "Ana Díaz {nada}");
    }
    #[test]
    fn valida_y_migra() {
        assert!(validate(&defaults()).is_ok());
        let old = migrate(&json!({"upcoming": "mi_aviso", "otra": "x"}));
        assert_eq!(old["upcoming"]["meta_name"], "mi_aviso");
        assert!(old.get("otra").is_none());
        for (f, v) in [("body", "Hola {nadie}."), ("body", "Hola {{1}}."), ("body", " "), ("meta_name", "Con Espacio")] {
            let mut t = defaults();
            t["reminder"][f] = json!(v);
            assert!(validate(&t).unwrap_err().msg.starts_with("Recordatorio · Día de pago:"));
        }
        assert_eq!(warnings("{cliente} hola {monto}.").len(), 2);
    }
}
