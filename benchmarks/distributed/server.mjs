import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {performance} from 'node:perf_hooks';
import {argv,list,runLog,hash,stats,nvidia} from '../common.mjs';
import {backend,sendJson,records} from '../backend.mjs';
import {installedBinary,modelFile,modelHash} from './model.mjs';
import {openPaired} from './paired.mjs';

const exe=path.resolve(String(argv.bin||installedBinary('llama-server',process.platform==='darwin'?'metal':'vulkan')));
const inputs=list(argv.context,[128,512,2048,4096,8192]),outputs=list(argv.gen,[128,256,512]),parallel=list(argv.parallel,[1,2,4,8]);
const slots=Number(argv.slots||1),reps=Number(argv.reps||3),cpu=argv.cpu===true;
const rpc=argv.rpc?String(argv.rpc).split(','):[];
const names=argv.paired?String(argv.paired).split(','):[];
const states=String(argv.start||'cold,warm').split(',');
if([inputs,outputs,parallel,[slots,reps]].flat().some(v=>!Number.isInteger(v)||v<=0)||slots>8||reps>20||
   states.some(x=>!['cold','warm'].includes(x)))throw Error('Invalid matrix');
if(rpc.length&&names.length||((rpc.length||names.length)&&!argv['remote-idle'])||rpc.some(x=>!/^127\.0\.0\.1:\d{1,5}$/.test(x)))
  throw Error('Choose paired nodes or existing loopback Kvalah RPC tunnels and check all remote devices are idle');
const {file,model,digest_hint}=modelFile(argv),sha=await modelHash(file);
if(digest_hint&&sha!==digest_hint)throw Error('Existing model digest differs from manifest');
const ctx=(Math.max(...inputs)+Math.max(...outputs)+32)*slots,seed=271828;
const device=String(argv.device||(cpu?'none':process.platform==='darwin'?'Metal':'Vulkan0'));
const config=argv.config||'msi-single';
const log=runLog('server-'+config,{area:'distributed',model,model_sha256:sha,model_bytes:fs.statSync(file).size,config,slots,seed,
  device,rpc_workers:rpc.length+names.length,split:argv.split||'automatic',driver:nvidia()?.[0]?.driver??null});
const global=AbortSignal.timeout(Number(argv.seconds||1200)*1000);
const corpus=('The benchmark records elapsed time, throughput, and whether each reply matches the reference. '+
  'Read the experiment log carefully. Use the following facts to explain the results without changing any files. ').repeat(1200);

async function open(){
  return backend({exe,args:port=>{
    const args=['-m',file,'--host','127.0.0.1','--port',String(port),'-c',String(ctx),'-np',String(slots),
      '-ngl',cpu?'0':'999','--device',device,'--fit','off','--cache-ram','0','--no-warmup','-t',String(argv.threads||4)];
    if(rpc.length)args.push('--rpc',rpc.join(','));
    if(argv.split)args.push('--tensor-split',String(argv.split));
    return args;
  }});
}
async function getTokens(srv){
  const s=AbortSignal.any([global,srv.signal]);
  const r=await sendJson(srv.base+'/tokenize',{content:corpus,add_special:true},s);
  const t=(await r.json()).tokens;
  if(!Array.isArray(t)||t.length<Math.max(...inputs))throw Error('Prompt token corpus is shorter than the requested context');
  return t;
}
async function generate(srv,prompt,n){
  const signal=AbortSignal.any([global,srv.signal,AbortSignal.timeout(180000)]);
  const begin=performance.now();
  const r=await sendJson(srv.base+'/completion',{prompt,n_predict:n,stream:true,temperature:0,seed,cache_prompt:false,
    ignore_eos:true,return_tokens:true,n_probs:argv.logprobs?1:0},signal);
  let ttft=null,last=null,txt='',pieces=0,cachedTokens=null;
  const tokens=[],probabilities=[];
  for await(const event of records(r,'sse')){
    if(event.content||event.tokens?.length){
      ttft??=performance.now()-begin;
      txt+=event.content||'';
      pieces++;
      if(event.tokens?.length)tokens.push(...event.tokens);
      if(event.completion_probabilities?.length)probabilities.push(...event.completion_probabilities);
    }
    if(event.stop)last=event;
  }
  if(!last?.timings)throw Error('llama-server stream lacks final timings');
  const t=last.timings,out=t.predicted_n;
  if(Number.isFinite(last.tokens_cached))cachedTokens=last.tokens_cached;
  return {elapsed_ms:performance.now()-begin,ttft_ms:ttft,prompt_evaluated:t.prompt_n,prompt_ms:t.prompt_ms,prompt_tps:t.prompt_per_second,
    output_tokens:out,decode_ms:t.predicted_ms,generation_tps:t.predicted_per_second,tpot_ms:out?t.predicted_ms/out:null,
    backend_cache_tokens:cachedTokens,content_sha256:hash(txt),token_sha256:tokens.length===out?hash(JSON.stringify(tokens)):null,
    sample_text:txt.slice(0,200),decoded_chunks:pieces,accepted:out===n&&ttft!==null,probabilities:argv.logprobs?probabilities:null};
}
let srv,allTokens,tunnels=[];
const counters=()=>tunnels.map(({name,tunnel:t})=>({name,up:t.stats.bytesUp,down:t.stats.bytesDown,connections:t.stats.connections}));
try{
  if(names.length){
    const data=process.env.KVALAH_BENCH_APP_DATA||(process.platform==='win32'?path.join(process.env.APPDATA,'kvalah','data'):
      path.join(os.homedir(),'Library','Application Support','kvalah','data'));
    tunnels=await openPaired({names,data,build:String(argv['rpc-build']||'b12651')});
    rpc.push(...tunnels.map(t=>t.endpoint));
    log.add({classification:'MEASURED',metric:'rpc_peers',peers:tunnels.map(({name,devices,build})=>({name,devices,build}))});
  }
  for(const p of inputs)for(const n of outputs)for(const concurrency of parallel)for(let rep=1;rep<=reps;rep++){
    global.throwIfAborted();
    srv=await open();
    try{
      allTokens??=await getTokens(srv);
      const prompt=allTokens.slice(0,p),prompt_sha256=hash(JSON.stringify(prompt));
      log.add({classification:'MEASURED',metric:'startup',prompt_tokens:p,request_tokens:n,concurrency,repeat:rep,ready_ms:srv.ready_ms,
        scope:'fresh server process, OS file cache not controlled'});
      if(!states.includes('cold'))await generate(srv,prompt,1);
      for(const state of states){
        const begin=performance.now();
        const before=counters();
        const jobs=await Promise.allSettled(Array.from({length:concurrency},()=>generate(srv,prompt,n)));
        const wall=performance.now()-begin;
        const results=jobs.filter(x=>x.status==='fulfilled').map(x=>x.value);
        const meta={metric:'completion',prompt_tokens:p,request_tokens:n,concurrency,repeat:rep,cache_state:state,prompt_sha256};
        for(const [i,result] of jobs.entries())log.add({...meta,request:i+1,...(result.status==='fulfilled'?
          {classification:'MEASURED',...result.value}:{classification:'NOT TESTED',accepted:false,error:String(result.reason?.message||result.reason)})});
        const generated=results.reduce((a,r)=>a+(r.output_tokens||0),0);
        const after=counters(),rpcTraffic=after.map((x,i)=>({name:x.name,bytes_up:x.up-before[i].up,bytes_down:x.down-before[i].down,
          connections:x.connections-before[i].connections}));
        const rpcBytes=rpcTraffic.reduce((a,t)=>a+t.bytes_up+t.bytes_down,0);
        log.add({...meta,classification:results.length?'MEASURED':'NOT TESTED',metric:'batch',accepted_requests:results.filter(r=>r.accepted).length,
          wall_ms:wall,aggregate_decode_tokens_per_s:results.length?results.reduce((a,r)=>a+(r.output_tokens||0),0)*1000/wall:null,
          request_ttft_ms:stats(results.map(r=>r.ttft_ms)),rpc_traffic:rpcTraffic.length?rpcTraffic:null,
          rpc_bytes_per_generated_token_including_prefill:rpcTraffic.length&&generated?rpcBytes/generated:null});
        if(jobs.some(x=>x.status==='rejected'))throw Error('Stop this configuration after a failed request');
      }
    }finally{
      await srv.stop();
      for(const event of srv.telemetry)log.add({classification:'MEASURED',metric:'host_telemetry',repeat:rep,configured_prompt_tokens:p,
        configured_output_tokens:n,concurrency,...event});
      log.add({classification:'MEASURED',metric:'backend_log',repeat:rep,configured_prompt_tokens:p,configured_output_tokens:n,
        placement:srv.logs().split(/\r?\n/).filter(l=>/(offload|assigned|model buffer size|RPC|version:)/i.test(l)).slice(-35)});
    }
  }
}catch(error){
  log.add({classification:'NOT TESTED',metric:'blocked',error:String(error.message||error)});
  process.exitCode=1;
}finally{for(const {tunnel} of tunnels)tunnel.close();log.finish();}
