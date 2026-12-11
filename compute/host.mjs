// Compute host process: forked by server.mjs (crash isolation from the chat/agent server). Owns one
// Controller and talks to the server over the Node IPC channel only — no ports of its own except the
// optional Training Lab coordinator. Exits when the parent goes away, so closing Kvalah stops Compute.
import {createController} from './controller.mjs';
import fs from 'node:fs';
import path from 'node:path';
import {randomBytes} from 'node:crypto';
const dir=process.env.KVALAH_COMPUTE_DIR;
if(!dir||!process.send){console.error('compute host must be started by the Kvalah server');process.exit(2);}
// Publish the live writer before observing the durable handoff fence. A
// migration either sees this writer, or this host sees the fence and exits.
fs.mkdirSync(dir,{recursive:true});
const owner=path.join(dir,'.kvalah-node-'+process.pid+'-'+randomBytes(8).toString('hex')+'.writer');
fs.writeFileSync(owner,'kvalah-node-writer/1\n',{flag:'wx',mode:0o600});
process.once('exit',()=>{try{fs.unlinkSync(owner);}catch{}});
try{
  fs.lstatSync(path.join(dir,'.kvalah-node-workspace-fence.json'));
  console.error('Node Compute profile is owned by a Workspace handoff.');
  process.exit(2);
}catch(error){
  if(error.code!=='ENOENT')throw error;
}
const pending=new Map(),requests=new Map();let seq=0;
let booting=true,closing=false;
// Secret box backed by Electron safeStorage in the desktop main process (DPAPI / Keychain), relayed by the server.
function up(op,data){const id='s'+(++seq);process.send({type:'secret',id,op,data});return new Promise((resolve,reject)=>{const t=setTimeout(()=>{pending.delete(id);reject(Error('secret store did not answer'));},10000);pending.set(id,{resolve,reject,t});});}
let secretAvailable=false;
const secretBox={get available(){return secretAvailable;},scheme:'electron-safeStorage',seal:s=>up('seal',s),open:s=>up('open',s)};
const ctl=createController({dir,secretBox,log:m=>process.stderr.write('[compute] '+m+'\n')});
async function shutdown(){
  if(closing)return;
  closing=true;
  for(const request of requests.values())request.abort();
  await ctl.shutdown().catch(()=>{});
  process.exit(0);
}
process.on('message',async m=>{
  if(!m||typeof m!=='object')return;
  if(m.type==='secret-reply'){const p=pending.get(m.id);if(!p)return;pending.delete(m.id);clearTimeout(p.t);m.ok?p.resolve(m.data):p.reject(Error(m.error||'secret store error'));return;}
  if(m.type==='sensors'){ctl.setSensors(m.sensors||{});return;}
  if(m.type==='broker'){ctl.setBroker(String(m.id),!!m.busy);return;}
  if(m.type==='cancel-request'){requests.get(m.id)?.abort();return;}
  if(m.type==='shutdown'){await shutdown();return;}
  if(m.type==='request'){
    const controller=m.cancellable?new AbortController():null;
    if(controller)requests.set(m.id,controller);
    try{
      const bootSnapshot=m.method==='GET'&&['state','diagnostics'].includes(m.route);
      if(!bootSnapshot)await booted;
      controller?.signal.throwIfAborted();
      const data=await ctl.handle(m.method,m.route,m.body||{},{signal:controller?.signal,
      onEvent:event=>{if(m.stream&&event.type==='fusion_text'&&!controller?.signal.aborted)
        process.send({type:'request-event',id:m.id,event});}});
      process.send({type:'response',id:m.id,ok:true,data:bootSnapshot&&booting?{...data,startup:'CHECKING_RUNTIME'}:data});}
    catch(e){process.send({type:'response',id:m.id,ok:false,error:{code:e.code||'INTERNAL',message:String(e.message||e).slice(0,500),status:e.status||(e.code?400:500),
      ...(m.route==='fusion/memory-preflight'&&e.details?{details:e.details}:null)}});}
    finally{requests.delete(m.id);}
  }
});
ctl.onEvent(e=>{try{process.send({type:'event',event:e});}catch{}});
process.on('disconnect',shutdown);
for(const s of ['SIGTERM','SIGINT'])process.on(s,shutdown);
const booted=up('available').then(v=>{secretAvailable=v===true;}).catch(()=>{secretAvailable=false;})
  .then(()=>{if(!closing)return ctl.boot();})
  .catch(e=>process.stderr.write('[compute] boot: '+e.message+'\n'))
  .finally(()=>{booting=false;});
// State reads require IPC readiness, even during a slow Python import or Coordinator startup.
process.send({type:'ready'});
