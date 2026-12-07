// Local operator for the registered Worker process on the receiving host.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createHash,generateKeyPairSync} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {createInterface} from 'node:readline';
import {setTimeout as sleep} from 'node:timers/promises';

const [directory, startupFile] = process.argv.slice(2);
const root = path.resolve(directory);
assert.equal(path.resolve(startupFile),path.join(root,'startup.json'));
const startup = JSON.parse(fs.readFileSync(startupFile,'utf8'));
const exe = path.join(root,process.platform==='win32'?'worker_lab.exe':'worker_lab');
const enrollment = path.join(root,'profile','worker-enrollment.json');
const profile = path.dirname(enrollment);
const keyFile = path.join(root,'identity.json');
const stopFile = path.join(root,'stop.flag');
const deadline = performance.now()+startup.wall_ms;
assert.ok(startup.wall_ms>=60_000&&startup.wall_ms<=14_620_000);
assert.match(startup.source,/^[a-f0-9]{40}$/);
assert.equal(startup.config.data_path_bps,undefined);
assert.equal(startup.config.storage_opt_in,true);

async function digest(file){
  const hash=createHash('sha256');
  for await(const chunk of fs.createReadStream(file))hash.update(chunk);
  return hash.digest('hex');
}
assert.equal(await digest(exe),startup.binary_sha256);
if(!fs.existsSync(keyFile)){
  assert.ok(startup.pairing,'fresh enrollment needs initial operator approval');
  const keys=generateKeyPairSync('ed25519');
  fs.writeFileSync(keyFile,JSON.stringify({device:startup.device,
    pkcs8:keys.privateKey.export({type:'pkcs8',format:'der'}).toString('base64')}),{flag:'wx',mode:0o600});
}
const identity=JSON.parse(fs.readFileSync(keyFile,'utf8'));
assert.equal(identity.device,startup.device);

const logIsFile=fs.fstatSync(1).isFile();
let lastLogSync=0;
function log(kind,data={}){
  fs.writeSync(1,JSON.stringify({at_ms:Date.now(),mono_ms:performance.now(),kind,...data})+'\n');
  if(logIsFile&&(performance.now()-lastLogSync>=1000||kind==='receiver_complete')){
    fs.fsyncSync(1);
    lastLogSync=performance.now();
  }
}
const config={...startup.config,python:startup.python??'',python_root:path.join(root,'compute','python')};
const sensors=()=>({ram_available_bytes:os.freemem(),ram_observed_at:Date.now()});
const children=new Set();
const env={...process.env,CUDA_VISIBLE_DEVICES:'-1',HF_HUB_OFFLINE:'1',TRANSFORMERS_OFFLINE:'1'};

async function open(enroll,loseAck=false){
  const child=spawn(exe,[enroll?'new':'open',profile],{stdio:['pipe','pipe','pipe'],windowsHide:true,env});
  children.add(child);
  const closed=once(child,'exit').finally(()=>children.delete(child));
  child.stdin.on('error',()=>{});
  child.stderr.on('data',data=>process.stderr.write(data));
  const lines=createInterface({input:child.stdout,crlfDelay:Infinity})[Symbol.asyncIterator]();
  async function read(){
    const line=await lines.next();
    if(line.done)throw Error('Worker exited before replying');
    const reply=JSON.parse(line.value);
    if(reply.error)throw Error(String(reply.error));
    return reply;
  }
  async function send(payload){
    child.stdin.write(JSON.stringify(payload)+'\n');
    return read();
  }
  const initial=await send({...identity,config,enabled:!enroll,sensors:sensors(),alias:'Storage delivery lab',
    ...(startup.native_mac_memory?{native_mac_memory:true}:{}),
    prove_expired_storage_grant:startup.prove_expired_storage_grant??true,
    ...(loseAck?{fault:'storage_complete_ack_loss'}:{}),...(enroll?{pairing:startup.pairing}:{})});
  assert.equal(initial.started,true);
  assert.equal(initial.device_id,identity.device);
  log('worker_started',{mode:enroll?'enroll':'reopen',pid:initial.pid,device:identity.device,
    binary_sha256:startup.binary_sha256,source:startup.source,governor:config.policy,
    rss_source:'Worker process',ram_source:startup.native_mac_memory?'kvalah-platform Unified Memory':'os.freemem',
    ...(initial.native_memory?{native_memory:initial.native_memory}:{})});
  return {pid:initial.pid, send,
    async stop(){
      if(child.exitCode===null&&child.signalCode===null){
        await send({op:'stop'});
        child.stdin.end();
      }
      await closed;
    },
    async interrupt(){
      child.kill();
      await closed;
    },
  };
}

let worker;
const ids=[];
const finished=new Set();
const changes=new Map();
const diagnostics=new Map();
let restarted=false,lostAck=false,idle=0,loaded=0,ready=false,priorError=null,controlStopped=false;
const interruptAssignment=startup.interrupt_assignment===undefined?1:startup.interrupt_assignment;
const guard=setTimeout(()=>{
  for(const child of children)child.kill();
},startup.wall_ms+3000);
try{
  if(!fs.existsSync(enrollment)){
    worker=await open(true);
    await worker.stop();
    fs.unlinkSync(startupFile);
  }
  worker=await open(false,startup.ack_loss===true);
  while(performance.now()<deadline&&!fs.existsSync(stopFile)){
    await worker.send({op:'sensors',sample:sensors()});
    const {status}=await worker.send({op:'status'});
    if(status.last_error!==priorError){
      priorError=status.last_error;
      log('worker_diagnostic',{code:priorError,phase:status.phase,connected:status.connected});
    }
    if((status.storage_ready??status.ready)&&!ready){
      ready=true;
      log('saved_profile_ready',{device:identity.device,rss_bytes:status.worker_peak_rss_bytes,
        has_enrollment:fs.existsSync(enrollment),network:'automatic'});
      if(startup.bootstrap_only){
        const probe=await worker.send({op:'storage_control_probe'});
        log('bootstrap_control',{rtt_ms:probe.rtt_ms??null,code:probe.probe_error??null});
        break;
      }
    }
    const transfer=status.storage_delivery;
    if(transfer){
      if(!ids.includes(transfer.id))ids.push(transfer.id);
      const key=worker.pid+'/'+transfer.id+'/'+transfer.started_at;
      const last=changes.get(key)??0;
      const recent=transfer.events.filter(event=>event.serial>last);
      if(recent.length){
        if(recent[0].serial!==last+1)log('observation_gap',{id:transfer.id,pid:worker.pid,expected:last+1,actual:recent[0].serial});
        changes.set(key,recent.at(-1).serial);
        const {durable,reused,events,...summary}=transfer;
        const indices=startup.compact_observations?{durable_count:durable.length,reused_count:reused.length}:{durable,reused};
        log('storage_progress',{pid:worker.pid,transfer:{...summary,...indices,events:recent},
          peak_rss_bytes:status.worker_peak_rss_bytes,optimizer_steps:status.optimizer_steps});
      }
      if(startup.ack_loss&&!lostAck&&status.injected_fault==='storage_complete_ack_loss'){
        lostAck=true;
        log('completion_ack_lost',{id:transfer.id,pid:worker.pid});
        await worker.interrupt();
        worker=await open(false);
        continue;
      }
      if(interruptAssignment!==null&&ids[interruptAssignment]===transfer.id&&!restarted&&transfer.phase==='downloading'
        &&transfer.durable.length>=startup.interrupt_after){
        restarted=true;
        log('interrupt_requested',{id:transfer.id,pid:worker.pid,durable:transfer.durable});
        await worker.interrupt();
        worker=null;
        const ledger=path.join(profile,'artifact-staging','storage-delivery',transfer.artifact+'.json');
        const saved=JSON.parse(fs.readFileSync(ledger,'utf8'));
        log('ledger_after_interrupt',{id:transfer.id,artifact:transfer.artifact,
          indices:saved.received,part_bytes:saved.chunk_bytes});
        await sleep(750);
        worker=await open(false);
        continue;
      }
      if(transfer.phase==='committed'&&!finished.has(transfer.id)){
        const file=path.join(profile,'artifact-staging','storage-delivery',transfer.artifact);
        const sha256=await digest(file);
        const bytes=fs.statSync(file).size;
        assert.equal(sha256,transfer.artifact);
        assert.equal(bytes,transfer.bytes);
        assert.equal(status.optimizer_steps,0);
        finished.add(transfer.id);
        log('storage_file_verified',{id:transfer.id,sha256,bytes,transfer,rss_bytes:status.worker_peak_rss_bytes});
        if(finished.size===startup.completions){
          // Allow the regular signed heartbeat to report the durable completion.
          await sleep(11_500);
          break;
        }
      }
      if(startup.control_only&&transfer.phase==='cancelled'){
        controlStopped=true;
        await sleep(11_500);
        break;
      }
    }
    // Once enrolled, keep probing the signed Control path even when Python
    // readiness expires during a file-only transfer.
    if(ready){
      const group=!transfer||transfer.phase!=='downloading' ?
        ids.length===0&&idle<startup.samples?'idle':null :
        (ids[0]===transfer.id||startup.control_jobs>1)&&loaded<startup.samples?'loaded':null;
      const window=ids.length*2+(transfer?.phase==='downloading'?-1:0);
      const diagnosticCount=diagnostics.get(window)??0;
      const capture=startup.paired_diagnostics&&diagnosticCount<8;
      if(group||capture){
        const value=await worker.send({op:'storage_control_probe'});
        const loadedInFlight=value.same_storage_read===true;
        const idleInFlight=value.inflight_before===false&&value.inflight_after===false&&value.payload_delta_bytes===0;
        const valid=!startup.strict_control||(group==='loaded'?loadedInFlight:idleInFlight);
        const sample={rtt_ms:value.rtt_ms??null,code:value.probe_error??null,
          data_in_flight:loadedInFlight,payload_delta_bytes:value.payload_delta_bytes??null,
          id:transfer?.id??null,runtime_ready:status.ready,connected:status.connected};
        if(group)log(valid?'control_rtt':'control_rtt_excluded',{group,...sample});
        if(capture){
          diagnostics.set(window,diagnosticCount+1);
          log('diagnostic_control',{window,phase:window%2===0?'idle':'loaded',
            received_bytes:transfer?.received_bytes??0,...sample});
        }
        if(group&&valid&&Number.isFinite(value.rtt_ms)){
          if(group==='idle')idle++;
          else loaded++;
        }
      }
    }
    await sleep(500);
  }
  if(finished.size!==startup.completions||(startup.control_only&&!controlStopped)){
    throw Error('bounded Worker run ended before the expected completions');
  }
  log('receiver_complete',{completed:finished.size,idle_samples:idle,loaded_samples:loaded,restarted,lost_ack:lostAck});
}finally{
  clearTimeout(guard);
  try{
    if(worker)await worker.stop();
  }finally{
    for(const child of children)child.kill();
  }
}
