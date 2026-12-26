const assert=require('node:assert/strict');
const fs=require('node:fs');
const vm=require('node:vm');
const source=fs.readFileSync(require('node:path').join(__dirname,'../local/app.js'),'utf8');
const context=vm.createContext({billingLabels:{paid:'Pagada',pending:'Pendiente'},money:(cents,currency)=>`${currency} ${(cents/100).toFixed(2)}`});
for(const [start,end] of [['function invoiceMatches(', 'function filteredInvoices('],['function clientAddressInfo(', 'function lastConnectionDate('],['function ipv4Number(', 'function validRange(']]){
 vm.runInContext(source.slice(source.indexOf(start),source.indexOf(end)),context);
}
const invoice={number:'RN-202611-00001',customer_name:'María Pérez',username:'maria12',period:'2026-11',due_date:'2026-11-15',cut_date:'2026-11-17',currency:'DOP',amount_cents:150000,status:'pending'};
for(const q of ['MARIA perez','RN-202611','maria12 2026-11','1500 DOP','Pendiente','2026-11-15',''])assert.ok(context.invoiceMatches(invoice,q),q);
for(const q of ['Pagada','maria 2000','otro cliente'])assert.equal(context.invoiceMatches(invoice,q),false,q);
assert.ok(context.invoiceMatches({...invoice,status:'paid',amount_cents:0},'pagada 0.00'));
assert.equal(context.clientAddressInfo({address:'192.168.50.1',account:{'remote-address':'192.168.50.2'}}).value,'192.168.50.1');
assert.equal(context.clientAddressInfo({account:{'remote-address':'192.168.50.2'}}).label,'IP fija configurada');
assert.equal(context.clientAddressInfo({queue_binding:{target:'192.168.50.3/32'}}).value,'192.168.50.3');
assert.equal(context.clientAddressInfo({queue_binding:{target:'192.168.50.0/24'},last_connection:{address:'192.168.50.4'}}).label,'Última IP observada');
assert.equal(context.clientAddressInfo({}).value,'');
console.log('Invoice search and offline address behavior passed.');
