//! Página de aviso para clientes suspendidos.
//!
//! La RB redirige el tráfico web (TCP 80) de la lista `morosos` a este pequeño servidor. Cualquier dirección que pida
//! el cliente recibe la misma página, sin formularios ni acceso al panel. Todo va en ella: no tiene internet para más.
use crate::http::{serve, Response};
use crate::util::*;
use crate::{config, server, service_cuts};
use serde_json::Value;
use std::net::TcpListener;

const PAGE: &str = include_str!("notice_page.html");
/// Clave en el nombre del banco, iniciales, color y nombre de su logo en red.json.
const BANKS: [(&str, &str, &str, &str); 10] = [
    ("BHD", "BHD", "#0f8a43", "BHD"),
    ("BANRESERVAS", "BR", "#0a4ea2", "BANRESERVAS"),
    ("RESERVAS", "BR", "#0a4ea2", "BANRESERVAS"),
    ("POPULAR", "BP", "#0b2a63", "POPULAR"),
    ("SCOTIABANK", "S", "#d81e05", ""),
    ("BANCO SANTA CRUZ", "SC", "#0d3b66", ""),
    ("APAP", "AP", "#00843d", ""),
    ("BANESCO", "B", "#0a7d3b", ""),
    ("PROMERICA", "P", "#00703c", ""),
    ("LOPEZ DE HARO", "LH", "#7a1f2b", ""),
];

fn esc(t: &str) -> String {
    t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;")
}
fn mark(bank: &str) -> String {
    let key = split_ws(&bank.to_uppercase().replace("BANCO ", ""));
    let known = BANKS.iter().find(|b| key.contains(b.0) || b.0.contains(&key));
    let logo = known.map_or("", |b| config::bank_logo(b.3));
    if !logo.is_empty() {
        return format!(r#"<img class="logo" src="{logo}" alt="" width="42" height="42">"#);
    }
    let initials: String = key.split(' ').take(2).filter_map(|w| w.chars().next()).collect();
    let (letters, color) = known.map_or((initials.as_str(), "#475467"), |b| (b.1, b.2));
    format!(r#"<span class="logo" style="background:{color}" aria-hidden="true">{}</span>"#, esc(letters))
}
pub fn render(cfg: &Value, client: Option<&Value>) -> String {
    let (name, phone) = (client.map_or("", |c| s(c, "comment")), s(cfg, "notice_phone"));
    let accounts: String = arr(&cfg["notice_accounts"])
        .iter()
        .map(|a| {
            let number = esc(&text(&a["number"]));
            format!(
                r#"<div class="acc">{}<span class="info"><b>{}</b><span class="num">{number}</span></span><button type="button" class="copy" data-n="{number}">Copiar</button></div>"#,
                mark(s(a, "bank")),
                esc(s(a, "bank"))
            )
        })
        .collect();
    let digits: String = phone.chars().filter(|c| c.is_ascii_digit() || *c == '+').collect();
    re!(r"\{(title|company|greeting|text|accounts|phone)\}")
        .replace_all(PAGE, |m: &regex::Captures| match &m[1] {
            "title" => esc(s(cfg, "notice_title")),
            "company" => esc(s(cfg, "company_name")),
            "text" => esc(s(cfg, "notice_text")),
            "greeting" if !name.is_empty() => format!(r#"<p class="hi">Hola, {}.</p>"#, esc(name)),
            "accounts" if !accounts.is_empty() => format!(r#"<section class="pay"><h2>Puede realizar su pago en</h2>{accounts}</section>"#),
            "phone" if !phone.is_empty() => format!(r#"<a class="call" href="tel:{digits}">Llamar al {}</a>"#, esc(phone)),
            _ => String::new(),
        })
        .into_owned()
}
/// Si el puerto está ocupado, RecordNet sigue sin la página de aviso.
pub fn start(port: u16) {
    let Ok(listener) = TcpListener::bind(("0.0.0.0", port)) else {
        crate::service::report(&format!("AVISO: el puerto {port} está ocupado; la página de aviso no está disponible."));
        return;
    };
    std::thread::spawn(move || {
        serve(listener, "RecordNet", |req| {
            let snapshot = server::snapshot();
            let client = snapshot.as_deref().and_then(|x| service_cuts::client_by_ip(x, &req.peer.to_string()));
            let cfg = service_cuts::settings().unwrap_or_else(|_| service_cuts::defaults());
            Response::new(200, "text/html; charset=utf-8", render(&cfg, client).into_bytes()).with(&[("Cache-Control", "no-store")])
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn pagina() {
        let cfg = json!({"notice_title": "Aviso {phone}", "notice_text": "<b>paga</b>", "company_name": "Mi Red", "notice_phone": "809-555 1234", "notice_accounts": [{"bank": "Banco Raro Uno", "number": "1\"2"}, {"bank": "Banco Popular", "number": "9"}]});
        let page = render(&cfg, Some(&json!({"comment": "Ana & Luis"})));
        for part in ["<h1>Aviso {phone}</h1>", "&lt;b&gt;paga", "Hola, Ana &amp; Luis.", "tel:8095551234", ">RU</span>", "data-n=\"1&quot;2\"", ">BP</span>"] {
            assert!(page.contains(part), "{part}");
        }
        let plain = render(&json!({}), None);
        assert!(!plain.contains("Hola,") && !plain.contains("tel:") && !plain.contains("class=\"pay\""));
    }
}
