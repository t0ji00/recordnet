"""Outbound template messages to Meta Cloud API. Token stays in process memory."""
import json
import re
import message_templates as mt
from urllib import request,error

TOKEN=None
class WhatsAppError(Exception):
    def __init__(self,message,unknown=False):super().__init__(message);self.unknown=unknown

def configure(token):
    global TOKEN
    if not isinstance(token,str) or not 20<=len(token)<=8192 or '\n' in token or '\r' in token:raise WhatsAppError('El token de Meta no tiene un formato válido.')
    TOKEN=token

def phone(value):
    digits=re.sub(r'[\s()+.\-]','',str(value))
    # Números dominicanos escritos sin el código de país (809/829/849 + 7 dígitos).
    if re.fullmatch(r'(?:809|829|849)\d{7}',digits):digits='1'+digits
    if not re.fullmatch(r'[1-9]\d{7,14}',digits):raise WhatsAppError('El teléfono debe incluir código de país, por ejemplo +1 809 555 0123.')
    return digits

def template_payload(job,settings):
    tpl=mt.migrate(settings.get('templates')).get(job['kind'])
    if not tpl:raise WhatsAppError('No hay plantilla para este tipo de mensaje.')
    name=tpl['meta_name']
    if not re.fullmatch(r'[a-z][a-z0-9_]{0,511}',name):raise WhatsAppError('Nombre de plantilla de Meta no válido.')
    params=mt.parameters(tpl['body'],mt.values(job,settings.get('company_name') or 'RecordNet'))
    body={'name':name,'language':{'code':settings['language']}}
    if params:body['components']=[{'type':'body','parameters':[{'type':'text','text':v} for v in params]}]
    return {'messaging_product':'whatsapp','to':phone(job['phone']),'type':'template','template':body}

def send(job,settings):
    if not TOKEN:raise WhatsAppError('Configura el token de WhatsApp Business en esta sesión.')
    number=settings.get('phone_number_id','');version=settings.get('api_version','')
    if not re.fullmatch(r'\d{5,30}',number) or not re.fullmatch(r'v\d{1,3}\.0',version):raise WhatsAppError('Revisa el ID del número y la versión de la API de Meta.')
    payload=template_payload(job,settings)
    req=request.Request(f'https://graph.facebook.com/{version}/{number}/messages',data=json.dumps(payload).encode(),headers={'Authorization':'Bearer '+TOKEN,'Content-Type':'application/json'},method='POST')
    class NoRedirect(request.HTTPRedirectHandler):
        def redirect_request(self,*args,**kwargs):return None
    opener=request.build_opener(NoRedirect(),request.ProxyHandler({}))
    try:
        with opener.open(req,timeout=15) as response:data=json.loads(response.read(100001))
        mid=(data.get('messages') or [{}])[0].get('id')
        if not isinstance(mid,str) or not mid:raise WhatsAppError('Meta no confirmó el envío. Revisa el mensaje antes de reintentar.',True)
        return mid
    except error.HTTPError as exc:
        status=exc.code;exc.close()
        raise WhatsAppError(f'Meta rechazó el envío (HTTP {status}). Revisa el token, el número y la aprobación de la plantilla.',unknown=status>=500)
    except (error.URLError,TimeoutError,OSError,ValueError):raise WhatsAppError('No se pudo confirmar el envío con Meta. Revisa antes de reintentar para evitar duplicados.',True)
