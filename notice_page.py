"""Página de aviso para clientes suspendidos.

La RB redirige el tráfico web (TCP 80) de la lista `morosos` a este pequeño servidor. Cualquier dirección que
pida el cliente recibe la misma página (los teléfonos la muestran como «Iniciar sesión en la red»).
Solo sirve HTML estático con el texto configurado en RecordNet; no tiene formularios ni acceso al panel.
"""
import html
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import bank_logos
import service_cuts

# Todo va en la misma página: el cliente suspendido no tiene internet para cargar fuentes ni imágenes.
PAGE = """<!DOCTYPE html><html lang="es"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title}</title><style>
*{{box-sizing:border-box}}
body{{margin:0;font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;background:#f2f3f5;color:#14181f;
min-height:100vh;display:flex;align-items:center;justify-content:center;padding:20px;-webkit-font-smoothing:antialiased}}
main{{background:#fff;width:100%;max-width:440px;border-radius:20px;padding:30px 26px 24px;box-shadow:0 1px 2px rgba(16,24,40,.06),0 12px 32px rgba(16,24,40,.08)}}
.brand{{font-size:15px;font-weight:700;letter-spacing:-.2px;color:#14181f;display:flex;align-items:center;gap:9px;margin-bottom:26px}}
.brand svg{{width:26px;height:26px;flex-shrink:0;display:block}}
.status{{display:inline-block;font-size:12px;font-weight:600;color:#b42318;background:#fef3f2;border:1px solid #fecdca;border-radius:999px;padding:4px 10px;margin-bottom:12px}}
h1{{font-size:24px;line-height:1.25;letter-spacing:-.3px;margin:0 0 10px}}
p{{margin:0 0 10px;line-height:1.55;color:#475467;font-size:15px;white-space:pre-line}}
.hi{{color:#14181f;font-weight:600}}
.pay{{margin:24px 0 0;padding-top:20px;border-top:1px solid #eaecf0}}
.pay h2{{font-size:12px;font-weight:600;text-transform:uppercase;letter-spacing:.8px;color:#667085;margin:0 0 12px}}
.acc{{display:flex;align-items:center;gap:12px;padding:12px;border:1px solid #eaecf0;border-radius:14px;margin-bottom:8px}}
.logo{{width:42px;height:42px;border-radius:11px;overflow:hidden;flex-shrink:0;display:flex;align-items:center;justify-content:center;color:#fff;font-weight:800;font-size:12px;letter-spacing:.3px}}
.info{{flex:1;min-width:0}}.info b{{display:block;font-size:14px}}
.num{{font:600 16px/1.3 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;letter-spacing:.5px;color:#14181f;overflow-wrap:anywhere}}
.copy{{border:1px solid #d0d5dd;background:#fff;color:#344054;font-size:13px;font-weight:600;border-radius:9px;padding:8px 11px;cursor:pointer;flex-shrink:0}}
.copy.ok{{border-color:#abefc6;background:#ecfdf3;color:#067647}}
.call{{display:block;text-align:center;margin-top:18px;background:#14181f;color:#fff;text-decoration:none;padding:14px;border-radius:12px;font-weight:600;font-size:15px}}
small{{display:block;text-align:center;color:#98a2b3;font-size:12px;margin-top:18px;line-height:1.5}}
</style></head><body><main>
<div class="brand"><svg viewBox="0 0 60 60" aria-hidden="true"><rect width="60" height="60" rx="14" fill="#FF6A3D"/><circle cx="16" cy="44" r="5" fill="#111114"/><path d="M16 31a13 13 0 0 1 13 13M16 20a24 24 0 0 1 24 24" fill="none" stroke="#111114" stroke-width="5" stroke-linecap="round"/></svg>{company}</div>
<span class="status">Pago pendiente</span>
<h1>{title}</h1>{greeting}<p>{text}</p>
{accounts}{phone}
<small>Cuando se registre tu pago, el servicio vuelve en menos de un minuto.</small>
</main><script>
document.querySelectorAll('.copy').forEach(function(b){{b.addEventListener('click',function(){{
var t=b.getAttribute('data-n'),ok=function(){{b.textContent='Copiado';b.className='copy ok';setTimeout(function(){{b.textContent='Copiar';b.className='copy'}},1800)}};
var f=function(){{var a=document.createElement('textarea');a.value=t;a.setAttribute('readonly','');a.style.position='fixed';a.style.opacity='0';document.body.appendChild(a);a.select();
try{{document.execCommand('copy');ok()}}catch(e){{}}document.body.removeChild(a)}};
if(navigator.clipboard&&window.isSecureContext){{navigator.clipboard.writeText(t).then(ok,f)}}else f()}})}});
</script></body></html>"""

# Colores de cada banco para la marca de la cuenta (no se usan sus logotipos).
BANKS = {'BHD': ('BHD', '#0f8a43'), 'BANRESERVAS': ('BR', '#0a4ea2'), 'RESERVAS': ('BR', '#0a4ea2'),
         'POPULAR': ('BP', '#0b2a63'), 'SCOTIABANK': ('S', '#d81e05'), 'BANCO SANTA CRUZ': ('SC', '#0d3b66'),
         'APAP': ('AP', '#00843d'), 'BANESCO': ('B', '#0a7d3b'), 'PROMERICA': ('P', '#00703c'), 'LOPEZ DE HARO': ('LH', '#7a1f2b')}


LOGO_KEYS = {'BHD': 'BHD', 'BANRESERVAS': 'BANRESERVAS', 'RESERVAS': 'BANRESERVAS', 'POPULAR': 'POPULAR'}


def bank_logo(name):
    key = ' '.join(str(name).upper().replace('BANCO ', '').split())
    for k, logo in LOGO_KEYS.items():
        if k in key or (key and key in k):
            return bank_logos.LOGOS.get(logo, '')
    return ''


def bank_mark(name):
    key = ' '.join(str(name).upper().replace('BANCO ', '').split())
    for k, (txt, color) in BANKS.items():
        if k in key or key in k:
            return txt, color
    letters = ''.join(w[0] for w in key.split()[:2]) or '$'
    return letters, '#475467'


def render(cfg, client=None):
    e = lambda v: html.escape(str(v or ''))
    name = (client or {}).get('comment') or ''
    phone = cfg.get('notice_phone') or ''
    digits = ''.join(ch for ch in phone if ch.isdigit() or ch == '+')
    rows = []
    for acc in cfg.get('notice_accounts') or []:
        txt, color = bank_mark(acc.get('bank', ''))
        logo = bank_logo(acc.get('bank', ''))
        mark = (f'<img class="logo" src="{logo}" alt="" width="42" height="42">' if logo else
                f'<span class="logo" style="background:{color}" aria-hidden="true">{e(txt)}</span>')
        rows.append(f'<div class="acc">{mark}'
                    f'<span class="info"><b>{e(acc.get("bank"))}</b><span class="num">{e(acc.get("number"))}</span></span>'
                    f'<button type="button" class="copy" data-n="{e(acc.get("number"))}">Copiar</button></div>')
    accounts = f'<section class="pay"><h2>Puede realizar su pago en</h2>{"".join(rows)}</section>' if rows else ''
    return PAGE.format(title=e(cfg.get('notice_title')), company=e(cfg.get('company_name')),
                       greeting=f'<p class="hi">Hola, {e(name)}.</p>' if name else '', text=e(cfg.get('notice_text')),
                       accounts=accounts,
                       phone=f'<a class="call" href="tel:{e(digits)}">Llamar al {e(phone)}</a>' if phone else '')


def handler(snapshot):
    class Notice(BaseHTTPRequestHandler):
        server_version = 'RecordNet'
        sys_version = ''

        def do_GET(self):
            try:
                client = service_cuts.client_by_ip(snapshot(), self.client_address[0])
                raw = render(service_cuts.settings(), client).encode()
            except Exception:
                raw = render(service_cuts.DEFAULTS).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'text/html; charset=utf-8')
            self.send_header('Content-Length', str(len(raw)))
            self.send_header('Cache-Control', 'no-store')
            self.send_header('Connection', 'close')
            self.end_headers()
            if self.command != 'HEAD':
                self.wfile.write(raw)

        do_HEAD = do_GET

        def do_POST(self):
            self.do_GET()

        def log_message(self, *args):
            pass
    return Notice


def start(snapshot, port=8090, bind='0.0.0.0'):
    try:
        server = ThreadingHTTPServer((bind, port), handler(snapshot))
    except OSError:
        return None
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True, name='recordnet-aviso').start()
    return server
