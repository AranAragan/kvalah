import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createSocket} from 'node:dgram';
import {once} from 'node:events';
import {createInterface} from 'node:readline';
import fs from 'node:fs/promises';
import path from 'node:path';
import {APP} from '../../../test/helpers.mjs';

export async function freeDiscoveryPort(){
  const socket=createSocket('udp4');
  const listening=once(socket,'listening');
  socket.bind(0,'0.0.0.0');
  try{
    await listening;
    return socket.address().port;
  }finally{
    await new Promise(resolve=>socket.close(resolve));
  }
}

// Only for a simulated machine inside a disposable test root. Keep this
// directory for every restart and every workload of the same logical host.
export async function createFixtureHost(root){
  const host=await fs.mkdtemp(path.join(root,'authority-'));
  await fs.writeFile(path.join(host,'.kvalah-authority-lab'),'kvalah-host-lab/1',{flag:'wx',mode:0o600});
  return host;
}

export async function startNative(binary,{data,env={},stderrLimit=50000,signal,onReady}){
  signal?.throwIfAborted();
  await fs.mkdir(data,{recursive:true});
  await fs.writeFile(path.join(data,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
  signal?.throwIfAborted();
  const child=spawn(binary,[data,'--http'],{
    env:{...process.env,KVALAH_DESKTOP_PUBLIC:path.join(APP,'public'),KVALAH_DESKTOP_PARENT_PIPE:'1',...env},
    stdio:['pipe','pipe','pipe'],windowsHide:true
  });
  const exit=once(child,'exit');
  exit.catch(()=>{});
  child.stdin.on('error',()=>{});
  const closeParentPipe=()=>{
    if(child.exitCode===null&&!child.stdin.destroyed)child.stdin.end();
  };
  signal?.addEventListener('abort',closeParentPipe,{once:true});
  child.once('close',()=>signal?.removeEventListener('abort',closeParentPipe));
  if(signal?.aborted)closeParentPipe();
  let log='';
  child.stderr.on('data',chunk=>{log=(log+chunk).slice(-stderrLimit);});
  const lines=createInterface({input:child.stdout});
  const ready=await new Promise((resolve,reject)=>{
    const timer=setTimeout(()=>{child.kill();reject(Error('Rust HTTP startup expired: '+log));},20000);
    child.once('error',e=>{clearTimeout(timer);reject(e);});
    child.once('exit',code=>{clearTimeout(timer);reject(Error('Rust HTTP exited '+code+': '+log));});
    lines.once('line',line=>{
      clearTimeout(timer);
      try{resolve(JSON.parse(line));}catch(error){reject(error);}
    });
  }).catch(async error=>{
    closeParentPipe();
    await exit.catch(()=>{});
    throw error;
  }).finally(()=>lines.close());
  child.stdout.resume();
  assert.equal(ready.pid,child.pid);
  assert.equal(ready.backend,'rust');
  onReady?.(ready);
  const request=(route,payload,options={})=>fetch(ready.origin+route,{
    method:options.method??(payload===undefined?'GET':'POST'),
    headers:{Origin:ready.origin,'X-Local-Token':ready.token,'Content-Type':'application/json',...options.headers},
    ...(payload===undefined?{}:{body:JSON.stringify(payload)}),
    signal:AbortSignal.timeout(options.timeout??15000)
  });
  async function api(route,payload,options){
    const res=await request(route,payload,options);
    const body=await res.json();
    assert.equal(res.headers.get('x-kvalah-backend'),'rust');
    return {status:res.status,body};
  }
  async function turn(input,onEvent=()=>{},route='/api/chat',options={}){
    const res=await request(route,input,options);
    assert.equal(res.status,200,route);
    assert.equal(res.headers.get('x-kvalah-backend'),'rust');
    const events=[],decoder=new TextDecoder();
    let buffer='';
    for await(const bytes of res.body){
      buffer+=decoder.decode(bytes,{stream:true});
      let pos;
      while((pos=buffer.indexOf('\n'))>=0){
        const record=JSON.parse(buffer.slice(0,pos));
        buffer=buffer.slice(pos+1);
        events.push(record);
        await onEvent(record,api);
      }
    }
    assert.equal(buffer,'');
    return events;
  }
  return {pid:child.pid,api,turn,request,log:()=>log,kill:async()=>{
    assert.ok(child.kill('SIGKILL'),'The isolated child already stopped');
    const [code,signal]=await exit;
    assert.ok(code!==0 || signal!==null,'Forced exit was not observed');
    return {code,signal};
  },stop:async()=>{
    closeParentPipe();
    const [code]=await exit;
    assert.equal(code,0,log);
  }};
}
