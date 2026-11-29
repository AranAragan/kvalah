import os from 'node:os';
import {spawnSync} from 'node:child_process';
import {performance} from 'node:perf_hooks';
import {argv,ensureCapacity,hash,list,runLog} from '../common.mjs';
import {backend,records,sendJson} from '../backend.mjs';
import {modelFile,modelHash} from './model.mjs';

const placement=String(argv.placement||'gpu');
if(!['cpu','gpu'].includes(placement))throw Error('Use --placement cpu or gpu');
const model=String(argv['ollama-model']||'ministral-3:3b'),exe=String(argv.ollama||'ollama');
const contexts=list(argv.contexts,[128,512,2048,4096,8192]),lengths=list(argv.outputs,[128,256,512]);
const repeats=Number(argv.reps||3),seconds=Number(argv.seconds||180);
if(![...contexts,...lengths,repeats,seconds].every(n=>Number.isSafeInteger(n)&&n>0&&n<=32768))throw Error('Invalid benchmark sizes');
const timeout=AbortSignal.timeout(seconds*1000),seed=1739;
const log=runLog('ollama-'+placement,{area:'single-device-inference',model,placement_requested:placement,seed,
  prompt_strategy:argv['reuse-prefix']?'repeat prompt':'change the start of the prompt for each repetition'});
let host;
try{
  ensureCapacity();
  const {file,digest_hint}=modelFile({'ollama-model':model}),sha=await modelHash(file);
  if(sha!==digest_hint)throw Error('Local model blob SHA-256 mismatch');
  const cli=spawnSync(exe,['--version'],{encoding:'utf8',windowsHide:true,timeout:5000});
  host=await backend({exe,args:()=>['serve'],health:'/api/tags',
    env:port=>({OLLAMA_HOST:'127.0.0.1:'+port,OLLAMA_NO_CLOUD:'1',OLLAMA_NUM_PARALLEL:'1',OLLAMA_MAX_LOADED_MODELS:'1'})});
  const signal=AbortSignal.any([timeout,host.signal]),models=await (await fetch(host.base+'/api/tags',{signal})).json();
  if(!models.models?.some(m=>m.name===model||m.model===model))throw Error('Model absent from isolated daemon');
  const version=await (await fetch(host.base+'/api/version',{signal})).json();
  let first=true;
  for(const context of contexts)for(const output of lengths)for(let repeat=1;repeat<=repeats;repeat++){
    signal.throwIfAborted();
    const prefix=argv['reuse-prefix']?'':hash(context+'/'+output+'/'+repeat).slice(0,8)+' ';
    const prompt=prefix+'Evidence:'+(' x'.repeat(Math.max(1,context-35)))+
      '\nContinue indefinitely with consecutive integers separated by commas. Start with 1. Never write anything except the sequence.\n1,';
    const begin=performance.now(),beginSamples=host.telemetry.length;
    const r=await sendJson(host.base+'/api/generate',{model,prompt,raw:true,stream:true,think:false,keep_alive:'5m',
      options:{seed,temperature:0,num_ctx:Math.max(4096,context+output+128),num_predict:output,...(placement==='cpu'?{num_gpu:0}:{})}},signal);
    let ttft=null,text='',end;
    for await(const e of records(r,'ndjson')){
      if(e.response){ttft??=performance.now()-begin;text+=e.response;}
      if(e.done)end=e;
    }
    if(!end)throw Error('Ollama response has no final usage');
    const elapsed=performance.now()-begin;
    const active=await (await fetch(host.base+'/api/ps',{signal})).json();
    const runner=active.models?.find(m=>m.name===model||m.model===model),samples=host.telemetry.slice(beginSamples);
    const nsToRate=(n,d)=>d>0?n*1e9/d:null;
    log.add({classification:'MEASURED',backend:'ollama',backend_version:version.version||cli.stdout?.trim(),
      model_sha256:sha,nominal_context:context,max_output:output,repeat,concurrency:1,
      driver:samples.flatMap(s=>s.gpu||[])[0]?.driver??null,
      phase:first?'cold_model_load':'resident_model',prompt_sha256:hash(prompt),
      prompt_tokens:end.prompt_eval_count,output_tokens:end.eval_count,done_reason:end.done_reason,
      prompt_tps:nsToRate(end.prompt_eval_count,end.prompt_eval_duration),generation_tps:nsToRate(end.eval_count,end.eval_duration),
      generation_ms:end.eval_duration/1e6,ttft_ms:ttft,elapsed_ms:elapsed,load_ms:end.load_duration/1e6,
      output_sha256:hash(text),response_prefix:text.slice(0,120),runner_bytes:runner?.size??null,runner_vram_bytes:runner?.size_vram??null,
      os_ram_free_bytes:os.freemem(),telemetry:samples});
    first=false;
  }
}catch(e){
  log.add({classification:'NOT TESTED',error:e.message,ready_ms:host?.ready_ms??null});
  process.exitCode=1;
}finally{await host?.stop();log.finish();}
