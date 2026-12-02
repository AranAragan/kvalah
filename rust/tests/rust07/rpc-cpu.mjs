// A real, single GGUF split across two CPU RPC processes on loopback.
// Binaries and the public model are supplied by the caller and are never installed.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {randomBytes,createHash} from 'node:crypto';
import fs from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';
import {llamaServerArgs,rpcServerArgs} from '../../../llamacpp.mjs';
import {createPeerListener,createTunnelClient} from '../../../tunnel.mjs';
import {openNativeDesktop} from '../../desktop/backend.mjs';

const [desktopPath,llamaPath,rpcPath,ggufPath,output]=process.argv.slice(2);
if(!output)throw Error('Usage: rpc-cpu.mjs DESKTOP LLAMA_SERVER CPU_RPC_SERVER PUBLIC_GGUF RESULT_JSON');
const [desktop,llama,rpc,model]=await Promise.all([desktopPath,llamaPath,rpcPath,ggufPath].map(p=>fs.realpath(p)));
const modelHash=createHash('sha256').update(await fs.readFile(model)).digest('hex');
assert.equal(modelHash,'270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d');
const host='127.0.0.1';
const lab=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-rpc-cpu-'));
const dir=path.join(lab,'data');await fs.mkdir(dir);
await fs.writeFile(path.join(dir,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
const native=await openNativeDesktop(dir,{KVALAH_TEST_ROOT:lab,KVALAH_RUST_DESKTOP_BINARY:desktop});
const rows=[];
async function freePort(){
  const server=net.createServer();await new Promise((resolve,reject)=>server.once('error',reject).listen(0,host,resolve));
  const port=server.address().port;await new Promise(resolve=>server.close(resolve));return port;
}
function start(exe,args){
  const proc=spawn(exe,args,{cwd:path.dirname(exe),windowsHide:true,stdio:['ignore','pipe','pipe']});
  let log='',exited=false;
  const collect=b=>{log=(log+b.toString()).slice(-262144);};
  proc.stdout.on('data',collect);proc.stderr.on('data',collect);
  const end=new Promise(resolve=>{proc.once('error',e=>{collect(e.message);exited=true;resolve();});proc.once('exit',()=>{exited=true;resolve();});});
  return {get exited(){return exited;},log:()=>log,async stop(){if(!exited)proc.kill();await end;}};
}
async function waitReady(process,probe){
  const until=performance.now()+60_000;
  while(performance.now()<until){
    if(process.exited)throw Error('CPU process exited: '+process.log().slice(-3000));
    try{if(await probe())return;}catch{}
    await delay(40);
  }
  throw Error('CPU process readiness timed out: '+process.log().slice(-3000));
}
async function worker(){
  const port=await freePort(),token=randomBytes(32).toString('hex');
  const proc=start(rpc,rpcServerArgs({port,host,cache:false,threads:1,devices:['CPU']}));
  const listener=createPeerListener({addresses:[host],port:0,httpServer:http.createServer(),
    authorizeTunnel:t=>t===token?'cpu-fixture':null,tunnelTarget:()=>({host,port})});
  let tunnel;
  try{
    await waitReady(proc,()=>/listening|starting rpc server|server is running/i.test(proc.log()));
    const share=await listener.start();
    tunnel=createTunnelClient({host,port:share.listening[0].port,token});
    let closed=false;
    return {port:await tunnel.listen(),tunnel,log:proc.log,async close(){if(closed)return;closed=true;tunnel.close();listener.close();await proc.stop();}};
  }catch(e){tunnel?.close();listener.close();await proc.stop();throw e;}
}
async function run(backend){
  const workers=[];let process;
  try{
    workers.push(await worker());workers.push(await worker());
    const plan={model,port:await freePort(),ctx:512,localGpu:false,alias:'tiny-cpu',apiKey:randomBytes(24).toString('hex'),
      rpc:workers.map(w=>host+':'+w.port),devices:null};
    const args=backend==='Rust'?await native.call({op:'pool_plan',plan}):llamaServerArgs(plan);
    assert.equal(args[args.indexOf('--device')+1],'RPC0,RPC1');
    const startTime=performance.now();
    process=start(llama,[...args,'--threads','1','--threads-batch','1','--log-verbose']);
    const url='http://'+host+':'+plan.port,headers={authorization:'Bearer '+plan.apiKey,'content-type':'application/json'};
    await waitReady(process,async()=>(await fetch(url+'/health',{signal:AbortSignal.timeout(2000)})).ok);
    const loadMs=performance.now()-startTime;
    const before=workers.map(w=>({...w.tunnel.stats}));
    const began=performance.now();
    const response=await fetch(url+'/completion',{method:'POST',headers,body:JSON.stringify({
      prompt:'Once upon a time',n_predict:8,seed:42,temperature:0,cache_prompt:false}),signal:AbortSignal.timeout(45_000)});
    const value=await response.json();assert.equal(response.status,200,JSON.stringify(value.error));
    assert.ok(value.tokens_predicted>0&&value.timings?.prompt_n>0);
    const duration=performance.now()-began;
    const workersMeasured=workers.map((w,i)=>({connections:w.tunnel.stats.connections,request_up:w.tunnel.stats.bytesUp-before[i].bytesUp,
      request_down:w.tunnel.stats.bytesDown-before[i].bytesDown,total_up:w.tunnel.stats.bytesUp,total_down:w.tunnel.stats.bytesDown}));
    const assignments=process.log().split(/\r?\n/).filter(l=>/layer\s+\d+.*(?:assigned to|device).*RPC\d/i.test(l));
    for(let i=0;i<2;i++){
      assert.ok(assignments.some(l=>l.includes('RPC'+i)), 'Missing per-layer placement for RPC'+i+'; '+process.log().split(/\r?\n/).filter(l=>/RPC|layer/.test(l)).slice(-36).join('\n'));
      assert.ok(workersMeasured[i].request_up>0&&workersMeasured[i].request_down>0,'Each worker must compute during the same request');
    }
    await workers[1].close();
    let peerLoss;
    try{
      const response=await fetch(url+'/completion',{method:'POST',headers,body:JSON.stringify({prompt:'A new request after worker loss',n_predict:4,cache_prompt:false}),signal:AbortSignal.timeout(8000)});
      peerLoss={http:response.status};assert.ok(!response.ok,'The full composition cannot serve without its worker');
    }catch(error){
      if(error.code==='ERR_ASSERTION')throw error;
      peerLoss={error:error.name,server_exited:process.exited};
    }
    assert.ok(peerLoss.http||peerLoss.server_exited||peerLoss.error==='TypeError','missing positive evidence of peer loss');
    return {backend,load_ms:loadMs,response_ms:duration,text:value.content,completion_tokens:value.tokens_predicted,
      timings:value.timings,tunnels:workersMeasured,assignments,peer_loss:peerLoss};
  }catch(error){
    for(const w of workers)console.error(JSON.stringify(w.tunnel.stats),w.log().slice(-1200));
    throw error;
  }finally{await process?.stop();for(const w of workers.reverse())await w.close();}
}
try{
  for(const backend of ['Node','Rust'])rows.push(await run(backend));
  assert.equal(rows[0].text,rows[1].text);
  assert.equal(rows[0].completion_tokens,rows[1].completion_tokens);
  await fs.writeFile(output,JSON.stringify({status:'PASS',topology:'two authenticated loopback CPU RPC workers, one GGUF',physical:'NOT RUN',model_sha256:modelHash,rows},null,2)+'\n');
  console.log('PASS same GGUF, measured per-layer placement and bidirectional traffic on both workers');
}finally{await native.close();await fs.rm(lab,{recursive:true,force:true,maxRetries:3});}
