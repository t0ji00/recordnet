//! Mantiene RecordNet en marcha en Windows (`recordnet servicio`, que ejecuta la tarea programada «RecordNet»).
//!
//! Espera a que la VPN asigne la IP: mientras no pueda escuchar en ella, reintenta cada 15 s. Si el programa entero se
//! detiene, lo vuelve a iniciar la tarea programada.
use crate::util::*;
use crate::{config, server};
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

static LOG: OnceLock<PathBuf> = OnceLock::new();
/// Con este tamaño el registro empieza de nuevo (se conserva el anterior).
const MAX_LOG: u64 = 2_000_000;

/// Muestra un aviso y, si corre como servicio, lo añade a `.local/service.log`.
pub fn report(msg: &str) {
    println!("{msg}");
    if let Some(path) = LOG.get() {
        if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_LOG) {
            let _ = std::fs::rename(path, path.with_extension("log.1"));
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{} {msg}", local_time(now(), "%Y-%m-%d %H:%M:%S"));
        }
    }
}
pub fn run(bind: Ipv4Addr, port: u16, notice_port: u16) -> ! {
    let _ = std::fs::create_dir_all(config::data_dir());
    let _ = LOG.set(config::data_dir().join("service.log"));
    // Solo el lugar del fallo: el mensaje podría llevar datos de clientes.
    std::panic::set_hook(Box::new(|p| report(&format!("Fallo interno en {}", p.location().map(|l| l.to_string()).unwrap_or_default()))));
    let mut last = String::new();
    loop {
        if let Err(e) = server::run(bind, port, notice_port) {
            if e.msg != last {
                report(&format!("{} Se reintentará cada 15 s.", e.msg));
                last = e.msg;
            }
        }
        std::thread::sleep(Duration::from_secs(15));
    }
}
