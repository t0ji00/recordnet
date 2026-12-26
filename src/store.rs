//! Base de datos SQLite (`.local/recordnet.sqlite3`), con las mismas tablas que creó la versión en Python.
use crate::config::data_dir;
use crate::util::*;
use parking_lot::Mutex;
use rusqlite::{types::ValueRef, Connection, Params};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::time::Duration;

const TABLES: &str = include_str!("schema.sql");
/// Columnas que se añadieron después de la primera versión: tabla, columna, tipo.
const ADDED: &[(&str, &str, &str)] = &[
    ("client_contacts", "lat", "REAL"),
    ("client_contacts", "lng", "REAL"),
    ("billing_enrollments", "source", "TEXT NOT NULL DEFAULT 'manual'"),
    ("billing_outbox", "recipient", "TEXT"),
    ("billing_actions", "manual", "INTEGER NOT NULL DEFAULT 0"),
    ("client_drops", "reason", "TEXT"),
];

#[cfg(not(test))]
pub fn path() -> PathBuf {
    data_dir().join("recordnet.sqlite3")
}
#[cfg(test)]
thread_local!(pub static TEST_DB: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) });
#[cfg(test)]
pub fn path() -> PathBuf {
    TEST_DB.with(|p| p.borrow().clone()).unwrap_or_else(|| data_dir().join("sin-usar.sqlite3"))
}
/// Base nueva y vacía para una prueba (se borra al terminar).
#[cfg(test)]
pub struct TestDb(PathBuf);
#[cfg(test)]
pub fn test_db() -> TestDb {
    let p = std::env::temp_dir().join(format!("recordnet-{}.sqlite3", uuid4()));
    TEST_DB.with(|c| *c.borrow_mut() = Some(p.clone()));
    TestDb(p)
}
#[cfg(test)]
impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn prepare(con: &Connection) -> R<()> {
    con.execute_batch(TABLES)?;
    for (table, col, kind) in ADDED {
        let have = rows(con, &format!("PRAGMA table_info({table})"), [])?;
        if !have.iter().any(|r| s(r, "name") == *col) {
            con.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {kind}"))?;
        }
    }
    con.execute("INSERT OR IGNORE INTO billing_settings VALUES(1,?)", [crate::billing::defaults().to_string()])?;
    con.execute("INSERT OR IGNORE INTO cut_settings VALUES(1,?)", [crate::service_cuts::defaults().to_string()])?;
    Ok(())
}
pub fn open() -> R<Connection> {
    static READY: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let path = path();
    let mut ready = READY.lock();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let exists = path.is_file();
    let con = Connection::open(&path)?;
    con.busy_timeout(Duration::from_secs(10))?;
    con.execute_batch("PRAGMA foreign_keys=ON")?;
    if !exists || !ready.contains(&path) {
        prepare(&con)?;
        ready.push(path);
    }
    Ok(con)
}
/// Consultas sin transacción.
pub fn read<T>(f: impl FnOnce(&Connection) -> R<T>) -> R<T> {
    f(&open()?)
}
/// Todo o nada: si `f` falla, no queda ningún cambio.
pub fn write<T>(f: impl FnOnce(&Connection) -> R<T>) -> R<T> {
    let mut con = open()?;
    let tx = con.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}
/// Filas como objetos JSON con el nombre de cada columna.
pub fn rows(con: &Connection, sql: &str, params: impl Params) -> R<Vec<Value>> {
    let mut st = con.prepare(sql)?;
    let names: Vec<String> = st.column_names().iter().map(|n| n.to_string()).collect();
    let mut q = st.query(params)?;
    let mut out = vec![];
    while let Some(r) = q.next()? {
        let mut m = Map::new();
        for (i, n) in names.iter().enumerate() {
            let v = match r.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(x) => json!(x),
                ValueRef::Real(x) => json!(x),
                ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                ValueRef::Blob(_) => Value::Null,
            };
            m.insert(n.clone(), v);
        }
        out.push(Value::Object(m));
    }
    Ok(out)
}
pub fn row(con: &Connection, sql: &str, params: impl Params) -> R<Option<Value>> {
    Ok(rows(con, sql, params)?.into_iter().next())
}
pub fn has(con: &Connection, sql: &str, params: impl Params) -> R<bool> {
    Ok(con.prepare(sql)?.exists(params)?)
}
/// Contenido JSON guardado en una tabla de una sola fila (id=1).
pub fn payload(con: &Connection, table: &str) -> R<Option<Value>> {
    match row(con, &format!("SELECT payload FROM {table} WHERE id=1"), [])? {
        Some(r) => Ok(Some(serde_json::from_str(s(&r, "payload"))?)),
        None => Ok(None),
    }
}
