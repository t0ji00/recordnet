//! HTTP mínimo: servidor con un hilo por conexión y cliente (HTTP y HTTPS con verificación de certificado).
use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

// ---------------------------------------------------------------- servidor
pub struct Request {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub peer: IpAddr,
    stream: BufReader<TcpStream>,
}
impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn read_body(&mut self, size: usize) -> std::io::Result<Vec<u8>> {
        let mut out = vec![0; size];
        self.stream.read_exact(&mut out)?;
        Ok(out)
    }
}
pub struct Response {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}
impl Response {
    pub fn new(status: u16, ctype: &str, body: Vec<u8>) -> Self {
        Response { status, headers: vec![("Content-Type", ctype.to_string())], body }
    }
    pub fn json(status: u16, v: &Value) -> Self {
        Self::new(status, "application/json; charset=utf-8", v.to_string().into_bytes())
    }
    pub fn with(mut self, headers: &[(&'static str, &str)]) -> Self {
        self.headers.extend(headers.iter().map(|(k, v)| (*k, v.to_string())));
        self
    }
}
fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        _ => "Status",
    }
}
/// Una línea sin su fin de línea; None si se corta o es demasiado larga.
fn line<T: BufRead>(r: &mut T) -> Option<String> {
    let mut buf = vec![];
    r.by_ref().take(65_537).read_until(b'\n', &mut buf).ok()?;
    if buf.pop() != Some(b'\n') {
        return None;
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Some(String::from_utf8(buf).unwrap_or_else(|e| e.into_bytes().iter().map(|b| *b as char).collect()))
}
fn headers<T: BufRead>(r: &mut T) -> Option<Vec<(String, String)>> {
    let mut out = vec![];
    loop {
        let l = line(r)?;
        if l.is_empty() {
            return Some(out);
        }
        if out.len() >= 100 {
            return None;
        }
        if let Some((k, v)) = l.split_once(':') {
            out.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
}
fn read_request(stream: TcpStream, peer: IpAddr) -> Option<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(60))).ok()?;
    let mut stream = BufReader::new(stream);
    let first = line(&mut stream)?;
    let mut parts = first.split(' ');
    let (method, target, version) = (parts.next()?.to_string(), parts.next()?.to_string(), parts.next()?);
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return None;
    }
    let headers = headers(&mut stream)?;
    Some(Request { method, target, headers, peer, stream })
}
/// Atiende para siempre: un hilo por conexión, una petición por conexión.
pub fn serve<F>(listener: TcpListener, server: &'static str, handler: F)
where
    F: Fn(&mut Request) -> Response + Send + Sync + 'static,
{
    let handler = Arc::new(handler);
    loop {
        let Ok((stream, addr)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        let handler = handler.clone();
        let _ = std::thread::Builder::new().name("http".into()).spawn(move || {
            let Some(mut req) = read_request(stream, addr.ip()) else { return };
            let res = handler(&mut req);
            let date = chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S GMT");
            let mut out = format!("HTTP/1.1 {} {}\r\nServer: {server}\r\nDate: {date}\r\n", res.status, reason(res.status));
            for (k, v) in &res.headers {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", res.body.len()));
            let mut raw = out.into_bytes();
            if req.method != "HEAD" {
                raw.extend(&res.body);
            }
            let sock = req.stream.get_mut();
            if sock.write_all(&raw).is_ok() {
                // Vacía lo que quede del cuerpo sin leer: cerrar con datos pendientes haría perder la respuesta.
                let _ = sock.shutdown(Shutdown::Write);
                let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = std::io::copy(&mut sock.take(1 << 20), &mut std::io::sink());
            }
        });
    }
}

// ---------------------------------------------------------------- cliente
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum NetError {
    /// El certificado no es válido para esa dirección o no lo firma una CA conocida.
    Certificate,
    /// No se llegó a enviar la petición completa.
    Connect,
    /// Se envió, pero la respuesta no llegó bien.
    Response,
}
pub type Tls = Arc<ClientConfig>;

/// Verificación TLS (1.2 o superior) con las CA públicas y, si se da, una CA propia en PEM. None si el PEM no es válido.
pub fn tls_config(extra_ca: Option<&[u8]>) -> Option<Tls> {
    let mut roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    if let Some(pem) = extra_ca {
        let mut n = 0;
        for cert in CertificateDer::pem_slice_iter(pem) {
            roots.add(cert.ok()?).ok()?;
            n += 1;
        }
        if n == 0 {
            return None;
        }
    }
    // La alternativa (aws-lc) complica compilar para Windows desde la Mac, y RouterOS no usa cifrado poscuántico.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions().ok()?.with_root_certificates(roots).with_no_client_auth();
    Some(Arc::new(cfg))
}

pub struct Call<'a> {
    pub method: &'a str,
    pub host: &'a str,
    /// Dirección ya validada a la que se conecta (el certificado se comprueba contra `host`).
    pub addr: SocketAddr,
    pub path: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Option<&'a [u8]>,
    pub timeout: Duration,
    pub limit: usize,
}

/// Desvío para las pruebas, `RECORDNET_DESVIO="10.8.0.1:443=127.0.0.1:9001,..."`: solo se llega a lo que está en la
/// lista, así una prueba nunca toca los equipos reales. No existe en la versión que se instala.
pub fn detour() -> Option<String> {
    if cfg!(debug_assertions) { std::env::var("RECORDNET_DESVIO").ok() } else { None }
}
/// Única salida TCP del programa.
pub fn dial(addr: SocketAddr, timeout: Duration) -> std::io::Result<TcpStream> {
    let to = match detour() {
        None => addr,
        Some(list) => {
            let found = list.split(',').filter_map(|p| p.split_once('=')).find(|p| p.0 == addr.to_string()).and_then(|p| p.1.parse().ok());
            found.ok_or(std::io::ErrorKind::ConnectionRefused)?
        }
    };
    TcpStream::connect_timeout(&to, timeout)
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

/// Hace una sola petición y cierra. Nunca sigue redirecciones ni usa proxy.
pub fn call(c: &Call, tls: Option<&Tls>) -> Result<(u16, Vec<u8>), NetError> {
    let sock = dial(c.addr, c.timeout).map_err(|_| NetError::Connect)?;
    sock.set_read_timeout(Some(c.timeout)).ok();
    sock.set_write_timeout(Some(c.timeout)).ok();
    sock.set_nodelay(true).ok();
    let default_port = if tls.is_some() { 443 } else { 80 };
    let mut stream: Box<dyn Stream> = match tls {
        None => Box::new(sock),
        Some(cfg) => {
            let name = ServerName::try_from(c.host.to_string()).map_err(|_| NetError::Certificate)?;
            let mut conn = ClientConnection::new(cfg.clone(), name).map_err(|_| NetError::Connect)?;
            let mut sock = sock;
            while conn.is_handshaking() {
                conn.complete_io(&mut sock).map_err(|e| {
                    let cert = e.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>()).is_some_and(|r| matches!(r, rustls::Error::InvalidCertificate(_)));
                    if cert { NetError::Certificate } else { NetError::Connect }
                })?;
            }
            Box::new(StreamOwned::new(conn, sock))
        }
    };
    let host = if c.addr.port() == default_port { c.host.to_string() } else { format!("{}:{}", c.host, c.addr.port()) };
    let mut head = format!("{} {} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: RecordNet\r\nConnection: close\r\n", c.method, c.path);
    for (k, v) in c.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = c.body {
        head.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    head.push_str("\r\n");
    let mut raw = head.into_bytes();
    raw.extend(c.body.unwrap_or(&[]));
    stream.write_all(&raw).and_then(|_| stream.flush()).map_err(|_| NetError::Connect)?;
    read_response(&mut BufReader::new(stream), c.limit).ok_or(NetError::Response)
}
fn read_response<T: BufRead>(r: &mut T, limit: usize) -> Option<(u16, Vec<u8>)> {
    let (status, heads) = loop {
        let first = line(r)?;
        let mut parts = first.split_whitespace();
        parts.next().filter(|v| v.starts_with("HTTP/"))?;
        let status: u16 = parts.next()?.parse().ok()?;
        let h = headers(r)?;
        if status != 100 {
            break (status, h);
        }
    };
    let get = |n: &str| heads.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.as_str());
    let mut body = vec![];
    if status == 204 || status == 304 {
        return Some((status, body));
    }
    if get("Transfer-Encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        loop {
            let size = line(r)?;
            let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
            if size == 0 || body.len() >= limit {
                return Some((status, body));
            }
            let take = size.min(limit - body.len());
            let before = body.len();
            read_some(r, take, &mut body)?;
            if body.len() - before < take {
                return None;
            }
            if take < size {
                return Some((status, body));
            }
            line(r)?;
        }
    }
    let size = get("Content-Length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(limit).min(limit);
    read_some(r, size, &mut body)?;
    Some((status, body))
}
/// Lee hasta `n` bytes. Muchos equipos cierran la conexión TLS sin despedirse: eso cuenta como fin de datos.
fn read_some<T: BufRead>(r: &mut T, n: usize, out: &mut Vec<u8>) -> Option<()> {
    match r.by_ref().take(n as u64).read_to_end(out) {
        Ok(_) => Some(()),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Some(()),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn respuestas() {
        let r = |t: &str, n| read_response(&mut BufReader::new(t.as_bytes()), n);
        assert_eq!(r("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabcdef", 10).unwrap(), (200, b"abc".to_vec()));
        assert_eq!(r("HTTP/1.0 200 OK\n\nhola", 10).unwrap(), (200, b"hola".to_vec()));
        assert_eq!(r("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=1\r\nde\r\n0\r\n\r\n", 99).unwrap().1, b"abcde");
        assert!(r("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n9\r\nabc", 99).is_none());
        assert_eq!(r("HTTP/1.1 200 OK\r\n\r\nabcdef", 4).unwrap().1.len(), 4);
        assert!(r("basura", 4).is_none());
    }
}
