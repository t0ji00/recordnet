//! Cifrado de las conexiones guardadas (formato Fernet: AES-128-CBC + HMAC-SHA256), compatible con los
//! archivos `.enc` y la clave `master.key` que creó la versión en Python.
use crate::config::data_dir;
use crate::util::*;
use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::{engine::general_purpose::{STANDARD, URL_SAFE}, Engine};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const PERMS: &str = "El archivo de conexión o su clave requiere permisos privados (600).";

fn bad<T>(m: &str) -> R<T> {
    err_st(500, m)
}
fn record_path() -> PathBuf {
    data_dir().join("connections").join("router.enc")
}
fn key_path() -> PathBuf {
    std::env::var_os("RECORDNET_MASTER_KEY_FILE").map(PathBuf::from).unwrap_or_else(|| data_dir().join("keys").join("master.key"))
}
pub fn exists() -> bool {
    record_path().is_file()
}

// ---------------------------------------------------------------- Fernet
pub struct Fernet {
    sign: [u8; 16],
    enc: [u8; 16],
}
impl Fernet {
    pub fn generate_key() -> String {
        let mut k = [0u8; 32];
        getrandom::fill(&mut k).expect("sin números aleatorios del sistema");
        URL_SAFE.encode(k)
    }
    pub fn new(key: &[u8]) -> Option<Fernet> {
        let raw = URL_SAFE.decode(key).ok().filter(|r| r.len() == 32)?;
        Some(Fernet { sign: raw[..16].try_into().ok()?, enc: raw[16..].try_into().ok()? })
    }
    fn mac(&self, data: &[u8]) -> Hmac<sha2::Sha256> {
        let mut m = <Hmac<sha2::Sha256> as Mac>::new_from_slice(&self.sign).unwrap();
        m.update(data);
        m
    }
    pub fn encrypt(&self, data: &[u8]) -> String {
        let mut iv = [0u8; 16];
        getrandom::fill(&mut iv).expect("sin números aleatorios del sistema");
        let mut out = vec![0x80];
        out.extend((now() as u64).to_be_bytes());
        out.extend(iv);
        out.extend(cbc::Encryptor::<aes::Aes128>::new(&self.enc.into(), &iv.into()).encrypt_padded_vec_mut::<Pkcs7>(data));
        let tag = self.mac(&out).finalize().into_bytes();
        out.extend(tag);
        URL_SAFE.encode(out)
    }
    pub fn decrypt(&self, token: &[u8]) -> Option<Vec<u8>> {
        let raw = URL_SAFE.decode(token.trim_ascii()).ok()?;
        if raw.len() < 73 || raw[0] != 0x80 {
            return None;
        }
        let (body, tag) = raw.split_at(raw.len() - 32);
        self.mac(body).verify_slice(tag).ok()?;
        let iv: [u8; 16] = body[9..25].try_into().ok()?;
        cbc::Decryptor::<aes::Aes128>::new(&self.enc.into(), &iv.into()).decrypt_padded_vec_mut::<Pkcs7>(&body[25..]).ok()
    }
}

// ---------------------------------------------------------------- archivos privados
fn private_read(path: &Path) -> R<Vec<u8>> {
    let link = std::fs::symlink_metadata(path)?;
    if !link.is_file() {
        return bad(PERMS);
    }
    let mut f = std::fs::File::open(path)?;
    let info = f.metadata()?;
    // En Windows el acceso lo limitan los permisos NTFS de la carpeta .local (script de instalación).
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if info.mode() & 0o077 != 0 {
            return bad(PERMS);
        }
    }
    if info.len() > 100_000 {
        return bad("El archivo de conexión guardada no es válido.");
    }
    let mut out = vec![];
    f.read_to_end(&mut out)?;
    Ok(out)
}
fn private_dir(path: &Path) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    if !dir.is_dir() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}
/// Escribe en un archivo temporal y lo cambia de una vez, para no dejar nunca uno a medias.
pub fn atomic_write(path: &Path, value: &[u8]) -> std::io::Result<()> {
    private_dir(path)?;
    let tmp = path.with_file_name(format!(".recordnet-{}", uuid4()));
    let done = (|| {
        let mut f = create_private(&tmp)?;
        f.write_all(value)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

fn cipher(create: bool) -> R<Fernet> {
    let path = key_path();
    if !path.exists() {
        if !create || exists() || std::env::var_os("RECORDNET_MASTER_KEY_FILE").is_some() {
            return bad("No se encuentra la clave de cifrado. Restaura la clave original o elimina la conexión guardada y vuelve a conectar.");
        }
        private_dir(&path)?;
        match create_private(&path) {
            Ok(mut f) => {
                f.write_all(Fernet::generate_key().as_bytes())?;
                f.sync_all()?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    let raw = private_read(&path)?;
    Fernet::new(raw.trim_ascii()).ok_or_else(|| Fail::internal("clave no válida"))
}
/// Los errores con mensaje propio pasan tal cual; los demás se cambian por `msg`.
fn or_msg<T>(r: R<T>, msg: &str) -> R<T> {
    r.map_err(|e| if e.internal { Fail::st(500, msg) } else { e })
}
fn store(path: &Path, payload: &Value) -> R<()> {
    let token = cipher(true)?.encrypt(payload.to_string().as_bytes());
    Ok(atomic_write(path, token.as_bytes())?)
}
fn open(path: &Path) -> R<Value> {
    let raw = cipher(false)?.decrypt(&private_read(path)?).ok_or_else(|| Fail::internal("no se pudo descifrar"))?;
    let mut v: Value = serde_json::from_slice(&raw)?;
    match v.as_object_mut().and_then(|o| o.shift_remove("version")) {
        Some(n) if n == json!(1) => Ok(v),
        _ => Err(Fail::internal("versión desconocida")),
    }
}

// ---------------------------------------------------------------- conexión de la RB
pub fn save(config: &crate::router::RouterConfig) -> R<()> {
    let run = || -> R<()> {
        let raw = STANDARD.decode(&config.auth).map_err(|_| Fail::internal("auth"))?;
        let raw = String::from_utf8(raw).map_err(|_| Fail::internal("auth"))?;
        let (user, password) = raw.split_once(':').ok_or_else(|| Fail::internal("auth"))?;
        store(&record_path(), &json!({"version": 1, "host": config.host, "port": config.port, "username": user, "password": password,
            "ca": config.ca, "write_enabled": config.write_enabled}))
    };
    or_msg(run(), "No se pudo guardar la conexión cifrada. Revisa el almacenamiento y los permisos.")
}
pub fn load() -> R<Option<Value>> {
    if !exists() {
        return Ok(None);
    }
    or_msg(open(&record_path()), "No se pudo descifrar la conexión guardada. Revisa la clave o vuelve a configurar la conexión.").map(Some)
}
fn unlink(path: &Path, msg: &str) -> R<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => bad(msg),
        _ => Ok(()),
    }
}
pub fn forget() -> R<()> {
    unlink(&record_path(), "No se pudo eliminar la conexión guardada.")
}

// ---------------------------------------------------------------- OLT
fn olt_path() -> PathBuf {
    data_dir().join("connections").join("olt.enc")
}
pub fn olt_exists() -> bool {
    olt_path().is_file()
}
pub fn save_olt(payload: &Value) -> R<()> {
    or_msg(store(&olt_path(), &merge(&json!({"version": 1}), payload)), "No se pudo guardar el acceso cifrado del equipo.")
}
pub fn load_olt() -> R<Option<Value>> {
    if !olt_exists() {
        return Ok(None);
    }
    or_msg(open(&olt_path()), "No se pudo descifrar el acceso guardado del equipo.").map(Some)
}
pub fn forget_olt() -> R<()> {
    unlink(&olt_path(), "No se pudo eliminar el acceso guardado del equipo.")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vector_oficial_de_fernet() {
        // Vector de prueba de la especificación de Fernet (generate.json).
        let f = Fernet::new(b"cw_0x689RpI-jtRR7oE8h_eQsKImvJapLeSbXpwF4e4=").unwrap();
        let token = b"gAAAAAAdwJ6wAAECAwQFBgcICQoLDA0ODy021cpGVWKZ_eEwCGM4BLLF_5CV9dOPmrhuVUPgJobwOz7JcbmrR64jVmpU4IwqDA==";
        assert_eq!(f.decrypt(token).unwrap(), b"hello");
    }
    #[test]
    fn ida_y_vuelta_y_token_alterado() {
        let f = Fernet::new(Fernet::generate_key().as_bytes()).unwrap();
        let t = f.encrypt("contraseña:con:dos puntos".as_bytes());
        assert_eq!(f.decrypt(t.as_bytes()).unwrap(), "contraseña:con:dos puntos".as_bytes());
        let mut b = t.into_bytes();
        b[40] = if b[40] == b'A' { b'B' } else { b'A' };
        assert!(f.decrypt(&b).is_none());
        assert!(Fernet::new(b"corta").is_none());
    }
}
