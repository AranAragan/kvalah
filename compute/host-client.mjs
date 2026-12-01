// Server-side handle of the compute host child process: lazy start (only when the Compute feature is
// switched on), request/response over IPC, restart with backoff after a crash, broker and sensor relay.
import {fork} from 'node:child_process';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
const HOST=path.join(path.dirname(fileURLToPath(import.meta.url)),'host.mjs');
export function createComputeHost({dir,onSecret=null,log=()=>{}}){
  let child=null,ready=null,seq=0,closing=false,crashes=0,lastSensors=null;
  let restartTimer=null,retryAt=0;
  const waiters=new Map(),busy=new Map();
  function start(){
    if(ready)return ready;
    if(Date.now()<retryAt)return Promise.reject(Object.assign(Error('compute host restart is pending'),{code:'UNAVAILABLE'}));
    closing=false;
    clearTimeout(restartTimer);
    ready=new Promise((resolve,reject)=>{
      const env={...process.env,KVALAH_COMPUTE_DIR:dir};
      const c=child=fork(HOST,[],{env,stdio:['ignore','inherit','inherit','ipc'],serialization:'advanced'});
      const started=Date.now();
      const t=setTimeout(()=>{
        reject(Object.assign(Error('compute host did not start'),{code:'UNAVAILABLE'}));
        c.kill();
      },30000);
      c.on('message',async m=>{
        if(m?.type==='ready'){clearTimeout(t);if(lastSensors)c.send({type:'sensors',sensors:lastSensors});for(const [id,b] of busy)c.send({type:'broker',id,busy:b});resolve();}
        else if(m?.type==='response'){const w=waiters.get(m.id);if(w){waiters.delete(m.id);m.ok?w.resolve(m.data):w.reject(Object.assign(Error(m.error.message),{code:m.error.code,status:m.error.status,details:m.error.details}));}}
        else if(m?.type==='request-event')waiters.get(m.id)?.onEvent?.(m.event);
        else if(m?.type==='secret'){
          let reply;
          try{if(!onSecret)throw Error('no OS secret store in this mode');reply={type:'secret-reply',id:m.id,ok:true,data:await onSecret(m.op,m.data)};}
          catch(e){reply={type:'secret-reply',id:m.id,ok:m.op==='available',data:m.op==='available'?false:undefined,error:e.message};}
          if(c.connected)c.send(reply,()=>{});
        }
      });
      c.on('error',error=>{reject(Object.assign(error,{code:'UNAVAILABLE'}));});
      c.on('close',(code,signal)=>{
        clearTimeout(t);for(const [,w] of waiters)w.reject(Object.assign(Error('compute host stopped'),{code:'UNAVAILABLE'}));waiters.clear();
        child=null;ready=null;
        if(!closing){
          if(Date.now()-started>=30000)crashes=0;
          const backoff=Math.min(30000,1000*2**Math.min(++crashes,5));
          retryAt=Date.now()+backoff;
          log(`compute host exited (${code??signal}); restart #${crashes}`);
          if(crashes<=5)restartTimer=setTimeout(()=>{if(!closing)start().catch(()=>{});},backoff).unref?.();
        }
        reject(Object.assign(Error('compute host exited'),{code:'UNAVAILABLE'}));
      });
    });
    ready.catch(()=>{});
    return ready;
  }
  async function request(method,route,body,{signal,onEvent}={}){
    signal?.throwIfAborted();
    await start();
    signal?.throwIfAborted();
    const id=++seq;
    const worker=child;
    const cancel=()=>{if(worker?.connected)worker.send({type:'cancel-request',id},()=>{});};
    signal?.addEventListener('abort',cancel,{once:true});
    try{return await new Promise((resolve,reject)=>{
      waiters.set(id,{resolve,reject,onEvent});
      worker.send({type:'request',id,method,route,body,cancellable:Boolean(signal),stream:Boolean(onEvent)},error=>{
        if(error){waiters.delete(id);reject(error);}
      });
    });}finally{waiters.delete(id);signal?.removeEventListener('abort',cancel);}
  }
  return {
    start,request,get running(){return !!child;},
    sensors(s){lastSensors={...lastSensors,...s};child?.send({type:'sensors',sensors:s});},
    broker(id,isBusy){if(isBusy)busy.set(id,true);else busy.delete(id);child?.send({type:'broker',id,busy:isBusy});},
    async close(){
      closing=true;clearTimeout(restartTimer);retryAt=0;crashes=0;if(!child)return;
      const c=child;await new Promise(r=>{const t=setTimeout(()=>{try{c.kill('SIGKILL');}catch{}r();},20000);c.once('close',()=>{clearTimeout(t);r();});try{c.send({type:'shutdown'});}catch{c.kill();}});
    }
  };
}
