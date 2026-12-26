//! Servidor de Cobros (clientes de otra empresa): una página y una API JSON sobre SQLite, con respaldo diario.
//!
//!     cobros                                  escucha en 0.0.0.0:5180
//!     COBROS_HOST, COBROS_PORT, COBROS_DATA   cambian la dirección, el puerto y la carpeta de datos
use parking_lot::Mutex;
use recordnet::http::{serve, Request, Response};
use recordnet::re;
use recordnet::store::rows;
use recordnet::util::{arr, empty, every, local_time, now, number, s, to_int};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

const INDEX: &str = include_str!("../../cobros/index.html");
const MAX_BODY: usize = 64 * 1024;
const KEEP_BACKUPS: usize = 60;
type Reply = Result<Value, (u16, String)>;

struct Cobros {
    data: PathBuf,
    lock: Mutex<()>,
}
fn bad<T>(code: u16, msg: &str) -> Result<T, (u16, String)> {
    Err((code, msg.into()))
}
fn broken(e: impl std::fmt::Display) -> (u16, String) {
    eprintln!("error: {e}");
    (500, "No se pudo completar la operación.".into())
}
/// Comprueba los datos de un cliente antes de guardarlos.
fn check(doc: &Value) -> Result<(), (u16, String)> {
    let name = s(doc, "nombre");
    if name.trim().is_empty() || name.chars().count() > 80 {
        return bad(400, "Falta el nombre del cliente.");
    }
    let amount = doc.get("monto").map_or(Some(0.0), number);
    let day = doc.get("dia").map_or(Some(1), to_int);
    if !amount.is_some_and(|m| m >= 0.0 && m.is_finite()) || !day.is_some_and(|d| (1..=31).contains(&d)) {
        return bad(400, "Monto o día de pago inválido.");
    }
    let paid = doc.get("pagos").cloned().unwrap_or(json!({}));
    if !paid.as_object().is_some_and(|p| p.iter().all(|(k, v)| re!(r"\A[0-9]{4}-[0-9]{2}\z").is_match(k) && v.is_object())) {
        return bad(400, "Pagos inválidos.");
    }
    Ok(())
}
impl Cobros {
    fn new(data: PathBuf) -> rusqlite::Result<Cobros> {
        let _ = std::fs::create_dir_all(data.join("respaldos"));
        let c = Cobros { data, lock: Mutex::new(()) };
        c.open()?.execute_batch(
            "PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS clientes(id TEXT PRIMARY KEY, data TEXT NOT NULL, rev INTEGER NOT NULL, updated REAL NOT NULL);
            CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);
            INSERT OR IGNORE INTO meta(k, v) VALUES('version', '0');",
        )?;
        Ok(c)
    }
    fn open(&self) -> rusqlite::Result<Connection> {
        let con = Connection::open(self.data.join("cobros.sqlite3"))?;
        con.busy_timeout(Duration::from_secs(15))?;
        Ok(con)
    }
    /// Una copia por día; guarda las últimas 60.
    fn backup(&self) -> Result<(), Box<dyn std::error::Error>> {
        let dir = self.data.join("respaldos");
        let dest = dir.join(format!("cobros-{}.sqlite3", local_time(now(), "%Y-%m-%d")));
        if dest.exists() {
            return Ok(());
        }
        // Se escribe aparte y se renombra al terminar: una copia a medias nunca cuenta como la del día.
        let partial = dir.join("copia-en-curso.tmp");
        let _ = std::fs::remove_file(&partial);
        self.open()?.backup(rusqlite::MAIN_DB, &partial, None)?;
        std::fs::rename(&partial, dest)?;
        let mut old: Vec<PathBuf> = std::fs::read_dir(&dir)?.filter_map(|f| f.ok()).map(|f| f.path()).filter(|p| is_backup(p)).collect();
        old.sort();
        for p in old.iter().rev().skip(KEEP_BACKUPS) {
            let _ = std::fs::remove_file(p);
        }
        Ok(())
    }
    fn list(&self) -> Reply {
        let con = self.open().map_err(broken)?;
        let version = rows(&con, "SELECT v FROM meta WHERE k='version'", []).map_err(broken)?;
        let mut clients = vec![];
        for r in rows(&con, "SELECT id, data, rev FROM clientes", []).map_err(broken)? {
            let mut d: Value = serde_json::from_str(s(&r, "data")).map_err(broken)?;
            d["id"] = r["id"].clone();
            d["_rev"] = r["rev"].clone();
            clients.push(d);
        }
        Ok(json!({"version": arr(&json!(version)).first().map(|r| r["v"].clone()), "clientes": clients}))
    }
    fn save(&self, id: &str, mut doc: Value) -> Reply {
        let Some(map) = doc.as_object_mut() else { return bad(400, "El cliente debe ser un objeto.") };
        let expected = map.shift_remove("_rev").filter(|v| !v.is_null());
        map.shift_remove("id");
        check(&doc)?;
        let _g = self.lock.lock();
        let mut con = self.open().map_err(broken)?;
        let tx = con.transaction().map_err(broken)?;
        let found = rows(&tx, "SELECT rev FROM clientes WHERE id=?", [id]).map_err(broken)?;
        let rev = found.first().and_then(|r| r["rev"].as_i64());
        if let (Some(rev), Some(e)) = (rev, expected) {
            if to_int(&e) != Some(rev) {
                return bad(409, "Otra persona cambió este cliente. Se recargaron los datos; vuelve a intentarlo.");
            }
        }
        let rev = rev.unwrap_or(0) + 1;
        tx.execute("INSERT INTO clientes(id, data, rev, updated) VALUES(?,?,?,?) ON CONFLICT(id) DO UPDATE SET data=excluded.data, rev=excluded.rev, updated=excluded.updated", params![id, doc.to_string(), rev, now()]).map_err(broken)?;
        tx.execute("UPDATE meta SET v=CAST(v AS INTEGER)+1 WHERE k='version'", []).map_err(broken)?;
        tx.commit().map_err(broken)?;
        Ok(json!({"ok": true, "rev": rev}))
    }
    fn delete(&self, id: &str) -> Reply {
        let _g = self.lock.lock();
        let mut con = self.open().map_err(broken)?;
        let tx = con.transaction().map_err(broken)?;
        if tx.execute("DELETE FROM clientes WHERE id=?", [id]).map_err(broken)? > 0 {
            tx.execute("UPDATE meta SET v=CAST(v AS INTEGER)+1 WHERE k='version'", []).map_err(broken)?;
        }
        tx.commit().map_err(broken)?;
        Ok(json!({"ok": true}))
    }
    fn write(&self, req: &mut Request) -> Reply {
        // El encabezado propio obliga a una consulta previa CORS que este servidor no contesta:
        // otra página no puede escribir aquí desde el navegador.
        if req.header("X-Cobros") != Some("1") {
            return bad(403, "Petición no permitida");
        }
        let origin = req.header("Origin").unwrap_or("");
        if !origin.is_empty() && origin.split_once("://").map_or(origin, |x| x.1) != req.header("Host").unwrap_or("") {
            return bad(403, "Origen no permitido");
        }
        let path = req.target.split('?').next().unwrap_or("").to_string();
        let Some(id) = path.strip_prefix("/api/clientes/").filter(|id| re!(r"\A[A-Za-z0-9_-]{1,64}\z").is_match(id)) else { return bad(404, "No encontrado") };
        if req.method == "DELETE" {
            return self.delete(id);
        }
        let size = req.header("Content-Length").and_then(|n| n.parse::<usize>().ok()).unwrap_or(0);
        if size == 0 || size > MAX_BODY {
            return bad(if size > MAX_BODY { 413 } else { 400 }, "Datos inválidos");
        }
        let doc = req.read_body(size).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).filter(|d: &Value| !empty(d));
        self.save(id, doc.ok_or((400, "Datos inválidos".to_string()))?)
    }
    fn handle(&self, req: &mut Request) -> Response {
        let path = req.target.split('?').next().unwrap_or("").to_string();
        let reply = match (req.method.as_str(), path.as_str()) {
            ("GET" | "HEAD", "/" | "/index.html") => return Response::new(200, "text/html; charset=utf-8", INDEX.into()),
            ("GET" | "HEAD", "/api/clientes") => self.list(),
            ("GET" | "HEAD", "/api/salud") => Ok(json!({"ok": true})),
            ("GET" | "HEAD", _) => bad(404, "No encontrado"),
            ("PUT" | "DELETE", _) => self.write(req),
            _ => bad(405, "Método no permitido"),
        };
        match reply {
            Ok(v) => Response::json(200, &v),
            Err((code, msg)) => Response::json(code, &json!({ "error": msg })),
        }
    }
}
fn is_backup(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("cobros-") && n.ends_with(".sqlite3"))
}

fn main() {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let here = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())).unwrap_or_default();
    let data = var("COBROS_DATA").map_or(here.join("cobros-datos"), PathBuf::from);
    let host = var("COBROS_HOST").unwrap_or("0.0.0.0".into());
    let port: u16 = var("COBROS_PORT").and_then(|p| p.parse().ok()).unwrap_or(5180);
    let start = || -> Result<(Cobros, TcpListener), Box<dyn std::error::Error>> { Ok((Cobros::new(data.clone())?, TcpListener::bind((host.as_str(), port))?)) };
    let (cobros, listener) = start().unwrap_or_else(|e| {
        eprintln!("No se pudo iniciar Cobros en {host}:{port} con los datos de {}: {e}", data.display());
        std::process::exit(1)
    });
    let cobros: &'static Cobros = Box::leak(Box::new(cobros));
    every(0.0, |_| 3600.0, move || {
        if let Err(e) = cobros.backup() {
            eprintln!("el respaldo falló: {e}");
        }
    });
    println!("Cobros escuchando en http://{host}:{port}");
    serve(listener, "Cobros/2", |req| {
        cobros.handle(req).with(&[("Cache-Control", "no-store"), ("X-Content-Type-Options", "nosniff"), ("X-Frame-Options", "DENY"), ("Referrer-Policy", "no-referrer")])
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guarda_con_revision_y_respalda() {
        let dir = std::env::temp_dir().join(format!("cobros-{}", recordnet::util::uuid4()));
        let c = Cobros::new(dir.clone()).unwrap();
        assert_eq!(c.save("a1", json!({"id": "x", "nombre": "Ana", "monto": "500", "dia": 15, "pagos": {"2026-12": {"f": 1}}})).unwrap()["rev"], 1);
        assert_eq!(c.save("a1", json!({"nombre": "Ana B", "_rev": 1})).unwrap()["rev"], 2);
        assert_eq!(c.save("a1", json!({"nombre": "Otra", "_rev": 1})).unwrap_err().0, 409);
        for doc in [json!([]), json!({"nombre": " "}), json!({"nombre": "a", "monto": -1}), json!({"nombre": "a", "dia": 32}), json!({"nombre": "a", "pagos": {"12": {}}})] {
            assert_eq!(c.save("b", doc.clone()).unwrap_err().0, 400, "{doc}");
        }
        assert_eq!(c.list().unwrap(), json!({"version": "2", "clientes": [{"nombre": "Ana B", "id": "a1", "_rev": 2}]}));
        c.backup().unwrap();
        c.backup().unwrap();
        assert_eq!(std::fs::read_dir(dir.join("respaldos")).unwrap().count(), 1);
        c.delete("a1").unwrap();
        c.delete("a1").unwrap();
        assert_eq!(c.list().unwrap(), json!({"version": "3", "clientes": []}));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
