"""Server-side authenticated encryption for the single local router connection.

The master key is separate from the encrypted record/database. Production may
supply RECORDNET_MASTER_KEY_FILE pointing to a separately mounted secret.
"""
import base64
import json
import os
from pathlib import Path
import stat
import tempfile
from cryptography.fernet import Fernet, InvalidToken

ROOT=Path(__file__).resolve().parent
RECORD_PATH=ROOT/'.local'/'connections'/'router.enc'
KEY_PATH=Path(os.environ.get('RECORDNET_MASTER_KEY_FILE',str(ROOT/'.local'/'keys'/'master.key')))

class VaultError(Exception):pass

def exists():return RECORD_PATH.is_file()

WINDOWS=os.name=='nt'
NOFOLLOW=getattr(os,'O_NOFOLLOW',0)
BINARY=getattr(os,'O_BINARY',0)

def private_read(path):
    fd=os.open(path,os.O_RDONLY|NOFOLLOW|BINARY)
    try:
        info=os.fstat(fd)
        # On Windows access is restricted with NTFS permissions on the .local folder (install script).
        if not stat.S_ISREG(info.st_mode) or (not WINDOWS and (info.st_uid!=os.getuid() or stat.S_IMODE(info.st_mode)&0o077)):
            raise VaultError('El archivo de conexión o su clave requiere permisos privados (600).')
        if info.st_size>100000:raise VaultError('El archivo de conexión guardada no es válido.')
        with os.fdopen(fd,'rb',closefd=False) as stream:return stream.read()
    finally:os.close(fd)

def atomic_write(path,value):
    path.parent.mkdir(parents=True,exist_ok=True,mode=0o700)
    fd,name=tempfile.mkstemp(dir=path.parent,prefix='.recordnet-')
    try:
        with os.fdopen(fd,'wb') as stream:
            stream.write(value);stream.flush();os.fsync(stream.fileno())
        os.replace(name,path)
    finally:
        if os.path.exists(name):os.unlink(name)

def cipher(create=False):
    if not KEY_PATH.exists():
        if not create or exists() or os.environ.get('RECORDNET_MASTER_KEY_FILE'):
            raise VaultError('No se encuentra la clave de cifrado. Restaura la clave original o elimina la conexión guardada y vuelve a conectar.')
        KEY_PATH.parent.mkdir(parents=True,exist_ok=True,mode=0o700)
        try:
            fd=os.open(KEY_PATH,os.O_WRONLY|os.O_CREAT|os.O_EXCL|NOFOLLOW|BINARY,0o600)
            with os.fdopen(fd,'wb') as stream:stream.write(Fernet.generate_key());stream.flush();os.fsync(stream.fileno())
        except FileExistsError:pass
    return Fernet(private_read(KEY_PATH).strip())

def save(config):
    """Never persist SSLContext; rebuild TLS validation on each process start."""
    try:
        credentials=base64.b64decode(config['auth'],validate=True).decode().split(':',1)
        payload={'version':1,'host':config['host'],'port':config['port'],'username':credentials[0],'password':credentials[1],'ca':config.get('ca',''),'write_enabled':config.get('write_enabled') is True}
        token=cipher(create=True).encrypt(json.dumps(payload).encode())
        atomic_write(RECORD_PATH,token)
    except VaultError:raise
    except (OSError,ValueError,KeyError,IndexError):raise VaultError('No se pudo guardar la conexión cifrada. Revisa el almacenamiento y los permisos.') from None

def load():
    if not exists():return None
    try:
        payload=json.loads(cipher().decrypt(private_read(RECORD_PATH)))
        if not isinstance(payload,dict) or payload.pop('version',None)!=1:raise ValueError()
        return payload
    except VaultError:raise
    except (OSError,ValueError,InvalidToken):raise VaultError('No se pudo descifrar la conexión guardada. Revisa la clave o vuelve a configurar la conexión.') from None

def forget():
    try:RECORD_PATH.unlink(missing_ok=True)
    except OSError:raise VaultError('No se pudo eliminar la conexión guardada.') from None

# --- Equipos adicionales (switch, OLT): un registro cifrado por equipo -------------
DEVICE_NAMES={'olt'}

def device_path(name):
    if name not in DEVICE_NAMES:raise VaultError('Equipo no válido.')
    return RECORD_PATH.parent/f'{name}.enc'

def device_exists(name):return device_path(name).is_file()

def save_device(name,payload):
    try:atomic_write(device_path(name),cipher(create=True).encrypt(json.dumps({'version':1,**payload}).encode()))
    except VaultError:raise
    except (OSError,ValueError,TypeError):raise VaultError('No se pudo guardar el acceso cifrado del equipo.') from None

def load_device(name):
    path=device_path(name)
    if not path.is_file():return None
    try:
        payload=json.loads(cipher().decrypt(private_read(path)))
        if not isinstance(payload,dict) or payload.pop('version',None)!=1:raise ValueError()
        return payload
    except VaultError:raise
    except (OSError,ValueError,InvalidToken):raise VaultError('No se pudo descifrar el acceso guardado del equipo.') from None

def forget_device(name):
    try:device_path(name).unlink(missing_ok=True)
    except OSError:raise VaultError('No se pudo eliminar el acceso guardado del equipo.') from None
