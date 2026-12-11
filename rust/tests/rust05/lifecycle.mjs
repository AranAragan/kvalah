import assert from 'node:assert/strict';
import {spawn,spawnSync} from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {performance} from 'node:perf_hooks';
import {createCoordinatorService} from '../../../compute/coordinator/service.mjs';
import {createClient} from '../../../compute/worker/client.mjs';
import {eventually} from '../rust04/lab.mjs';
import {rustWorker,testIdentity,workerConfig} from './worker-lab.mjs';

const [worker,python,output]=process.argv.slice(2);
assert.ok(worker&&python&&output);
const base=fs.realpathSync.native(os.tmpdir());
const root=fs.mkdtempSync(path.join(base,'kvalah-rust05-lifecycle-'));
const observations=[];
let coordinator,client,specimen,noise;
const bind='127.0.0.1';

function running(pid){
  if(process.platform!=='win32'){
    const p=spawnSync('ps',['-p',String(pid),'-o','stat='],{encoding:'utf8'});
    return p.status===0&&p.stdout.trim()!==''&&!p.stdout.trimStart().startsWith('Z');
  }
  try{process.kill(pid,0);return true;}catch{return false;}
}

async function fixture(){
  const controlled=path.join(root,'slow');
  fs.mkdirSync(path.join(controlled,'kvalah_compute'),{recursive:true});
  fs.writeFileSync(path.join(controlled,'kvalah_compute','__init__.py'),'');
  fs.writeFileSync(path.join(controlled,'kvalah_compute','sidecar.py'),[
    'import os, sys, time, subprocess',
    'p=subprocess.Popen([sys.executable,"-c","import time; time.sleep(120)"])',
    'with open("fixture-pids","w",encoding="utf8") as f: f.write(str(os.getpid())+" "+str(p.pid))',
    'time.sleep(120)',
  ].join('\n'));
  const pair=coordinator.createPairing().pairing;
  const keys=testIdentity();
  specimen=await rustWorker(path.resolve(worker),path.join(root,'abrupt'),{
    keys,pairing:pair,config:workerConfig(python,'auto',controlled),
  });
  coordinator.coord.approveDevice(keys.device);
  const pids=await eventually(()=>{
    const file=path.join(controlled,'fixture-pids');
    if(!fs.existsSync(file))return null;
    const ids=fs.readFileSync(file,'utf8').trim().split(' ').map(Number);
    return ids.length===2&&ids.every(n=>Number.isInteger(n)&&n>0)?ids:null;
  },'owned Sidecar nested process');
  const state=await eventually(async()=>{
    const s=await specimen.sample();
    return s.last_heartbeat_at_ms?s:null;
  },'live signed heartbeat during a stuck Python import');
  assert.ok(state.live&&state.connected&&!state.ready);
  noise=spawn(path.resolve(python),['-c','import time; time.sleep(60)'],{stdio:'ignore',windowsHide:true});
  assert.ok(noise.pid>0);
  assert.ok(pids.every(running));
  const cutoff=performance.now();
  await specimen.crash();
  try{
    await eventually(()=>pids.every(pid=>!running(pid)),'terminated owned process tree after Worker SIGKILL',8000);
  }catch(error){
    const processTable=process.platform==='win32'?null:spawnSync('ps',
      ['-p',pids.join(','),'-o','pid=,ppid=,pgid=,stat='],{encoding:'utf8'}).stdout.trim();
    observations.push({name:'owned_processes_after_sigkill',status:'FAIL',
      alive:pids.map(running),process_table:processTable});
    throw error;
  }
  assert.ok(running(noise.pid));
  noise.kill();
  noise=null;
  observations.push({name:'nonblocking_probe_and_abrupt_sidecar_tree',status:'PASS',
    readiness:state.ready,heartbeat_during_probe:state.last_heartbeat_at_ms!==null,owned_processes:2,
    unrelated_process_preserved:true,elapsed_ms:performance.now()-cutoff});
  specimen=null;
}

try{
  const directory=path.join(root,'coordinator');
  coordinator=createCoordinatorService({dir:directory});
  let info=await coordinator.start({bindIp:bind,port:0});
  const endpoint=info.endpoint;
  const pin=info.fingerprint;
  await fixture();
  const keys=testIdentity();
  specimen=await rustWorker(path.resolve(worker),path.join(root,'sessions'),
    {keys,pairing:coordinator.createPairing().pairing,config:workerConfig(python)});
  coordinator.coord.approveDevice(keys.device);
  const ready=await eventually(async()=>{
    const state=await specimen.sample();
    return state.ready?state:null;
  },'native Worker becomes ready');
  const second=await eventually(async()=>{
    const state=await specimen.sample();
    return state.last_heartbeat_at_ms>ready.last_heartbeat_at_ms?state:null;
  },'regular idle heartbeat',18000);
  assert.equal(second.connection_failures,0);
  const cadence=second.last_heartbeat_at_ms-ready.last_heartbeat_at_ms;
  assert.ok(cadence>=9000&&cadence<15000);
  observations.push({name:'ten_second_idle_cadence',status:'PASS',cadence_ms:cadence});

  const before=coordinator.coord.db.prepare('SELECT session_id FROM devices WHERE id=?').get(keys.device).session_id;
  coordinator.coord.db.prepare('UPDATE devices SET session_id=NULL WHERE id=?').run(keys.device);
  await specimen.command({op:'enable',value:true});
  const repaired=await eventually(async()=>{
    const active=coordinator.coord.db.prepare('SELECT session_id FROM devices WHERE id=?').get(keys.device).session_id;
    return active&&active!==before&&(await specimen.sample()).ready;
  },'single restored session');
  assert.equal(repaired,true);
  observations.push({name:'session_required_replaced',status:'PASS'});

  await coordinator.close();
  coordinator=null;
  await specimen.command({op:'enable',value:true});
  const offline=await eventually(async()=>{
    const state=await specimen.sample();
    return !state.connected&&state.last_error?state:null;
  },'observable offline state',15000);
  const outage=performance.now();
  assert.ok(offline.live&&!offline.ready&&offline.last_heartbeat_at_ms);
  observations.push({name:'coordinator_offline',status:'PASS',code:offline.last_error,ready:offline.ready});
  coordinator=createCoordinatorService({dir:directory});
  info=await coordinator.start({bindIp:bind,port:Number(new URL(endpoint).port)});
  assert.equal(info.endpoint,endpoint);
  assert.equal(info.fingerprint,pin);
  const restored=await eventually(async()=>{
    const state=await specimen.sample();
    return state.connected&&state.last_heartbeat_at_ms>offline.last_heartbeat_at_ms?state:null;
  },'signed heartbeat after Coordinator restart',20000);
  const heartbeatRecovery=performance.now()-outage;
  const online=await eventually(async()=>{
    const state=await specimen.sample();
    return state.ready?state:null;
  },'runtime rechecked after Coordinator interruption',60000);
  observations.push({name:'session_required_and_coordinator_reconnect',status:'PASS',
    offline_code:offline.last_error,prior_telemetry_kept:true,heartbeat_restored_ms:heartbeatRecovery,
    ready_restored_ms:performance.now()-outage,stale_runtime_disallowed:!restored.ready,
    reconnect_attempts:online.connection_failures-offline.connection_failures});

  client=createClient({...info,identity:{device_id:keys.device,private_key:keys.pkcs8}});
  await client.post('/v2/devices/session',{});
  await specimen.command({op:'enable',value:true});
  const fenced=await eventually(async()=>{
    const state=await specimen.sample();
    return !state.live&&state.last_error==='SESSION_SUPERSEDED'?state:null;
  },'competing session fences the old native Worker');
  assert.equal(fenced.ready,false);
  observations.push({name:'superseded_session_terminal',status:'PASS',code:fenced.last_error});
}catch(error){
  let snapshot;
  try{snapshot=specimen&&await specimen.sample();}catch{}
  observations.push({name:'exception',status:'FAIL',error:error.stack,snapshot});
  process.exitCode=1;
}finally{
  client?.close();
  noise?.kill();
  await specimen?.stop().catch(()=>{});
  await coordinator?.close().catch(()=>{});
  fs.writeFileSync(output,JSON.stringify({source:process.env.KVALAH_CANDIDATE_SHA??null,
    status:process.exitCode?'FAIL':'PASS',platform:process.platform,observations},null,2)+'\n');
  if(path.dirname(root)===base&&fs.realpathSync.native(root)===root)fs.rmSync(root,{recursive:true,force:true,maxRetries:4});
}
console.log(JSON.stringify({status:process.exitCode?'FAIL':'PASS',observations}));
