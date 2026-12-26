//! Entrada de RecordNet: servidor, servicio de Windows y herramientas.
use recordnet::{server, service, tools};
use std::net::Ipv4Addr;

const HELP: &str = "RecordNet · panel de la red

  recordnet [servidor] [--bind IP] [--port N]   inicia el panel (por defecto, solo en este equipo: 127.0.0.1:5176)
  recordnet servicio [--bind IP] [--port N]     lo mismo, esperando a la VPN (10.8.0.3) y con registro en .local

Herramientas (solo muestran, salvo que añadas --aplicar):
  recordnet diag-hosts                          qué datos hay guardados por cada dirección de RB
  recordnet diag-zonas [http://IP:PUERTO]       zonas de cobro y clientes en cada una (consulta el panel en marcha)
  recordnet mover-plan 30 38 [--aplicar]        pasa a todos los clientes de un plan (Mbps) a otro
  recordnet mover-vencimiento 2026-11-30 2026-12-15 usuario... [--aplicar]
                                                cambia el vencimiento de facturas pendientes
  recordnet unificar-host --viejo DIRECCION --nuevo DIRECCION [--db ARCHIVO] [--aplicar]
                                                une los datos de la misma RB guardados con dos direcciones
  recordnet olt-explorar                        lista las páginas de la OLT (solo lectura)

Variables: RECORDNET_ROOT (carpeta de datos), RECORDNET_BIND, RECORDNET_PORT, RECORDNET_NOTICE_PORT.";

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}
/// Valor de `--nombre X` en los argumentos o, si no está, de una variable de entorno.
fn option<T: std::str::FromStr>(args: &[String], flag: &str, var: &str, default: T) -> T {
    let given = args.iter().position(|a| a == flag).map(|i| args.get(i + 1).cloned().unwrap_or_default()).or(std::env::var(var).ok());
    given.map_or(default, |v| v.parse().unwrap_or_else(|_| fail(&format!("Valor no válido para {flag}: «{v}»"))))
}
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(|a| a.as_str()).filter(|a| !a.starts_with("--")).unwrap_or(if args.iter().any(|a| a == "--help") { "ayuda" } else { "servidor" });
    match command {
        "servidor" | "servicio" => {
            let home = if command == "servicio" { Ipv4Addr::new(10, 8, 0, 3) } else { Ipv4Addr::LOCALHOST };
            let (bind, port) = (option(&args, "--bind", "RECORDNET_BIND", home), option(&args, "--port", "RECORDNET_PORT", 5176));
            let notice = option(&args, "--notice-port", "RECORDNET_NOTICE_PORT", 8090);
            if command == "servicio" {
                service::run(bind, port, notice);
            }
            if let Err(e) = server::run(bind, port, notice) {
                fail(&e.msg);
            }
        }
        "ayuda" => println!("{HELP}"),
        _ => match tools::run(command, &args[1..]) {
            Some(Ok(())) => {}
            Some(Err(e)) => fail(&e.msg),
            None => fail(&format!("No conozco «{command}».\n\n{HELP}")),
        },
    }
}
