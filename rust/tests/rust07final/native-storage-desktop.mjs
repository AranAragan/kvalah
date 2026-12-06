import assert from 'node:assert/strict';
import { createHash, createPrivateKey } from 'node:crypto';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { launch, until } from '../../../scripts/compute-desktop-review.mjs';
import { pairingString } from '../../../compute/worker/client.mjs';
import { lab } from '../rust04/lab.mjs';

const [executable, coordinatorBinary, report] = process.argv.slice(2).map(value => path.resolve(value));
assert.ok(executable && coordinatorBinary && report);

const root = await fs.mkdtemp(path.join(os.tmpdir(), 'kvalah-native-storage-'));
const desktop = path.join(root, 'desktop');
const identityFile = path.join(desktop, 'rust-storage', 'credentials', 'identity.json');
const sha256 = bytes => createHash('sha256').update(bytes).digest('hex');
let app, coordinator;

async function open() {
  app = await launch(executable, { args:['--rust-storage'], env:{ KVALAH_TEST_ROOT:desktop } });
  await until(() => app.evaluate('Boolean(window.kvalahDesktop && window.kvCompute)'), 'packaged Desktop UI');
}

async function request(route, body, expected = 200) {
  const response = await app.evaluate(`(async()=>{
    const input = ${JSON.stringify(body ?? null)};
    const options = {headers:{'X-Local-Token':await window.kvalahDesktop.getToken()}};
    if(input !== null){
      options.method='POST';
      options.headers['Content-Type']='application/json';
      options.body=JSON.stringify(input);
    }
    const response=await fetch(${JSON.stringify(route)}, options);
    return {status:response.status,body:await response.json()};
  })()`);
  assert.equal(response.status, expected, JSON.stringify(response.body));
  return response.body;
}

const compute = (route, body, expected) => request('/api/compute/v2/' + route, body, expected);

async function close() {
  const { pid } = await request('/api/runtime/ownership');
  await app.evaluate('window.kvalahDesktop.quit()');
  await until(() => {
    try { process.kill(pid, 0); return false; }
    catch (error) { return error.code === 'ESRCH'; }
  }, 'Native Storage process is quiescent');
  app.quit();
  app = null;
}

async function enqueue(device, name) {
  const file = path.join(root, name);
  const bytes = Buffer.alloc(64 * 1024, name.length);
  await fs.writeFile(file, bytes);
  const asset = await coordinator.command({ op:'storage_publish', file, chunk_bytes:256 * 1024 });
  assert.equal(asset.artifact, sha256(bytes));
  const task = await coordinator.command({ op:'storage_enqueue', device, artifact:asset.artifact,
    layout:asset.layout, window:{ grant_ms:13000, lease_ms:22000, job_ms:60000 } });
  return { id:task.id, bytes:bytes.length, sha256:asset.artifact };
}

function committed(task) {
  return until(async () => (await coordinator.command({ op:'storage_status', id:task.id })).state === 'completed',
    'signed Storage commit');
}

try {
  coordinator = await lab(coordinatorBinary, path.join(root, 'coord'));
  await open();
  assert.equal((await compute('state')).capabilities.storage_only, true);
  await compute('feature', { enabled:true });
  const invitation = await coordinator.command({ op:'pair' });
  const paired = await compute('link/pair', { pairing:pairingString({ ...coordinator, code:invitation.code }) });
  const device = paired.link.device_id;
  const keyFile = await fs.readFile(identityFile);
  const encrypted = JSON.parse(keyFile);
  assert.equal(encrypted.sealed, true);
  assert.equal(encrypted.device_id, device);
  assert.throws(() => createPrivateKey({ key:Buffer.from(encrypted.private_key, 'base64'), format:'der', type:'pkcs8' }));
  assert.equal(paired.test_mode, false);
  assert.equal(paired.consent.current, null);
  await coordinator.command({ op:'approve', device });
  const setup = await compute('consent/accept', {
    project_id:paired.link.project_id, text_revision:paired.consent.text.text_revision,
    compute:false, storage_delivery:true, prepare:false,
  });
  // Interactive use and unknown game status may pause Storage under Gentle.
  // Set explicit lab preferences, preserving the RAM reserve and traffic quota.
  const policy = await compute('policy', { revision:setup.policy.revision, policy:{
    profile:'custom', only_idle:false, pause_on_games:false,
  } });
  assert.equal(policy.policy.min_free_ram_gib, setup.policy.min_free_ram_gib);
  assert.equal(policy.policy.daily_traffic_mb, setup.policy.daily_traffic_mb);
  const before = await until(async () => {
    const state = await compute('state');
    return state.worker?.transfer_ready && !state.worker.transfer_blocking_reason && state;
  }, 'enabled Storage Worker with real platform telemetry');
  assert.equal(before.worker.compute_ready, false);
  assert.equal(before.worker.runtime_ready, false);
  assert.equal(before.runtime, null);
  assert.equal(before.model, null);
  const first = await enqueue(device, 'first');
  await committed(first);
  const observation = await coordinator.command({ op:'device', device });
  assert.equal(observation.capabilities.storage_delivery_v1, true);
  assert.equal(observation.capabilities.preflight_ok, false);
  assert.ok(observation.metrics.ram_available_bytes > 0);
  await close();

  await open();
  const restored = await until(async () => {
    const state = await compute('state');
    return state.worker?.transfer_ready && !state.worker.transfer_blocking_reason && state;
  }, 'saved Native Storage registration is active after reopen');
  assert.equal(restored.link.device_id, device);
  assert.deepEqual(await fs.readFile(identityFile), keyFile);
  assert.deepEqual(restored.consent.current, before.consent.current);
  assert.equal(restored.policy.revision, before.policy.revision);
  const rejoined = await coordinator.command({ op:'device', device });
  assert.ok(rejoined.metrics.traffic_remaining < 1024 * 1_000_000);
  await compute('pause',{});
  const second = await enqueue(device, 'resume');
  assert.equal((await coordinator.command({ op:'storage_status', id:second.id })).state, 'pending');
  await compute('resume',{});
  await committed(second);
  await compute('consent/revoke',{});
  assert.equal((await compute('state')).consent.current, null);
  assert.equal((await compute('state')).worker.transfer_ready, false);
  const noFixture = await fs.readdir(path.join(desktop, 'rust-storage'));
  assert.ok(!noFixture.includes('compute-rust-fixture.json'));
  await close();

  await fs.writeFile(report, JSON.stringify({
    status:'PASS', source:process.env.KVALAH_CANDIDATE_SHA??null, platform:process.platform,
    packaged:true, launcher:'--rust-storage', os_sealed:true, runtime_without_python:true,
    compute_ready:false, original_identity_persisted:true, original_consent_persisted:true,
    fresh_ram_bytes:observation.metrics.ram_available_bytes,
    traffic_remaining_after_reopen:rejoined.metrics.traffic_remaining,
    pause_and_resume:true, revoke:true, transfers:[first,second],
  }, null, 2) + '\n');
} finally {
  app?.quit();
  await coordinator?.stop();
  await fs.rm(root,{ recursive:true, force:true });
}
