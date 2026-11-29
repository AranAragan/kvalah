import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {spawn,spawnSync} from 'node:child_process';
import {argv,ensureCapacity,nvidia,runLog,stats} from '../common.mjs';
import {installedBinary,modelFile,modelHash} from './model.mjs';

const cpu=argv.cpu===true;
const exe=path.resolve(String(argv.bin||installedBinary('llama-bench',process.platform==='darwin'?'metal':'vulkan')));
const reps=Number(argv.reps||3);
const prompt=String(argv.prompt||(cpu?'128':'128,512,2048,4096,8192'));
const generation=String(argv.gen||(cpu?'128':'128,256,512'));
const checkInts=text=>/^\d+(,\d+)*$/.test(text);
const rpc=argv.rpc?String(argv.rpc):null;
if(rpc&&(!rpc.split(',').every(x=>/^127\.0\.0\.1:\d{1,5}$/.test(x))||!argv['remote-idle']))
  throw Error('Use existing loopback Kvalah RPC tunnels and confirm remote Compute is idle');
if(!checkInts(prompt)||!checkInts(generation)||!Number.isInteger(reps)||reps<1||reps>20)throw Error('Invalid benchmark matrix');
ensureCapacity();
const {file,model,digest_hint}=modelFile(argv),digest=await modelHash(file);
if(digest_hint&&digest!==digest_hint)throw Error('Existing model file failed the manifest digest check');
const binaryVersion=spawnSync(exe,['--version'],{encoding:'utf8',windowsHide:true,timeout:10000});
const build=(binaryVersion.stdout+'\n'+binaryVersion.stderr).match(/(?:build|version =).*$/m)?.[0]??null;
const config=argv.config|| (rpc?'rpc':cpu?'cpu':'msi-single');
const initial=nvidia(),mode=cpu?'cpu':'gpu';
const log=runLog('micro-'+config,{area:'distributed',classification:'MEASURED',config,model,model_sha256:digest,model_bytes:fs.statSync(file).size,
  llama_build:build,driver:initial?.[0]?.driver??null,mode,slots:1,cache_state:'warm microbench',rpc_workers:rpc?.split(',').length||0});
const args=['-m',file,'-p',prompt,'-n',generation,'-r',String(reps),'-o','json','-t',String(argv.threads||4),
  '-ngl',cpu?'0':'999','-dev',String(argv.device||(cpu?'none':process.platform==='darwin'?'Metal':'Vulkan0'))];
if(rpc)args.push('-rpc',rpc);
if(argv.split)args.push('-ts',String(argv.split));
if(argv.pg)args.push('-pg',String(argv.pg));
let child, timer, watchdog, stdout='',stderr='',failed=null;
const telemetry=[];
try{
  ensureCapacity();
  child=spawn(exe,args,{windowsHide:true,stdio:['ignore','pipe','pipe']});
  child.stdout.setEncoding('utf8').on('data',x=>stdout+=x);
  child.stderr.setEncoding('utf8').on('data',x=>stderr=(stderr+x).slice(-24000));
  timer=setInterval(()=>{
    try{ensureCapacity();telemetry.push({ram_free_bytes:os.freemem(),gpu:nvidia()});}
    catch(e){failed=e.message;child.kill();}
  },2500);
  const limit=Number(argv.seconds||180);
  watchdog=setTimeout(()=>{failed='local measurement deadline';child.kill();},limit*1000);
  const code=await new Promise((resolve,reject)=>{child.once('error',reject);child.once('close',resolve);});
  if(code!==0||failed)throw Error(failed||('llama-bench exited '+code));
  const data=JSON.parse(stdout.slice(stdout.indexOf('[')));
  if(!Array.isArray(data)||!data.length)throw Error('No llama-bench records');
  for(const d of data){
    const timings={...d};delete timings.model_filename;
    log.add({metric:'llama_bench',prompt_tokens:d.n_prompt,output_tokens:d.n_gen,speed_tps:stats(d.samples_ts||[]),
      timing_ns:stats(d.samples_ns||[]),native:timings,ttft_ms:null,accepted:true});
  }
}catch(e){log.add({classification:'NOT TESTED',metric:'benchmark_unavailable',error:e.message,log_tail:stderr.slice(-1600)});process.exitCode=1;}
finally{
  clearInterval(timer);clearTimeout(watchdog);
  for(const t of telemetry)log.add({metric:'host_telemetry',...t});
  log.finish();
}
