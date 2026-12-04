import {spawn} from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';

// Voluntary, laboratory-wide exclusion. Admission and Governor remain at each
// workload's normal entry point. The permit lives until the caller confirms
// its process or computation really stopped.
export async function acquireLocalOwnership(workload,{signal,env=process.env}={}){
  signal?.throwIfAborted();
  if(env.KVALAH_DESKTOP_BACKEND!=='rust-lab')return null;
  if(!env.KVALAH_TEST_ROOT||!path.isAbsolute(env.KVALAH_RUST_DESKTOP_BINARY||''))throw Error('Missing laboratory resource authority');
  const root=await fs.realpath(env.KVALAH_TEST_ROOT);
  const profile=await fs.realpath(path.join(root,'data'));
  if(path.relative(root,profile)!=='data')throw Error('Invalid laboratory resource directory');
  signal?.throwIfAborted();
  const child=spawn(env.KVALAH_RUST_DESKTOP_BINARY,[profile,'--resource-owner',workload],{windowsHide:true,stdio:['pipe','pipe','ignore']});
  const offered=Promise.withResolvers(),released=Promise.withResolvers();
  // The caller awaits release only after finishing its operation.
  released.promise.catch(()=>{});
  let phase='waiting',generation=null,buffer='';
  function fail(error){
    if(phase==='ended')return;
    phase='ended';signal?.removeEventListener('abort',abort);
    offered.reject(error);released.reject(error);child.stdin.destroy();child.kill();
  }
  function write(op){child.stdin.write(JSON.stringify({op,generation})+'\n');}
  function release(){
    if(phase==='owned'){phase='releasing';write('quiesced');}
    return released.promise;
  }
  function quarantine(){
    if(phase!=='owned')throw Error('Resource owner is not active');
    phase='ended';
    const gone=new Promise(resolve=>child.once('close',resolve));
    child.stdin.end(); // EOF deliberately preserves the durable, unconfirmed owner.
    return gone;
  }
  function abort(){
    if(phase==='waiting'){fail(signal.reason||Error('Cancelled'));return;}
    // If acceptance is in flight, wait for owned and send a fenced release.
    if(phase==='accepting')offered.reject(signal.reason||Error('Cancelled'));
  }
  child.once('error',fail);child.stdin.on('error',fail);
  child.on('close',()=>{if(phase!=='ended')fail(Error('Resource authority closed before acknowledgement'));});
  child.stdout.setEncoding('utf8');
  child.stdout.on('data',part=>{
    try{
      buffer+=part;if(buffer.length>2048)throw Error('Invalid resource frame');
      for(let n;(n=buffer.indexOf('\n'))!==-1;){
        const msg=JSON.parse(buffer.slice(0,n));buffer=buffer.slice(n+1);
        if(msg.error)throw Object.assign(Error(msg.error),{code:msg.error});
        if(!Number.isSafeInteger(msg.generation)||msg.generation<1)throw Error('Invalid ownership generation');
        if(phase==='waiting'&&msg.state==='offered'){
          generation=msg.generation;phase='accepting';write('accept');continue;
        }
        if(generation!==msg.generation)throw Error('Ownership generation changed');
        if(phase==='accepting'&&msg.state==='owned'){
          phase='owned';signal?.removeEventListener('abort',abort);
          if(signal?.aborted)release().catch(()=>{});else offered.resolve({generation,release,quarantine});
          continue;
        }
        if(phase==='releasing'&&msg.state==='released'){
          phase='ended';child.stdin.end();released.resolve();continue;
        }
        throw Error('Invalid ownership transition');
      }
    }catch(error){fail(error);}
  });
  signal?.addEventListener('abort',abort,{once:true});
  if(signal?.aborted)abort();
  return offered.promise;
}

// Only an affirmative inventory from the configured local Ollama service can
// confirm that all resident work has stopped after a cancelled external call.
export async function noResidentModels(kind,base){
  try{
    const url=new URL(base);
    if(kind!=='ollama'||!['localhost','127.0.0.1','[::1]'].includes(url.hostname)||url.protocol!=='http:'||url.username||url.password)return false;
    if(url.hostname==='localhost')url.hostname='127.0.0.1';
    url.pathname=url.pathname.replace(/\/+$/,'')+'/api/ps';url.search='';url.hash='';
    const r=await fetch(url,{redirect:'error',signal:AbortSignal.timeout(1500)});
    if(!r.ok){await r.body?.cancel();return false;}
    let bytes=0;const chunks=[];
    for await(const part of r.body){bytes+=part.length;if(bytes>65536)return false;chunks.push(part);}
    const body=JSON.parse(Buffer.concat(chunks).toString('utf8'));
    return Array.isArray(body.models)&&body.models.length===0;
  }catch{return false;}
}
