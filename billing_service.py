"""Shared billing service transitions: no account disable and no arbitrary commands."""
import plan_catalog
import queue_plans
import suspension_plan
from client_management import perform

def change_plan(config,client,plan,read,mutate):
    if plan.get('binding_kind')=='suspension':
        base,target=suspension_plan.prepare(config,client,read,mutate)
        perform(config,'update',{'id':client['id'],'version':client['edit_version'],'fields':{'profile':target}},read,mutate)
        suspension_plan.mark(config['host'],client,base,target)
        suspension_plan.reconnect(config,client['username'],read,mutate,purge=True,fixed=client.get('account',{}).get('remote-address'))
        return
    fields={'profile':suspension_plan.original(config['host'],client) if plan.get('binding_kind')=='queue' else plan['profile']}
    perform(config,'update',{'id':client['id'],'version':client['edit_version'],'fields':fields},read,mutate)
    if plan.get('binding_kind')=='queue':queue_plans.apply_to_client(config,client,plan,client.get('queue_binding',{}).get('version'),read,mutate)
    else:plan_catalog.assign(config['host'],client['id'],client['username'],plan)
    if client.get('suspended'):
        suspension_plan.clear(config['host'],client['id'])
        suspension_plan.reconnect(config,client['username'],read,mutate)
