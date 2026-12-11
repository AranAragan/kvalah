import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { pairingString } from '../../../compute/worker/client.mjs';
import { eventually, keys, lab } from '../rust04/lab.mjs';
import { rustWorker, testIdentity, workerConfig } from '../rust05/worker-lab.mjs';

const [coordinator, executable, output] = process.argv.slice(2).map(value=>path.resolve(value));
assert.ok(coordinator&&executable&&output);
const scope = await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-storage-admission-'));
const serverPath = path.join(scope,'coordinator');
const workerPath = path.join(scope,'worker');
const large = path.join(scope,'legacy.bin');
const small = path.join(scope,'feasible.bin');
const registration = testIdentity();
const device = registration.device;
const key = keys();
const config = {...workerConfig(process.execPath),python:'',python_root:'',storage_opt_in:true};
const long = {grant_ms:120000,lease_ms:135000,job_ms:270000};
const probe = {grant_ms:8000,lease_ms:16000,job_ms:30000};
const report = {source:process.env.KVALAH_CANDIDATE_SHA??null,physical:false};
let server, worker;

try {
  await fs.writeFile(large,Buffer.alloc(1<<20,0x32));
  await fs.writeFile(small,Buffer.alloc(16<<10,0x69));
  server = await lab(coordinator,serverPath,{identity:{...key,loopback_rate_bps:1000000}});
  const port = Number(new URL(server.endpoint).port);
  const {code} = await server.command({op:'pair'});
  worker = await rustWorker(executable,workerPath,{keys:registration,config,
    pairing:pairingString({...server,code})});
  await server.command({op:'approve',device});
  await eventually(async()=> (await server.command({op:'device',device})).capabilities?.storage_delivery_v1,
    'registered signed Storage Worker');
  await worker.stop();
  const legacy = await server.command({op:'storage_publish',file:large,chunk_bytes:1<<20});
  const feasible = await server.command({op:'storage_publish',file:small,chunk_bytes:16<<10});
  const enqueue = (artifact, window) => server.command({
    op:'storage_enqueue',device,artifact:artifact.artifact,layout:artifact.layout,window,
  });
  const older = await enqueue(feasible,long);
  const newer = await enqueue(legacy,long);
  await server.stop();
  server = await lab(coordinator,serverPath,{mode:'open',port,identity:{...key,loopback_rate_bps:96000}});
  await assert.rejects(enqueue(legacy,long),{code:'CONFLICT'});
  worker = await rustWorker(executable,workerPath,{keys:registration,config});
  const receipt = await eventually(async()=>{
    const status = await server.command({op:'storage_status',id:older.id});
    return status.state === 'completed' && status;
  },'the older feasible job bypasses the blocked layout');
  const sample = await eventually(async()=>{
    const status = await worker.sample();
    return status.storage_admission?.reason === 'STORAGE_PART_WINDOW' && status;
  },'a blocked layout reports its actual reason to the Worker');
  const status = await server.command({op:'storage_status',id:newer.id});
  const requests = (await server.command({op:'storage_observations'}))
    .filter(event=>event.event==='part_requested');
  assert.equal(receipt.layout,feasible.layout);
  assert.equal(status.state,'pending');
  assert.equal(status.layout,legacy.layout);
  assert.equal(sample.storage_admission.part_ceiling_bytes_s,9840);
  assert.equal(sample.charged_payload_bytes,16<<10);
  assert.ok(requests.length>0 && requests.every(row=>row.id===older.id));
  report.fixed={bits_s:96000,ceiling:9840,legacy:status,older:receipt,requests,
    admission:sample.storage_admission,charge:sample.charged_payload_bytes};
  await worker.stop();
  await server.stop();
  server = await lab(coordinator,serverPath,{mode:'open',port,identity:{...key,loopback_rate_bps:64000}});
  const plan = await server.command({op:'storage_publish_planned',file:large,window:probe,overhead_ms:500});
  assert.equal(plan.chunk_bytes,16<<10);
  assert.equal(plan.artifact,legacy.artifact);
  assert.notEqual(plan.layout,legacy.layout);
  await assert.rejects(server.command({op:'storage_publish_planned',file:large,
    window:{...probe,grant_ms:4000},overhead_ms:500}),{code:'CONFLICT'});
  report.unknown={ceiling:6560,window:probe,layout:plan,minimum_denied:true};
  report.status='PASS';
} catch(error) {
  report.status='FAIL';
  report.error=error.message;
  throw error;
} finally {
  await fs.writeFile(output,JSON.stringify(report,null,2)+'\n');
  await worker?.stop().catch(error=>console.error(error.message));
  await server?.stop().catch(error=>console.error(error.message));
  await fs.rm(scope,{recursive:true,force:true,maxRetries:5,retryDelay:100});
}
