"""Validated PPPoE account operations. No arbitrary RouterOS command proxy."""
import client_usage
import hashlib
import ipaddress
import json
import re

SECRET_FIELDS = ['.id', 'name', 'profile', 'service', 'disabled', 'comment', 'local-address', 'remote-address', 'caller-id', 'routes', 'limit-bytes-in', 'limit-bytes-out']
EDITABLE = set(SECRET_FIELDS) - {'.id'} | {'password'}

class ClientError(Exception):
    def __init__(self, message, status=400):
        super().__init__(message)
        self.status = status


def version(record):
    return hashlib.sha256(json.dumps({k: record.get(k, '') for k in SECRET_FIELDS}, sort_keys=True).encode()).hexdigest()


def validate_fields(fields, creating=False):
    if not isinstance(fields, dict) or not fields or set(fields)-EDITABLE:
        raise ClientError('Campos de cliente no permitidos o vacíos.')
    result = {}
    for key, value in fields.items():
        if not isinstance(value, str) or any(ord(c)<32 and c not in '\n\t' for c in value):
            raise ClientError('El formato de los campos no es válido.')
        if len(value) > (2000 if key in ('comment','routes') else 256):
            raise ClientError('Un campo supera la longitud permitida.')
        if key in ('name','profile') and (not value.strip() or '\n' in value or '\t' in value):
            raise ClientError('Usuario y perfil son obligatorios y deben ocupar una línea.')
        if key == 'password' and not value:
            raise ClientError('La contraseña nueva no puede estar vacía.')
        if key == 'service' and value not in ('pppoe','any'):
            raise ClientError('Solo se administran cuentas PPPoE.')
        if key == 'disabled' and value not in ('true','false'):
            raise ClientError('Estado de cuenta no válido.')
        if key in ('local-address','remote-address') and value:
            try:
                ipaddress.IPv4Address(value)
            except ValueError:
                raise ClientError('Las direcciones del cliente deben ser IPv4 válidas; déjalas vacías para heredar el perfil.')
        if key in ('limit-bytes-in','limit-bytes-out') and (not value.isdigit() or int(value)>2**63-1):
            raise ClientError('Los límites de bytes deben ser enteros positivos o cero.')
        if key == 'routes' and value:
            for route in value.split(','):
                parts=route.strip().split()
                try:
                    if not 1 <= len(parts) <= 3: raise ValueError()
                    ipaddress.IPv4Network(parts[0], strict=False)
                    if len(parts)>1: ipaddress.IPv4Address(parts[1])
                    if len(parts)>2 and (not parts[2].isdigit() or int(parts[2])>255): raise ValueError()
                except ValueError:
                    raise ClientError('Ruta no válida. Usa red/prefijo gateway métrica, separadas por comas.')
        result[key]=value
    if creating and (not all(result.get(k) for k in ('name','profile','password')) or result.get('service')!='pppoe'):
        raise ClientError('Para crear un cliente indica usuario, contraseña, perfil y servicio PPPoE.')
    return result


def perform(config, action, body, read, mutate):
    if action not in ('create','update','delete','disconnect'):
        raise ClientError('Acción no disponible.',404)
    if not config.get('write_enabled'):
        raise ClientError('La conexión es de solo lectura. Reconecta con gestión PPPoE habilitada y un usuario autorizado para escribir.',403)
    records=read(config,'ppp/secret',SECRET_FIELDS)
    current=None
    if action!='create':
        rid=body.get('id','')
        if not isinstance(rid,str) or not re.fullmatch(r'\*[0-9A-Fa-f]+',rid):
            raise ClientError('Identificador de cuenta no válido.')
        current=next((r for r in records if r.get('.id')==rid),None)
        if not current or current.get('service','any') not in ('pppoe','any'):
            raise ClientError('La cuenta PPPoE ya no existe o es externa.',409)
        if body.get('version')!=version(current):
            raise ClientError('La cuenta cambió desde la última consulta. Actualiza y vuelve a abrir su ficha.',409)
    if action in ('create','update'):
        fields=validate_fields(body.get('fields'),action=='create')
        name=fields.get('name',current.get('name') if current else '')
        if any(r.get('name')==name and (not current or r.get('.id')!=current['.id']) for r in records):
            raise ClientError('Ya existe un usuario con ese nombre.',409)
        if 'profile' in fields and not any(p.get('name')==fields['profile'] for p in read(config,'ppp/profile',['name'])):
            raise ClientError('El perfil seleccionado ya no existe. Actualiza la lista.',409)
        mutate(config,'PUT' if action=='create' else 'PATCH','ppp/secret'+('/'+current['.id'] if current else ''),fields)
        return 'Cliente creado en la RB.' if action=='create' else 'Cambios guardados en la RB. Las sesiones activas pueden requerir reconexión para aplicar el nuevo perfil.'
    if body.get('confirm')!=current.get('name'):
        raise ClientError('Escribe el nombre exacto del usuario para confirmar.')
    if action=='delete':
        mutate(config,'DELETE','ppp/secret/'+current['.id'])
        return 'Cuenta eliminada. Las sesiones que ya estaban conectadas pueden seguir activas hasta desconectarse.'
    sessions=read(config,'ppp/active',['.id','name','service'])
    count=0
    for session in sessions:
        sid=session.get('.id','')
        if session.get('name')==current['name'] and session.get('service')=='pppoe' and re.fullmatch(r'\*[0-9A-Fa-f]+',sid):
            try:
                client_usage.note_action(current['name'],'disconnect')
                mutate(config,'DELETE','ppp/active/'+sid)
            except Exception:
                raise ClientError('No se completó la desconexión de todas las sesiones. Actualiza antes de reintentar; algunas pueden haberse cerrado.',502)
            count+=1
    return f'{count} sesiones desconectadas. El equipo puede reconectarse si la cuenta está habilitada.'
