import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { pairingString } from '../../../compute/worker/client.mjs';
import { eventually, keys as coordinatorIdentity, lab } from '../rust04/lab.mjs';
import { rustWorker, testIdentity, workerConfig } from '../rust05/worker-lab.mjs';

const [coordinator, executable, python, output] = process.argv.slice(2);
const temporary = fs.realpathSync(os.tmpdir());
const directory = fs.mkdtempSync(path.join(temporary, 'kvalah-storage-probe-'));
const report = [];

async function run(coo, timing) {
  const root = path.join(directory, timing);
  const packageDir = path.join(root, 'kvalah_compute');
  const profile = path.join(root, 'profile');
  const markers = path.join(packageDir, 'probe-starts');
  fs.mkdirSync(packageDir, { recursive: true });
  fs.writeFileSync(path.join(packageDir, '__init__.py'), '');
  fs.writeFileSync(path.join(packageDir, 'sidecar.py'), `import json, sys, time
from pathlib import Path
marker = Path(__file__).with_name("probe-starts")
for line in sys.stdin:
    request = json.loads(line)
    if request.get("cmd") != "probe":
        continue
    previous = marker.exists()
    with marker.open("a") as stream:
        stream.write("probe\\n")
    if ${timing === 'periodic' ? 'True' : 'False'} and not previous:
        print(json.dumps({"type": "error", "id": request["id"], "code": "RUNTIME_REQUIRED"}), flush=True)
    else:
        time.sleep(300)
`);
  const starts = () => fs.existsSync(markers) ? fs.readFileSync(markers, 'utf8').trim().split('\n').length : 0;
  const data = Buffer.alloc(384 * 1024, timing === 'periodic' ? 2 : 1);
  const file = path.join(root, 'fixture.synth');
  fs.writeFileSync(file, data);
  const artifact = await coo.command({ op: 'storage_publish', file, chunk_bytes: 256 * 1024 });
  const expected = createHash('sha256').update(data).digest('hex');
  assert.equal(artifact.artifact, expected);
  const keys = testIdentity();
  const config = { ...workerConfig(python, 'auto', root), storage_opt_in: true };
  const { code } = await coo.command({ op: 'pair', alias: timing });
  const pairing = pairingString({ ...coo, code });
  let worker = await rustWorker(executable, profile, { keys, pairing, config: { ...config, python: '' } });
  const device = () => coo.command({ op: 'device', device: keys.device });
  const enqueue = () => coo.command({ op: 'storage_enqueue', device: keys.device,
    artifact: artifact.artifact, layout: artifact.layout,
    window: { grant_ms: 13000, lease_ms: 22000, job_ms: 60000 } });
  let queuedAt;
  async function queue() {
    queuedAt = performance.now();
    return enqueue();
  }
  try {
    await coo.command({ op: 'approve', device: keys.device });
    await eventually(async () => (await device()).capabilities?.storage_delivery_v1,
      'signed heartbeat from the enrolled Storage Worker');
    await worker.stop();
    let assignment;
    if (timing === 'before-start') assignment = await queue();
    worker = await rustWorker(executable, profile, { keys, config, enabled: timing === 'periodic' });
    const requiredStarts = timing === 'periodic' ? 2 : 1;
    const probePid = await eventually(async () => {
      const snapshot = await worker.sample();
      return starts() >= requiredStarts && snapshot.python_pid;
    }, 'configured Python entered the blocking probe', 14000);
    if (timing === 'periodic') {
      assignment = await queue();
    } else {
      const outstanding = await coo.command({ op: 'storage_status', id: assignment.id });
      assert.notEqual(outstanding.state, 'completed');
      await worker.command({ op: 'enable', value: true });
    }
    const snapshot = await eventually(async () => {
      const state = await coo.command({ op: 'storage_status', id: assignment.id });
      if (state.state !== 'completed') return false;
      const sample = await worker.sample();
      return sample.storage_delivery?.phase === 'committed' && sample;
    }, 'Storage commits while the Python probe is still blocked', 14000);
    assert.equal(snapshot.python_pid, probePid);
    assert.equal(snapshot.ready, false);
    assert.equal(snapshot.training_invocations, 0);
    const admitted = await device();
    assert.equal(admitted.capabilities.storage_delivery_v1, true);
    assert.equal(admitted.capabilities.preflight_ok, false);
    assert.equal(admitted.status.eligible, false);
    assert.equal(snapshot.storage_delivery.artifact, expected);
    const commit_ms = performance.now() - queuedAt;
    const stopped = await worker.stop();
    assert.equal(stopped.python_pid, null);
    report.push({ timing, commit_ms, sha256: expected, bytes: data.length,
      probe_started: starts(), active_probe_at_commit: true, training_preflight_ok: false, quiesced: true });
  } finally {
    await worker.stop();
  }
}

const coo = await lab(coordinator, path.join(directory, 'coordinator'));
async function independentStorage(coo) {
  const root = path.join(directory, 'independent');
  fs.mkdirSync(root);
  const keys = testIdentity();
  const file = path.join(root, 'artifact.synth');
  const data = Buffer.alloc(3 * 2**20, 7);
  const chunk = 256 * 1024;
  fs.writeFileSync(file, data);
  const artifact = await coo.command({op:'storage_publish',file,chunk_bytes:chunk});
  assert.equal(artifact.artifact, createHash('sha256').update(data).digest('hex'));
  const config = {...workerConfig(python), python:'', python_root:'',
    storage_opt_in:true, disk_available_bytes:0,
    fusion_model:{directory:path.join(root,'missing-model'),files_digest:artifact.artifact,max_context:96},
    policy:{gpu_target_pct:0}};
  const sample = {on_battery:false,idle_s:1200,memory_pressure:'normal',
    ram_available_bytes:2**31 + 32*2**20};
  const profile = path.join(root, 'profile');
  const {code} = await coo.command({op:'pair',alias:'Separate roles'});
  const worker = await rustWorker(executable,profile,{keys,config,pairing:pairingString({...coo,code}),sample:()=>sample});
  const device = () => coo.command({op:'device',device:keys.device});
  try {
    await coo.command({op:'approve',device:keys.device});
    await eventually(async()=> (await device()).capabilities?.storage_delivery_v1, 'signed Storage capability');
    const task = await coo.command({op:'storage_enqueue',device:keys.device,
      artifact:artifact.artifact,layout:artifact.layout,window:{grant_ms:13000,lease_ms:22000,job_ms:90000}});
    const unknown=await eventually(async()=>{
      const status=await worker.sample();
      return status.connected&&status.transfer_blocking_reason==='sensor_unavailable_game'&&status;
    },'gentle retains the unknown game hold');
    assert.equal(unknown.storage_ready,false);
    assert.equal(unknown.runtime_error,'SETUP_REQUIRED');
    assert.equal((await coo.command({op:'storage_status',id:task.id})).state,'pending');
    sample.game=false;
    sample.memory_pressure='warning';
    const partial=await eventually(async()=>{
      const status=await worker.sample();
      return status.storage_delivery?.phase==='downloading'&&status.storage_delivery.durable_bytes>=chunk&&status;
    },'durable signed download with GPU duty zero during memory warning',25000);
    assert.equal(partial.ready,false);
    assert.equal(partial.python_pid,null);
    assert.equal(partial.storage_ready,true);
    assert.equal(partial.compute_blocking_reason,'memory_warning');
    sample.ram_available_bytes=2**31 + 2**20;
    const held=await eventually(async()=>{
      const status=await worker.sample();
      return status.transfer_blocking_reason==='low_memory'&&status.storage_delivery?.error==='PAUSED'&&status;
    },'active transfer pauses when the actual buffer cannot fit',10000);
    assert.ok(held.storage_delivery.durable_bytes >= partial.storage_delivery.durable_bytes);
    sample.ram_available_bytes=2**31 + 32*2**20;
    sample.memory_pressure='normal';
    sample.vram_total_bytes=8*2**30;
    sample.vram_used_bytes=8*2**30-64*2**20;
    await worker.command({op:'pause',value:true});
    const paused=await worker.sample();
    assert.equal(paused.transfer_blocking_reason,'manual_pause');
    assert.equal(paused.storage_ready,false);
    await worker.command({op:'pause',value:false});
    const complete=await eventually(async()=>{
      const status=await worker.sample();
      return status.storage_delivery?.phase==='committed'&&status;
    },'physical volume admission resumes the verified prefix and commits',55000);
    assert.equal(complete.storage_delivery.artifact,artifact.artifact);
    assert.equal(complete.storage_delivery.durable_bytes,data.length);
    assert.ok(complete.storage_delivery.reused.length>=1);
    const requested=complete.storage_delivery.events.filter(event=>event.event==='requested');
    for(const entry of requested)assert.ok(!complete.storage_delivery.reused.includes(entry.index));
    const disk=complete.storage_delivery.events.find(event=>event.event==='disk_admission');
    assert.ok(disk.additional_bytes<data.length);
    assert.equal(complete.training_invocations,0);
    assert.equal(complete.python_pid,null);
    report.push({timing:'independent-gentle',sha256:artifact.artifact,
      bytes:data.length,manual_pause:paused.transfer_blocking_reason,unknown_game:unknown.transfer_blocking_reason,
      warm_reused:complete.storage_delivery.reused,volume:disk,worker_peak_rss_bytes:complete.worker_peak_rss_bytes,
      worker_cpu_us:complete.worker_cpu_us,optimizer_steps:complete.optimizer_steps,vram_free_on_resume_bytes:64*2**20,
      staged_events:complete.storage_delivery.events});
  } finally {
    await worker.stop();
  }
}

try {
  await run(coo, 'before-start');
  await run(coo, 'periodic');
  const paced=await lab(coordinator,path.join(directory,'paced-coordinator'),{identity:{...coordinatorIdentity(),
    loopback_rate_bps:2_000_000}});
  try{await independentStorage(paced);}finally{await paced.stop();}
  fs.writeFileSync(output, JSON.stringify({ status: 'PASS', cases: report }, null, 2) + '\n');
} finally {
  await coo.stop();
  assert.equal(path.dirname(fs.realpathSync(directory)), temporary);
  fs.rmSync(directory, { recursive: true, force: true });
}
