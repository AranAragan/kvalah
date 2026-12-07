import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { writeFileSync } from 'node:fs';
import { resolve,dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import codec from '../bridge.cjs';

const [daemon,output]=process.argv.slice(2);
if(!daemon)throw Error('usage: node ipc-bench.mjs DAEMON [OUTPUT_JSON]');
const {FrameDecoder,frame}=codec;
const nodePeer=fileURLToPath(new URL('ipc-bench-peer.mjs',import.meta.url));
const safeEnv={};
for(const k of ['SYSTEMROOT','WINDIR','PATH','TEMP','TMP','TMPDIR','LANG','LC_ALL','HOME','USERPROFILE','LOCALAPPDATA'])
  if(process.env[k]!==undefined)safeEnv[k]=process.env[k];
const sample=async(engine,load)=>{
  const expected={hello:{protocol:1,scope:'desktop.read'},ping:{pong:true},state:{busy:false,compute_admission:'not_evaluated',
    daemon_alive:true,ipc_ready:true,last_probe:null,last_probe_error:null,python_ready:false},shutdown:{closing:true}};
  const program=engine==='node'?process.execPath:resolve(daemon);
  const tx=createHash('sha256'),rx=createHash('sha256'),decoder=new FrameDecoder();
  const start=performance.now();
  const child=spawn(program,engine==='node'?[nodePeer]:[],{
    stdio:['pipe','pipe','ignore'],cwd:dirname(resolve(daemon)),env:safeEnv,windowsHide:true,shell:false});
  const exited=once(child,'close').catch(()=>[-1]);
  let error=null,resolveNext,rejectNext,lastId=0;
  function fail(reason){error=reason;rejectNext?.(reason);}
  child.once('error',fail);
  child.stdin.on('error',fail);
  child.stdout.on('error',fail);
  child.once('close',()=>fail(Error('IPC peer closed')));
  child.stdout.on('data',bytes=>{
    try{rx.update(bytes);decoder.push(bytes,m=>{
      if(!m.ok||m.id!==lastId||!resolveNext)throw Error('unexpected response');
      const done=resolveNext;resolveNext=rejectNext=null;done(m.result);
    });}catch(e){fail(e);}
  });
  async function rpc(op){
    if(error)throw error;
    const command=op==='hello'?{op,scope:'desktop.read'}:{op};
    const bytes=frame({version:1,id:++lastId,command});
    tx.update(bytes);
    let timer;
    try{
      const begin=performance.now();
      const data=await new Promise((res,rej)=>{
        resolveNext=res;rejectNext=rej;
        timer=setTimeout(()=>fail(Error('IPC timeout')),5000);
        child.stdin.write(bytes);
      });
      const duration=performance.now()-begin;
      assert.deepEqual(data,expected[op]);
      return duration;
    }finally{clearTimeout(timer);}
  }
  try{
    await rpc('hello');
    const ipc_ready_ms=performance.now()-start;
    await rpc('state');
    const first_state_ms=performance.now()-start;
    const warmup=load?100:0, count=load?1000:0;
    for(let n=0;n<warmup;n++){await rpc('ping');await rpc('state');}
    const warm={ping:[],state:[]};
    const series=performance.now();
    for(let n=0;n<count;n++){
      warm.ping.push(await rpc('ping'));
      warm.state.push(await rpc('state'));
    }
    const duration_ms=performance.now()-series;
    await rpc('shutdown');child.stdin.end();
    const [code]=await exited;assert.equal(code,0);
    return {ipc_ready_ms,first_state_ms,warmup_each:warmup,warm_ops_s:count?2000*count/duration_ms:null,warm_ms:warm,
      request_sha256:tx.digest('hex'),response_sha256:rx.digest('hex')};
  }finally{
    if(child.exitCode==null && child.signalCode==null)child.kill();
    await exited;
  }
};
const rows=[];
for(let pair=0;pair<20;pair++){
  const engines=pair%2===0?['node','rust']:['rust','node'];
  const row={pair};
  for(const engine of engines)row[engine]=await sample(engine,pair<5);
  assert.equal(row.node.request_sha256,row.rust.request_sha256);
  assert.equal(row.node.response_sha256,row.rust.response_sha256);
  rows.push(row);
}
const quant=(xs,q)=>xs.toSorted((a,b)=>a-b)[Math.ceil(xs.length*q)-1];
let seed=0x49504335;
const pick=n=>{seed=(Math.imul(1664525,seed)+1013904223)>>>0;return Math.floor(n*seed/4294967296);};
function paired(data,select,q,limit,floor){
  const obs=data.map(r=>[select(r.node),select(r.rust)]);
  const calc=a=>{
    const node=quant(a.map(v=>v[0]),q),rust=quant(a.map(v=>v[1]),q);
    const allowedDelta=floor>0 && node<1 ? floor : node*(limit-1);
    return {node_ms:node,rust_ms:rust,ratio:rust/node,excess_ms:rust-node-allowedDelta};
  };
  const distribution=Array.from({length:2000},()=>calc(Array.from({length:obs.length},()=>obs[pick(obs.length)])));
  const lo=quant(distribution.map(v=>v.excess_ms),.025),hi=quant(distribution.map(v=>v.excess_ms),.975);
  return {...calc(obs),threshold_ratio:limit,delta_floor_ms:floor,paired_excess_95ci_ms:[lo,hi],
    status:hi<=0?'PASS':lo>0?'FAIL':'INCONCLUSIVE'};
}
const warm=rows.slice(0,5);
const gates={ready_p95:paired(rows,r=>r.ipc_ready_ms,.95,1.10,0),
  first_state_p95:paired(rows,r=>r.first_state_ms,.95,1.10,0)};
const warm_latency={};
for(const op of ['ping','state']){
  for(const q of [.5,.95,.99]){
    const k=op+'_p'+Math.round(q*100);
    const opQuant=r=>quant(r.warm_ms[op],q);
    warm_latency[k]={node_ms:quant(warm.map(r=>opQuant(r.node)),.5),rust_ms:quant(warm.map(r=>opQuant(r.rust)),.5)};
    if(q!==.5)gates[k]=paired(warm,opQuant,.5,q===.95?1.10:1.15,1);
  }
}
const result={contract:'length-prefixed stdio handshake; immutable state; ping; shutdown',
  baseline:'Synthetic Node peer implementing the same response bytes. This comparator is not the production Electron backend.',
  candidate:'Production-path Rust experimental read-only daemon with no Python runtime configured',
  observations:'20 cold process pairs, first 5 pairs each with 100 warmups then 1000 timed round trips per operation',
  scope:'Cold time measured from spawn to handshake/state. Warm time measures request write to decoded result. Includes Node client on both sides.',
  platform:process.platform,arch:process.arch,node:process.version,bytes_exact:true,bootstrap:'2000 matched process-pair resamples',
  warm_latency,gates,rows};
if(output){writeFileSync(output,JSON.stringify(result)+'\n');console.log(JSON.stringify({bytes_exact:true,gates}));}
else console.log(JSON.stringify(result));

