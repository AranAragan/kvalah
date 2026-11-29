import net from 'node:net';
import os from 'node:os';
import {spawn,spawnSync} from 'node:child_process';
import {performance} from 'node:perf_hooks';
import {setTimeout as delay} from 'node:timers/promises';
import {ensureCapacity,nvidia} from './common.mjs';

async function freePort(){
  const socket=net.createServer();
  try{
    await new Promise((r,j)=>{socket.once('error',j);socket.listen(0,'127.0.0.1',r);});
    return socket.address().port;
  }finally{await new Promise(r=>socket.close(r));}
}
export async function backend({exe,args,env={},startupMs=45000,health='/health',sample=true}){
  ensureCapacity();
  const port=await freePort(),base='http://127.0.0.1:'+port;
  const begin=performance.now(),a=args(port);
  const childEnv={...process.env,...(typeof env==='function'?env(port):env)};
  delete childEnv.KVALAH_BENCH_CLOUD_KEY;
  const proc=spawn(exe,a,{env:childEnv,windowsHide:true,stdio:['ignore','pipe','pipe']});
  let tail='',fault,exit=null;
  const retain=x=>{tail=(tail+x).slice(-45000);};
  proc.stdout.setEncoding('utf8').on('data',retain);
  proc.stderr.setEncoding('utf8').on('data',retain);
  proc.once('error',e=>{fault=e;});
  proc.once('close',code=>{exit=code??-1;});
  const ctrl=new AbortController(),telemetry=[];
  const sampler=setInterval(()=>{
    try{ensureCapacity();if(sample)telemetry.push({ms:performance.now()-begin,ram_free_bytes:os.freemem(),gpu:nvidia()});}
    catch(e){ctrl.abort(e);void stop();}
  },2500);
  let stopped;
  function stop(){
    stopped??=(async()=>{
      clearInterval(sampler);
      if(proc.pid&&exit===null){
        if(process.platform==='win32')spawnSync('taskkill.exe',['/PID',String(proc.pid),'/T','/F'],{windowsHide:true,timeout:6000});
        else proc.kill('SIGTERM');
        const deadline=performance.now()+3000;
        while(exit===null&&performance.now()<deadline)await delay(50);
        if(exit===null)proc.kill('SIGKILL');
      }
    })();
    return stopped;
  }
  try{
    for(;;){
      if(fault)throw fault;
      if(exit!==null)throw Error('backend exited '+exit+'\n'+tail.slice(-2500));
      ctrl.signal.throwIfAborted();
      if(performance.now()-begin>startupMs)throw Error('backend readiness timeout\n'+tail.slice(-2500));
      const res=await fetch(base+health,{signal:AbortSignal.timeout(1500)}).catch(()=>null);
      if(res?.ok){await res.arrayBuffer();break;}
      await res?.body?.cancel();
      await delay(150);
    }
    return {base,ready_ms:performance.now()-begin,stop,signal:ctrl.signal,telemetry,logs:()=>tail};
  }catch(e){await stop();throw e;}
}

export async function sendJson(url,body,signal,headers={}){
  const r=await fetch(url,{method:'POST',headers:{'Content-Type':'application/json',...headers},body:JSON.stringify(body),signal,redirect:'error'});
  if(!r.ok){await r.body?.cancel();throw Error(new URL(url).pathname+' returned HTTP '+r.status);}
  return r;
}
export async function* records(resp,format){
  const decoder=new TextDecoder();
  let pending='';
  for await(const chunk of resp.body){
    pending+=decoder.decode(chunk,{stream:true});
    let end;
    while((end=pending.indexOf('\n'))>=0){
      const line=pending.slice(0,end).trim();
      pending=pending.slice(end+1);
      const json=format==='sse'?(line.startsWith('data:')?line.slice(5).trim():''):line;
      if(json&&json!=='[DONE]')yield JSON.parse(json);
    }
    if(pending.length>2**20)throw Error('Backend sent an oversized record');
  }
  pending+=decoder.decode();
  const tail=pending.trim().replace(/^data:\s*/,'');
  if(tail&&tail!=='[DONE]')yield JSON.parse(tail);
}
