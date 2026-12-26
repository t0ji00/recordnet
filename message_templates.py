"""Editable WhatsApp message templates.

Each template is written with friendly placeholders such as {cliente}. RecordNet
converts them into Meta's positional variables ({{1}}, {{2}}…) and sends the
values in that same order, so the text approved in Meta must match the text
shown in "Texto para Meta".
"""
import re
from datetime import date

# Order shown in the editor and in the flow.
KINDS=['upcoming','reminder','cut_notice','receipt','payment_receipt']
PAID_KINDS={'receipt','payment_receipt'}

INFO={
 'upcoming':{'title':'Recordatorio de pago','when':'Días antes del vencimiento','timing':'notice_days'},
 'reminder':{'title':'Recordatorio · Día de pago','when':'El día del vencimiento, si sigue pendiente','timing':None},
 'cut_notice':{'title':'Aviso de corte','when':'Días después del vencimiento, al aplicar No Internet','timing':'cut_days'},
 'receipt':{'title':'Confirmación de pago','when':'Al registrar el pago','timing':None},
 'payment_receipt':{'title':'Recibo','when':'Al registrar el pago, después de la confirmación','timing':None},
}

VARIABLES={
 'cliente':('Nombre del cliente','María Pérez'),
 'usuario':('Usuario PPPoE','maria12'),
 'monto':('Monto de la factura','DOP 1,500.00'),
 'plan':('Plan de internet','30 Mbps Hogar'),
 'periodo':('Período facturado','noviembre 2026'),
 'factura':('Número de factura','RN-202611-00001'),
 'fecha_vencimiento':('Fecha de vencimiento','15/11/2026'),
 'fecha_corte':('Fecha de corte','20/11/2026'),
 'fecha_pago':('Fecha de pago','14/11/2026'),
 'metodo_pago':('Forma de pago','Transferencia'),
 'referencia':('Referencia del pago','TRX-55821'),
 'empresa':('Nombre de tu empresa','RecordNet'),
}

DEFAULT_BODIES={
 'upcoming':'Hola {cliente}, te recordamos que tu factura {factura} por {monto} del plan {plan} vence el {fecha_vencimiento}. Puedes realizar tu pago desde ahora para mantener tu servicio activo. Gracias por confiar en {empresa} para tu conexión.',
 'reminder':'Hola {cliente}, hoy {fecha_vencimiento} vence tu factura {factura} por {monto}. Realiza tu pago para evitar la suspensión del servicio. Si ya pagaste, puedes ignorar este mensaje.',
 'cut_notice':'Hola {cliente}, tu servicio de internet fue suspendido el {fecha_corte} por falta de pago de la factura {factura} por {monto}. Al realizar tu pago, el servicio se restablecerá. Si ya pagaste, comunícate con nosotros.',
 'receipt':'Hola {cliente}, confirmamos que recibimos tu pago de {monto} el {fecha_pago}. Tu servicio con {empresa} está al día. ¡Gracias por tu pago!',
 'payment_receipt':'Recibo de pago\nCliente: {cliente}\nFactura: {factura}\nPeríodo: {periodo}\nPlan: {plan}\nMonto pagado: {monto}\nFecha de pago: {fecha_pago}\nForma de pago: {metodo_pago}\nReferencia: {referencia}\nGracias por tu pago.',
}
DEFAULT_NAMES={'upcoming':'recordnet_aviso_pago','reminder':'recordnet_recordatorio_pago','cut_notice':'recordnet_aviso_corte','receipt':'recordnet_pago_recibido','payment_receipt':'recordnet_recibo_pago'}

def defaults():
    return {k:{'enabled':True,'meta_name':DEFAULT_NAMES[k],'body':DEFAULT_BODIES[k]} for k in KINDS}

class TemplateError(Exception):pass

TOKEN=re.compile(r'\{([a-z_]+)\}')
MONTHS=['enero','febrero','marzo','abril','mayo','junio','julio','agosto','septiembre','octubre','noviembre','diciembre']
METHODS={'cash':'Efectivo','transfer':'Transferencia','card':'Tarjeta','other':'Otra'}

def migrate(value):
    """Accept the previous format (kind -> Meta name) and fill missing kinds."""
    out=defaults()
    if isinstance(value,dict):
        for k,v in value.items():
            if k not in out:continue
            if isinstance(v,str):out[k]['meta_name']=v
            elif isinstance(v,dict):out[k].update({f:v[f] for f in ('enabled','meta_name','body') if f in v})
    return out

def validate(value):
    if not isinstance(value,dict) or set(value)!=set(KINDS):raise TemplateError('Faltan plantillas por configurar.')
    clean={}
    for k in KINDS:
        t=value[k];title=INFO[k]['title']
        if not isinstance(t,dict) or type(t.get('enabled')) is not bool:raise TemplateError(f'{title}: estado no válido.')
        name=t.get('meta_name');body=t.get('body')
        if not isinstance(name,str) or not re.fullmatch(r'[a-z][a-z0-9_]{0,511}',name):raise TemplateError(f'{title}: el nombre en Meta solo admite minúsculas, números y guion bajo.')
        if not isinstance(body,str) or not body.strip():raise TemplateError(f'{title}: el texto no puede quedar vacío.')
        body=body.replace('\r\n','\n').strip()
        if len(body)>1024:raise TemplateError(f'{title}: Meta admite hasta 1024 caracteres.')
        unknown=sorted({v for v in TOKEN.findall(body) if v not in VARIABLES})
        if unknown:raise TemplateError(f'{title}: variable desconocida {{{unknown[0]}}}.')
        if re.search(r'\{\{|\}\}',body):raise TemplateError(f'{title}: usa variables como {{cliente}}, no {{{{1}}}}.')
        clean[k]={'enabled':t['enabled'],'meta_name':name,'body':body}
    return clean

def to_meta(body):
    """Return (text with {{n}}, ordered variable keys). Each occurrence gets its own number."""
    keys=[]
    def repl(m):
        keys.append(m[1]);return '{{%d}}'%len(keys)
    return TOKEN.sub(repl,body),keys

def warnings(body):
    out=[];stripped=body.strip()
    if TOKEN.match(stripped):out.append('Meta no acepta plantillas que empiezan con una variable.')
    if re.search(r'\{[a-z_]+\}[\s.!?¡¿,;:]*$',stripped):out.append('Meta puede rechazar plantillas que terminan con una variable; agrega texto al final.')
    return out

def fmt_date(value):
    try:return date.fromisoformat(str(value)).strftime('%d/%m/%Y')
    except (ValueError,TypeError):return ''

def fmt_money(cents,currency):
    return f'{currency} {int(cents)/100:,.2f}'

def values(job,company):
    period=str(job.get('period') or '')
    try:y,m=period.split('-');period_text=f'{MONTHS[int(m)-1]} {y}'
    except (ValueError,IndexError):period_text=period
    raw={
     'cliente':job.get('customer_name') or job.get('username'),
     'usuario':job.get('username'),
     'monto':fmt_money(job.get('amount_cents') or 0,job.get('currency') or ''),
     'plan':job.get('plan_name'),
     'periodo':period_text,
     'factura':job.get('invoice_number'),
     'fecha_vencimiento':fmt_date(job.get('due_date')),
     'fecha_corte':fmt_date(job.get('cut_date')),
     'fecha_pago':fmt_date(job.get('paid_date')),
     'metodo_pago':METHODS.get(job.get('method'),''),
     'referencia':job.get('reference'),
     'empresa':company,
    }
    # Meta rejects empty parameters and parameters with newlines/tabs.
    return {k:re.sub(r'\s+',' ',str(v or '')).strip()[:300] or 'N/A' for k,v in raw.items()}

def sample_values(company):
    v={k:s for k,(_,s) in VARIABLES.items()};v['empresa']=company or 'RecordNet';return v

def render(body,vals):
    return TOKEN.sub(lambda m:vals.get(m[1],m[0]),body)

def parameters(body,vals):
    return [vals[k] for k in to_meta(body)[1]]

def catalog(templates,company):
    """Data for the editor: metadata, Meta text and preview per template."""
    sample=sample_values(company)
    return {'kinds':KINDS,'info':INFO,'variables':{k:{'label':l,'sample':s} for k,(l,s) in VARIABLES.items()},
            'defaults':defaults(),
            'meta':{k:{'text':to_meta(t['body'])[0],'variables':to_meta(t['body'])[1],'preview':render(t['body'],sample),'warnings':warnings(t['body'])} for k,t in templates.items()}}
