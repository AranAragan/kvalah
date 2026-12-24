import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { pairingString } from '../../../compute/worker/client.mjs';
import { eventually, keys, lab } from '../rust04/lab.mjs';
import { rustWorker, testIdentity, workerConfig } from '../rust05/worker-lab.mjs';

const [coordinator, executable, output] = process.argv.slice(2,5).map(value=>path.resolve(value));
const longPause=process.argv[5]==='--after-short-lease';
assert.ok(coordinator&&executable&&output);
const scope=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-storage-window-'));
const profile=path.join(scope,'worker');
const identity=testIdentity();
const device=identity.device;
const window=longPause?{grant_ms:18_000,lease_ms:30_000,job_ms:180_000}
  :{grant_ms:25_000,lease_ms:40_000,job_ms:270_000};
const linkBitsPerSecond=64_000;
const expectedPayloadBytesPerSecond=6560;
const data=Buffer.alloc((longPause?256:1024)*1024,0x72);
const file=path.join(scope,'synthetic.bin');
const digest=createHash('sha256').update(data).digest('hex');
const report={source:process.env.KVALAH_CANDIDATE_SHA??process.env.RUST01_CANDIDATE??null,rate_cap_bits_s:linkBitsPerSecond,sha256:digest,
  bytes:data.length,physical:false,window};
let server,worker,job;

try{
  await fs.writeFile(file,data);
  server=await lab(coordinator,path.join(scope,'coordinator'),{
    // Keep the constrained link reproducible while testing durable ACK recovery.
    // Adaptive control-delay feedback can lower the service rate to 1640 B/s.
    identity:{...keys(),loopback_rate_bps:linkBitsPerSecond,loopback_fixed_rate:true},
  });
  report.pacing_before=(await server.command({op:'storage_traffic'})).pacer;
  assert.equal(report.pacing_before.rate_bytes_s,expectedPayloadBytesPerSecond);
  const {code}=await server.command({op:'pair',alias:'Storage GET window'});
  const config={...workerConfig(process.execPath),python:'',python_root:'',storage_opt_in:true};
  worker=await rustWorker(executable,profile,{
    keys:identity,config,pairing:pairingString({...server,code}),
  });
  await server.command({op:'approve',device});
  await eventually(async()=>((await server.command({op:'device',device})).capabilities?.storage_delivery_v1),
    'Storage capability');
  if(!longPause){
    const legacy=await server.command({op:'storage_publish',file,chunk_bytes:data.length});
    assert.equal(legacy.artifact,digest);
    await assert.rejects(server.command({
      op:'storage_enqueue',device,artifact:digest,layout:legacy.layout,
      window:{grant_ms:120_000,lease_ms:135_000,job_ms:270_000},
    }),{code:'CONFLICT'});
    assert.deepEqual(await server.command({op:'storage_observations'}),[]);
    assert.equal((await worker.sample()).charged_payload_bytes,0);
    report.impossible_legacy={layout:legacy.layout,code:'CONFLICT',requests:0,charge:0};
  }

  const plan=await server.command({op:'storage_publish_planned',file,window,goodput_bytes_s:5000,overhead_ms:500});
  assert.equal(plan.chunk_bytes,32*1024);
  assert.equal(plan.artifact,digest);
  if(report.impossible_legacy)assert.notEqual(plan.layout,report.impossible_legacy.layout);
  job=await server.command({op:'storage_enqueue',device,artifact:digest,layout:plan.layout,window});
  const started=performance.now();
  const prefix=await eventually(async()=>{
    const sample=await worker.sample();
    return sample.storage_delivery?.durable.length>=3&&sample.storage_delivery;
  },'verified prefix before Worker interruption',55_000);
  const savedIndexes=[...prefix.durable];
  report.before_restart=prefix;
  await worker.crash();
  if(longPause){
    report.paused=await eventually(async()=>{
      const status=await server.command({op:'storage_status',id:job.id});
      return status.state==='paused'&&status;
    },'short lease elapsed while immutable job remains authorized',window.lease_ms+5_000);
    assert.equal(report.paused.generation,prefix.generation);
  }
  worker=await rustWorker(executable,profile,{keys:identity,config,fault:'storage_complete_ack_loss'});
  const committed=await eventually(async()=>{
    const status=await server.command({op:'storage_status',id:job.id});
    if(status.state==='expired')throw Error('Storage expired before the complete ACK test');
    const sample=await worker.sample();
    return status.state==='completed'&&sample.injected_fault==='storage_complete_ack_loss'&&{sample,status};
  },'durable complete with lost ACK after Worker restart',window.job_ms);
  assert.equal(committed.status.artifact,digest);
  assert.equal(committed.status.layout,plan.layout);
  assert.equal(committed.status.deadline,job.deadline);
  assert.ok(committed.status.generation>prefix.generation);
  const transfer=committed.sample.storage_delivery;
  for(const index of savedIndexes){
    assert.ok(transfer.reused.includes(index));
    assert.ok(!transfer.events.some(event=>event.event==='requested'&&event.index===index));
  }
  report.after_restart=committed;
  await worker.stop();
  worker=await rustWorker(executable,profile,{keys:identity,config});
  const replayed=await eventually(async()=>{
    const sample=await worker.sample();
    return sample.storage_delivery?.events.some(event=>event.event==='completion_replayed')&&sample;
  },'durable ACK is replayed without a new charge',30_000);
  const events=await server.command({op:'storage_observations'});
  assert.equal(events.filter(event=>event.event==='completed').length,1);
  if(longPause){
    assert.ok(events.some(event=>event.event==='rearmed'&&event.generation===committed.status.generation));
    assert.equal(committed.status.first_lease_expires,report.paused.first_lease_expires);
    assert.equal(committed.status.deadline,report.paused.deadline);
  }
  assert.equal(replayed.storage_delivery.durable_bytes,data.length);
  assert.equal(replayed.charged_payload_bytes,committed.sample.charged_payload_bytes);
  report.pacing_after=(await server.command({op:'storage_traffic'})).pacer;
  assert.equal(report.pacing_after.rate_bytes_s,expectedPayloadBytesPerSecond);
  assert.ok(report.pacing_after.released_bytes>=data.length);
  report.replayed_charge_bytes=replayed.charged_payload_bytes;
  report.reused=savedIndexes;
  report.assignment=committed.status;
  report.server_events=events;
  report.elapsed_ms=performance.now()-started;
  report.status='PASS';
}catch(error){
  report.status='FAIL';
  report.error=error.message;
  if(job)report.assignment=await server.command({op:'storage_status',id:job.id}).catch(()=>null);
  if(worker){
    report.worker_at_failure=await worker.sample().catch(()=>null);
    report.worker_stderr=worker.diagnostics();
  }
  if(server){
    report.server_events=await server.command({op:'storage_observations'}).catch(()=>null);
    const traffic=await server.command({op:'storage_traffic',decision_after:0,decision_limit:32}).catch(()=>null);
    report.pacing_at_failure=traffic;
    if(traffic?.decision_page){
      const {epoch,oldest,latest}=traffic.decision_page;
      report.pacing_tail_at_failure=(await server.command({op:'storage_traffic',decision_epoch:epoch,
        decision_after:Math.max(oldest-1,latest-96),decision_limit:96}).catch(()=>null))?.decision_page;
    }
  }
  throw error;
}finally{
  await fs.writeFile(output,JSON.stringify(report,null,2)+'\n');
  await worker?.stop().catch(error=>console.error('Worker cleanup:',error.message));
  await server?.stop().catch(error=>console.error('Coordinator cleanup:',error.message));
  await fs.rm(scope,{recursive:true,force:true,maxRetries:10,retryDelay:100})
    .catch(error=>console.error('Profile cleanup:',error.code));
}
