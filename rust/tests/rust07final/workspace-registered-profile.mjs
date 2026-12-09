import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { pairingString } from '../../../compute/worker/client.mjs';
import { newKeyPair } from '../../../compute/protocol/sign.mjs';
import { lab, eventually } from '../rust04/lab.mjs';

// A disposable loopback Coordinator with a real signed KC2 registration.
// The test provisions its own credential, so it does not exercise Electron
// approval or grandfathering an existing Chromium-encrypted key.
const [exe, assets, coordinatorExe, output] = process.argv.slice(2).map(item => path.resolve(item));
assert.ok(exe && assets && coordinatorExe && output);
if (process.platform !== 'win32') {
  throw Error('This harness provisions a disposable current-user DPAPI envelope');
}
const scope = await fs.mkdtemp(path.join(os.tmpdir(), 'kvalah-registered-profile-'));
const profile = path.join(scope, 'rust-storage');
const credentials = path.join(profile, 'credentials');
const workerIdentity = newKeyPair();
const device = 'dev-' + randomBytes(16).toString('hex');
const hash = data => createHash('sha256').update(data).digest('hex');
const evidence = {
  source:process.env.KVALAH_CANDIDATE_SHA ?? null,
  type:'Native HTTP with isolated loopback Coordinator',
  platform:process.platform,
  service_sha256:hash(await fs.readFile(exe)),
  coordinator_sha256:hash(await fs.readFile(coordinatorExe)),
  first_utc:new Date().toISOString(),
  status:'FAIL', checks:{}, transfer:{status:'NOT RUN'}
};
const active = new Set();
let coordinator, stage='fixture';

function frame(pipe) {
  const data = Buffer.from(JSON.stringify({device, public_key:workerIdentity.publicKey, pkcs8:workerIdentity.privateKey}));
  const size = Buffer.alloc(4);
  size.writeUInt32BE(data.length);
  pipe.write(size);
  pipe.write(data, () => data.fill(0));
}

function processFor(args, key = false) {
  const child = spawn(exe, args, {
    env:{...process.env,KVALAH_DESKTOP_PUBLIC:assets,KVALAH_NATIVE_COMPUTE_FIXTURE:''},
    stdio:['pipe','pipe','pipe'], windowsHide:true,
  });
  const exit = once(child, 'close');
  active.add(child);
  child.once('close', () => active.delete(child));
  child.stdin.on('error', () => {});
  if (key) frame(child.stdin);
  let stderr = '';
  child.stderr.setEncoding('utf8').on('data', data => {stderr = (stderr + data).slice(-4096);});
  return {child, exit, diagnostics:() => stderr};
}
async function deadline(task, label, timeout=16000) {
  return Promise.race([task, sleep(timeout, undefined, {ref:false}).then(() => assert.fail(label))]);
}
async function command(args, key=false) {
  const handles = processFor(args, key);
  handles.child.stdin.end();
  let output='';
  handles.child.stdout.setEncoding('utf8').on('data', data => {output += data;});
  const [code] = await deadline(handles.exit, 'Profile command deadline');
  return {code, output, error:handles.diagnostics()};
}
async function open(registered) {
  const args = registered === 'inspector' ? ['--local-workspace',path.join(scope,'inspect-profile')]
    : registered ? ['--registered-workspace',profile] : [profile,'--storage-http'];
  const launch = processFor(args, registered === false);
  const lines=createInterface({input:launch.child.stdout, crlfDelay:Infinity});
  const [line] = await deadline(Promise.race([
    once(lines, 'line'), launch.exit.then(() => assert.fail('Desktop exited: ' + launch.diagnostics()))
  ]), 'Desktop ready deadline');
  const ready = JSON.parse(line);
  assert.equal(ready.type,'ready');
  assert.equal(new URL(ready.origin).hostname,'127.0.0.1');
  return {
    ...launch,
    async request(route, data, status=200) {
      const result = await fetch(ready.origin + route, {
        method:data===undefined?'GET':'POST',
        headers:{'X-Local-Token':ready.token, Origin:ready.origin, 'Content-Type':'application/json'},
        body:data===undefined?undefined:JSON.stringify(data), signal:AbortSignal.timeout(15000)
      });
      const value=await result.json();
      assert.equal(result.status,status,JSON.stringify(value));
      return value;
    },
    async stop() {
      launch.child.stdin.end();
      const [code] = await deadline(launch.exit, 'Desktop writer did not close');
      assert.equal(code,0,launch.diagnostics());
    }
  };
}
const compute = (app, route, data, status) => app.request('/api/compute/v2/'+route,data,status);
const stateFile = path.join(profile,'compute-rust-desktop.json');
const identityFile = path.join(credentials,'identity.json');
const planArgs = ['--registered-profile-plan', profile, 'storage'];

try {
  await fs.mkdir(credentials,{recursive:true});
  await fs.mkdir(path.join(profile,'workspace'));
  await fs.writeFile(identityFile,JSON.stringify({
    version:1, device_id:device, public_key:workerIdentity.publicKey, sealed:true,
    private_key:'fixture-provisioned-in-memory',
  }));
  const originalIdentity = hash(await fs.readFile(identityFile));
  coordinator = await lab(coordinatorExe,path.join(scope,'coord'));
  const legacy = await open(false);
  await compute(legacy,'feature',{enabled:true});
  const invitation = await coordinator.command({op:'pair'});
  const paired = await compute(legacy,'link/pair',{pairing:pairingString({...coordinator,code:invitation.code})});
  assert.equal(paired.link.device_id,device);
  await coordinator.command({op:'approve',device});
  const consent = await compute(legacy,'consent/accept',{
    project_id:paired.link.project_id,text_revision:paired.consent.text.text_revision,
    compute:false,storage_delivery:true,prepare:false,
  });
  assert.equal(consent.roles.storage.consented,true);
  const profileBefore = hash(await fs.readFile(stateFile));
  const denied = await command(planArgs);
  assert.notEqual(denied.code,0);
  assert.match(denied.error,/PROFILE_WRITER_BUSY/);
  evidence.checks.writer_exclusion=true;
  const before = await eventually(async()=>{
    const result=await compute(legacy,'state');
    return result.worker?.last_heartbeat_at_ms && result;
  },'original signed heartbeat');
  await legacy.stop();

  stage='handoff';
  assert.equal((await command(['--registered-workspace',profile])).code,1);
  const checked=await command(planArgs);
  assert.equal(checked.code,0,checked.error);
  const plan=JSON.parse(checked.output);
  assert.equal(plan.device,device);
  assert.equal(plan.pin,paired.link.fingerprint);
  const approved=await command(['--prepare-registered-workspace',profile,'storage',plan.plan],true);
  assert.equal(approved.code,0,approved.error);
  assert.equal(approved.output,'');
  assert.equal(hash(await fs.readFile(identityFile)),originalIdentity);
  assert.equal(hash(await fs.readFile(stateFile)),profileBefore);
  evidence.checks.key_proof_and_unchanged_files=true;
  stage='explicit_key_verification';
  const inspect=await open('inspector');
  const planPath = '/api/workspace/profile-plan';
  const verifyPath = '/api/workspace/profile-verify';
  const selection={path:profile, source:'native_storage'};
  const assessment=await inspect.request(planPath,selection);
  assert.equal(assessment.handoff.record_present,true);
  assert.equal(assessment.handoff.binding_verified,true);
  assert.equal(assessment.handoff.credential_open_verified,null);
  assert.equal(assessment.handoff.service_open_ready,false);
  const localAssessment = await inspect.request(planPath, {path:path.join(scope,'inspect-profile'),source:'local_standalone'});
  assert.equal(localAssessment.kind,'local_standalone');
  const receiptFile=path.join(credentials,'workspace-owner-v1.json');
  const protectedReceipt=await fs.readFile(receiptFile);
  const replacement=JSON.parse(protectedReceipt);
  replacement.envelope=Buffer.from('damaged DPAPI envelope').toString('base64');
  await fs.writeFile(receiptFile,JSON.stringify(replacement));
  try {
    const stale=await inspect.request(verifyPath,{path:profile,verification:assessment.handoff.verification},409);
    assert.equal(stale.code,'PROFILE_APPROVAL_STALE');
    const changed=await inspect.request(planPath,selection);
    assert.equal(changed.handoff.binding_verified,true);
    assert.equal(changed.handoff.service_open_ready,false);
    const denied=await inspect.request(verifyPath,{path:profile,verification:changed.handoff.verification});
    assert.equal(denied.credential_open_verified,false);
    assert.equal(denied.service_open_ready,false);
    assert.equal(denied.error,'PROFILE_SYSTEM_KEY_UNAVAILABLE');
  } finally {
    await fs.writeFile(receiptFile,protectedReceipt);
  }
  const verified=await inspect.request(verifyPath,{path:profile,verification:assessment.handoff.verification});
  assert.equal(verified.credential_open_verified,true);
  assert.equal(verified.service_open_ready,true);
  await inspect.stop();
  evidence.checks.explicit_key_verification=true;
  const workspace=await open(true);
  const session=await workspace.request('/api/workspace/session');
  assert.equal(session.mode,'registered_storage');
  assert.equal(session.capabilities.enrollment,true);
  assert.equal(session.capabilities.storage_transfer,true);
  assert.equal(session.capabilities.training,false);
  const same=await eventually(async()=>{
    const result=await compute(workspace,'state');
    return result.worker?.last_heartbeat_at_ms > before.worker.last_heartbeat_at_ms && result;
  },'reopened signed heartbeat');
  assert.equal(same.link.device_id,device);
  assert.equal(same.link.fingerprint,paired.link.fingerprint);
  assert.deepEqual(same.consent.current,consent.consent.current);
  const view=await coordinator.command({op:'device',device});
  assert.equal(view.capabilities.storage_delivery_v1,true);
  evidence.checks.registration={
    device, pin:same.link.fingerprint, signed_heartbeat:same.worker.last_heartbeat_at_ms,
    original_heartbeat:before.worker.last_heartbeat_at_ms,
  };
  const duplicate=await command(['--registered-workspace',profile]);
  assert.match(duplicate.error,/active writer/);

  await compute(workspace,'pause',{});
  assert.equal((await compute(workspace,'state')).manual_pause,true);
  await compute(workspace,'resume',{});
  assert.equal((await compute(workspace,'state')).manual_pause,false);
  evidence.checks.pause_rearm=true;

  stage='data';
  let readiness=await compute(workspace,'state');
  // Leave the actual policy intact. A session with insufficient resources or
  // a conservative idle/game decision is evidence of a blocked data test.
  if (readiness.roles.storage.ready) {
    const file=path.join(scope,'synthetic-artifact');
    const data=Buffer.alloc(8<<20,0x71);
    await fs.writeFile(file,data);
    const asset=await coordinator.command({op:'storage_publish',file,chunk_bytes:256<<10});
    assert.equal(asset.artifact,hash(data));
    const started=performance.now();
    const assign=await coordinator.command({op:'storage_enqueue',device,artifact:asset.artifact,
      layout:asset.layout,window:{grant_ms:20000,lease_ms:35000,job_ms:150000}});
    await eventually(async()=>(await coordinator.command({op:'storage_status',id:assign.id})).state==='completed',
      'verified signed Storage commit',150000);
    evidence.transfer={status:'PASS',assignment:assign.id,bytes:data.length,sha256:asset.artifact,
      wall_ms:Math.round(performance.now()-started)};
  } else {
    evidence.transfer={status:'BLOCKED',reason:readiness.roles.storage.reason??readiness.governor?.decision?.reason};
  }

  stage='revoke_and_reopen_legacy';
  const oldControl=(await compute(workspace,'state')).control_binding;
  await compute(workspace,'consent/revoke',{expected_control:oldControl});
  assert.equal((await compute(workspace,'state')).consent.current,null);
  const staleControl=await workspace.request('/api/compute/v2/participation',{
    enabled:true,expected_control:oldControl
  },409);
  assert.equal(staleControl.error,'PROFILE_CONTROL_CHANGED');
  evidence.checks.stale_control_cannot_mutate_revoked_profile=true;
  const staleConsent=await compute(workspace,'consent/accept',{
    project_id:paired.link.project_id,text_revision:paired.consent.text.text_revision,
    compute:false,storage_delivery:true,prepare:false,
    expected_consent:consent.consent.current,
  },409);
  assert.equal(staleConsent.code,'PROFILE_CONSENT_CHANGED');
  assert.equal((await compute(workspace,'state')).consent.current,null);
  evidence.checks.old_consent_cannot_restore_revocation=true;
  await eventually(async()=>(await workspace.request('/api/chats/catalog')).history.state==='ready','registered chat catalogue');
  const chat = await workspace.request('/api/chats',{});
  await workspace.stop();
  const fallback=await open(false);
  await eventually(async()=>(await fallback.request('/api/chats/catalog')).history.state==='ready','legacy chat catalogue');
  assert.equal((await fallback.request('/api/chats/get?id='+chat.id)).id,chat.id);
  const current=await compute(fallback,'state');
  assert.equal(current.link.device_id,device);
  assert.equal(current.consent.current,null);
  assert.equal(current.worker,null);
  await fallback.stop();
  evidence.checks.revoke_and_history_rollback=true;
  evidence.status='PASS';
} catch(error) {
  evidence.stage=stage;
  evidence.error=error.message.replaceAll(scope,'<fixture>');
  throw error;
} finally {
  for (const child of active) child.kill();
  await coordinator?.stop().catch(error=>{evidence.cleanup_error=error.message;});
  evidence.last_utc=new Date().toISOString();
  await fs.writeFile(output,JSON.stringify(evidence,null,2)+'\n');
}
