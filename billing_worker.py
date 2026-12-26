"""Cooperative scheduler. The local process must remain open for timed actions."""
import threading
import time
import billing
import billing_service
import plan_catalog
import suspension_plan
import whatsapp_sender as wa

LAST_TICK=None
LAST_ERROR=''

def tick(local,snapshot,read,mutate,send=wa.send):
    global LAST_TICK,LAST_ERROR
    with local['lock']:billing.sync_zones(local.get('snapshot'))
    cfg=billing.settings();LAST_TICK=time.time();LAST_ERROR=''
    if cfg['automation_enabled'] or cfg.get('invoicing_enabled'):
        # Facturas del mes: con el flujo automático o con "solo facturación" (sin WhatsApp).
        with local['lock']:
            now=billing.settings()
            if (now['automation_enabled'] or now.get('invoicing_enabled')) and local.get('snapshot'):billing.generate(local['snapshot'])
    if cfg['automation_enabled']:
        billing.plan_notifications();billing.plan_cuts()
    if cfg['whatsapp_enabled'] and wa.TOKEN:
        for _ in range(10):
            with local['lock']:
                cfg=billing.settings()
                if not cfg['whatsapp_enabled'] or not wa.TOKEN:break
                job=billing.next_message()
                if not job:break
                try:
                    mid=send(job,cfg);billing.finish_message(job,'sent',mid)
                except wa.WhatsAppError as exc:billing.finish_message(job,'unknown' if exc.unknown else 'failed',error=str(exc))
                except Exception:billing.finish_message(job,'unknown',error='No se pudo confirmar el envío; verifica antes de reintentar.')
    for _ in range(5):
        with local['lock']:
            router=local.get('router')
            if not router:break
            cfg=billing.settings()
            job=billing.next_action(router['host'],allow_cuts=cfg['automation_enabled'] and cfg['whatsapp_enabled'] and bool(wa.TOKEN))
            if not job:break
            if job['kind']=='restore' and billing.other_overdue(job):
                billing.finish_action(job,'waiting_payment',error='Quedan facturas vencidas pendientes de pago.');continue
            original=job.get('original_plan_id')
            try:
                fresh=snapshot(router,local.get('snapshot'));local['snapshot']=fresh
                client=next((c for c in fresh['clients'] if c['id']==job['client_id']),None)
                if not client:raise billing.BillingError('El cliente no aparece en la RB; requiere revisión.')
                if job['kind']=='cut':
                    if client.get('suspended'):raise billing.BillingError('La cuenta ya estaba suspendida fuera de esta acción. Revisa antes de reintentar.')
                    original=(client.get('commercial_plan') or {}).get('plan_id')
                    if not original or original==suspension_plan.PLAN_ID:raise billing.BillingError('No se pudo identificar el plan para restaurarlo después.')
                    target=suspension_plan.plan(router['host'])
                else:
                    if not client.get('suspended'):
                        billing.finish_action(job,'done');continue
                    if (client.get('commercial_plan') or {}).get('binding_kind')!='suspension':raise billing.BillingError('El estado del cliente cambió manualmente; requiere revisión.')
                    target=next((p for p in plan_catalog.catalog()['plans'] if p['id']==original and p['host']==router['host']),None)
                    if not target or not target['active']:raise billing.BillingError('El plan original ya no está activo. Restaura el servicio desde la ficha del cliente.')
                # Claim is persisted before the network call; interrupted writes become "unknown".
                billing.finish_action(job,'running',original_plan_id=original)
                billing_service.change_plan(router,client,target,read,mutate)
                local['snapshot']=snapshot(router,fresh)
                billing.finish_action(job,'done',original_plan_id=original)
                if job['kind']=='cut':billing.queue_cut_notice(job['invoice_id'])
            except Exception:
                billing.finish_action(job,'unknown',error='No se confirmó la operación completa. Revisa el cliente en la RB antes de reintentar.',original_plan_id=original)

def start(local,snapshot,read,mutate):
    billing.recover_interrupted()
    def loop():
        global LAST_ERROR
        while True:
            try:tick(local,snapshot,read,mutate)
            except Exception:LAST_ERROR='El ciclo no se completó. Revisa la configuración y los registros de facturación.'
            time.sleep(30)
    threading.Thread(target=loop,daemon=True,name='recordnet-billing').start()
