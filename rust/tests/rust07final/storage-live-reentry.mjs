import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { setTimeout as wait } from 'node:timers/promises';
import { pairingString } from '../../../compute/worker/client.mjs';
import { eventually, keys, lab } from '../rust04/lab.mjs';
import { rustWorker, testIdentity, workerConfig } from '../rust05/worker-lab.mjs';

const [coordinator, binary, python, output]=process.argv.slice(2);
assert.ok(coordinator&&binary&&python&&output);
const root=fs.mkdtempSync(path.join(os.tmpdir(),'kvalah-storage-live-'));
const reserve=2**31;
const chunk=256*1024;
const stable={on_battery:false,idle_s:1200,game:false,memory_pressure:'normal'};
const high=reserve+32*2**20;
let available=high;
let worker, service;
let stage='start';
let latest;
const trace=[];

async function sample(){
  latest=await worker.sample();
  return latest.storage_delivery;
}

try{
  service=await lab(coordinator,path.join(root,'coordinator'),{
    identity:{...keys(),loopback_rate_bps:450_000}
  });
  const device=testIdentity();
  const {code}=await service.command({op:'pair',alias:'Storage live memory test'});
  const config={...workerConfig(python),python:'',python_root:'',storage_opt_in:true,
    policy:{gpu_target_pct:0}};
  worker=await rustWorker(binary,path.join(root,'worker'),{keys:device,config,
    pairing:pairingString({...service,code}),sample:()=>({...stable,ram_available_bytes:available})});
  await service.command({op:'approve',device:device.device});
  const payload=Buffer.alloc(chunk*4,3);
  const hash=createHash('sha256').update(payload).digest('hex');
  const file=path.join(root,'artifact');
  fs.writeFileSync(file,payload);
  const asset=await service.command({op:'storage_publish',file,chunk_bytes:chunk});
  assert.equal(asset.artifact,hash);
  const queued=await service.command({op:'storage_enqueue',device:device.device,
    artifact:asset.artifact,layout:asset.layout,window:{grant_ms:13000,lease_ms:22000,job_ms:90000}});
  stage='live_part';
  const active=await eventually(async()=>{
    const report=await sample();
    return report?.durable_bytes>=chunk&&report.durable_bytes<report.bytes&&
      report.events.some(event=>event.event==='requested'&&!report.durable.includes(event.index))&&report;
  },'verified prefix and outstanding signed request',35000);
  const prefix=[...active.durable];
  const heartbeat=latest.last_heartbeat_at_ms;
  trace.push({stage,bytes:active.durable_bytes,events:active.events});
  stage='live_gate';
  available=reserve-1024;
  const paused=await eventually(async()=>{
    const report=await sample();
    const evidence=report?.events.find(event=>event.event==='governor_denied'&&event.stage==='renew_reservation');
    return evidence&&report.phase==='interrupted'&&{report,evidence};
  },'live signed transfer stopped by the renew memory check',8000);
  trace.push({stage,...paused});
  const charged=latest.charged_payload_bytes;
  assert.equal(paused.evidence.governor.buffer_bytes,0);
  stage='unstable_recovery';
  available=high;
  await sample();
  await wait(750);
  available=reserve-1024;
  await sample();
  await wait(700);
  const started=performance.now();
  available=high;
  const resumed=await eventually(async()=>{
    const report=await sample();
    return report?.generation>=paused.report.generation&&report?.events.some(event=>
      event.event==='requested'&&!paused.report.events.some(previous=>previous.request_id===event.request_id))&&report;
  },'large part restarts after the stable sample window',15000);
  const elapsed=performance.now()-started;
  assert.ok(elapsed>=1900,'observed the predeclared two-second stable window');
  assert.ok(prefix.every(index=>resumed.reused.includes(index)));
  trace.push({stage,elapsed_ms:elapsed,generation:resumed.generation,events:resumed.events});

  stage='commit';
  const done=await eventually(async()=>{
    const report=await sample();
    return report?.phase==='committed'&&report;
  },'signed Storage commit after rearming',45000);
  assert.equal(done.id,queued.id);
  assert.equal(done.artifact,hash);
  assert.equal(done.durable_bytes,payload.length);
  assert.ok(latest.last_heartbeat_at_ms>heartbeat);
  assert.ok(latest.charged_payload_bytes>=charged);
  assert.ok(done.events.filter(event=>event.event==='requested').every(event=>!prefix.includes(event.index)));
  trace.push({stage,quota:latest.charged_payload_bytes,report:done});
  fs.writeFileSync(output,JSON.stringify({status:'PASS',mode:'real signed HTTPS; injected RAM samples',trace},null,2)+'\n');
}catch(error){
  fs.writeFileSync(output,JSON.stringify({status:'FAIL',stage,error:error.message,trace,latest},null,2)+'\n');
  throw error;
}finally{
  await worker?.stop();
  await service?.stop();
  // Leave the isolated signed state beside the report for audit.
}
