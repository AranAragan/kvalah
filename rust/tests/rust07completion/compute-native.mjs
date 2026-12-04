import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import {createHash} from 'node:crypto';
import {tempDir} from '../../../test/helpers.mjs';
import {createClient} from '../../../compute/worker/client.mjs';
import {createIdentity,fileSecretBox} from '../../../compute/worker/identity.mjs';
import {pairWithCoordinator} from '../../../compute/worker/pair.mjs';
import {createCoordinator} from '../../../compute/coordinator/coordinator.mjs';
import {buildDataset,parseJSONL} from '../../../compute/datasets/engine.mjs';
import {canonicalJSON} from '../../../compute/protocol/hash.mjs';
import {FIXTURE,jsTokenizer} from '../../../test/compute-helpers.mjs';
import {eventually,keys} from '../rust04/lab.mjs';
import {testIdentity} from '../rust05/worker-lab.mjs';
import {startNative} from './http-client.mjs';

const [executable,output,pythonExecutable=process.env.KVALAH_RUST02_PYTHON||process.env.KVALAH_COMPUTE_PYTHON]=process.argv.slice(2);
assert.ok(pythonExecutable,'Provide the laboratory Python Sidecar interpreter');
// Preserve the virtual environment entry point when Python is a symlink.
const python=path.resolve(pythonExecutable);
assert.ok((await fs.stat(python)).isFile());
const root=await tempDir('kvalah-native-compute-');
const data=path.join(root,'data');
const workspace=path.join(root,'workspace');
const fixtureFile=path.join(data,'compute-rust-fixture.json');
const legacy=path.join(data,'compute-v2','controller.json');
const allow={KVALAH_NATIVE_COMPUTE_FIXTURE:'1'};
const versionRoute='/api/compute/v2/';
const evidence={runtime:'Rust',platform:process.platform,arch:process.arch,transport:'KC2 pinned TLS on IPv4 loopback'};
let app,peer;

try{
  await fs.mkdir(data);await fs.mkdir(workspace);
  await fs.mkdir(path.dirname(legacy));
  const previous='{"version":"legacy-fixture","participation":false}\n';
  await fs.writeFile(legacy,previous);
  const fixture=keys();
  const workerFixture=testIdentity();
  const workerConfig={device:workerFixture.device,signer:workerFixture.pkcs8,python};
  const content=JSON.stringify({format:'kvalah-desktop-cpu-fixture/1',...fixture,worker:workerConfig});
  await fs.writeFile(fixtureFile,content,{mode:0o600,flag:'wx'});
  app=await startNative(executable,{data,env:{KVALAH_NATIVE_COMPUTE_FIXTURE:'0'}});
  assert.equal((await app.api(versionRoute+'state')).body.feature_enabled,false);
  const missing=await app.api(versionRoute+'feature',{enabled:true});
  assert.equal(missing.status,503);
  assert.equal(missing.body.code,'UNAVAILABLE');
  assert.equal((await app.api('/api/compute')).body.connected,false);
  await assert.rejects(fs.stat(path.join(data,'compute-rust-lab')),{code:'ENOENT'});
  await app.stop();
  app=null;

  app=await startNative(executable,{data,env:allow});
  const disabled=await app.api(versionRoute+'lab/start',{port:0});
  assert.equal(disabled.body.code,'DISABLED');
  assert.equal((await app.api(versionRoute+'feature',{enabled:true})).body.feature_enabled,true);
  assert.equal((await app.api(versionRoute+'lab/start',{port:0,bind_ip:'0.0.0.0'})).status,403);
  const start=await app.api(versionRoute+'lab/start',{port:0,bind_ip:'127.0.0.1'});
  assert.equal(start.status,200,JSON.stringify(start.body));
  const state=start.body;
  assert.equal(state.lab.info.running,true);
  assert.equal(state.lab.info.project_id,fixture.project);
  assert.equal(state.lab.info.fingerprint.replaceAll(':','').toLowerCase(),createHash('sha256').update(Buffer.from(fixture.cert,'base64')).digest('hex'));
  assert.equal(state.governor.decision.run,false);
  assert.equal(state.worker,null);
  const first=await app.api(versionRoute+'policy',{revision:0,policy:{gpu_target_pct:20}});
  assert.equal(first.status,200,JSON.stringify(first.body));
  assert.equal(first.body.policy.gpu_target_pct,20);
  assert.equal(first.body.policy.revision,1);
  const stale=await app.api(versionRoute+'policy',{revision:0,policy:{gpu_target_pct:25}});
  assert.equal(stale.body.code,'STALE');
  assert.equal((await app.api(versionRoute+'policy',{revision:1,policy:{gpu_target_pct:100}})).status,422);
  const preset=await app.api(versionRoute+'policy/preset',{id:'balanced',revision:1});
  assert.equal(preset.status,200,JSON.stringify(preset.body));
  assert.equal(preset.body.policy.gpu_target_pct,25);
  assert.equal(preset.body.policy.cpu_target_pct,25);

  const invite=await app.api(versionRoute+'lab/pairing',{alias:'Laboratory fixture'});
  assert.equal(invite.status,200,JSON.stringify(invite.body));
  const identity=await createIdentity(path.join(root,'synthetic-worker'),fileSecretBox);
  const link=await pairWithCoordinator({pairing:invite.body.pairing,identity,alias:'Laboratory fixture'});
  assert.equal(link.device_state,'pending');
  const approved=await app.api(versionRoute+'lab/approve',{id:identity.device_id});
  assert.equal(approved.status,200,JSON.stringify(approved.body));
  peer=createClient({endpoint:state.lab.info.endpoint,fingerprint:state.lab.info.fingerprint,identity,timeoutMs:5000});
  await peer.syncTime();
  assert.equal(peer.protocolVersion,'2.0');
  assert.equal((await peer.get('/v2/health/ready',{signed:false})).ready,true);
  const session=await peer.post('/v2/devices/session',{});
  assert.equal(session.state,'active');
  assert.ok(session.session_id);
  const catalog=await app.api(versionRoute+'lab/catalog');
  assert.equal(catalog.body.devices[0].state,'active');
  assert.equal(catalog.body.devices[0].online,true);
  assert.equal(catalog.body.devices[0].public_key,undefined);
  assert.equal(catalog.body.devices[0].session_id,undefined);
  const rename=await app.api(versionRoute+'lab/rename',{id:identity.device_id,alias:'<Lab> Ｗorker'});
  assert.deepEqual(rename,{status:200,body:{ok:true}});
  const badAlias=await app.api(versionRoute+'lab/rename',{id:identity.device_id,alias:'<>'});
  assert.equal(badAlias.body.code,'INVALID_SCHEMA');
  assert.equal((await app.api(versionRoute+'lab/catalog')).body.devices[0].alias,'Lab Worker');
  const oracle=createCoordinator({dir:path.join(root,'node-rename-reference')});
  try {
    oracle.db.prepare("INSERT INTO devices(id,public_key,alias,state,created_at) VALUES(?,?,?,'active',?)")
      .run(identity.device_id,identity.public_key,'Laboratory fixture',1000);
    assert.deepEqual(rename.body,oracle.renameDevice(identity.device_id,'<Lab> Ｗorker'));
    assert.equal(oracle.listDevices()[0].alias,'Lab Worker');
    assert.throws(()=>oracle.renameDevice(identity.device_id,'<>'),{code:'INVALID_SCHEMA'});
  } finally { oracle.close(); }
  const events=await app.api(versionRoute+'lab/events',{tail:true});
  assert.ok(events.body.some(row=>row.code==='pairing.created'));
  assert.equal(JSON.stringify(events.body).includes(invite.body.code),false);
  assert.equal(JSON.stringify(state).includes(fixture.signer),false);
  assert.equal(JSON.stringify(state).includes(fixture.key),false);
  const joined=await app.api(versionRoute+'lab/join-self',{});
  assert.equal(joined.status,200,JSON.stringify(joined.body));
  assert.equal(joined.body.worker.device_id,workerConfig.device);
  assert.equal(joined.body.worker.mode,'shadow');
  assert.notEqual(joined.body.worker.registration,'active');
  assert.equal((await app.api(versionRoute+'lab/approve',{id:workerConfig.device})).status,200);
  const observeWorker=()=>eventually(async()=>{
    const {body}=await app.api(versionRoute+'state');
    return body.worker?.connected&&body.worker.runtime_ready?body.worker:null;
  },'embedded Rust Worker did not complete the mock Sidecar probe and signed heartbeat',44000);
  const worker=await observeWorker();
  assert.equal(worker.registration,'active');
  assert.equal(worker.ready,false);
  assert.equal(worker.python_backend,'mock');
  assert.equal(worker.training_invocations,0);
  assert.equal(worker.optimizer_steps,0);
  assert.equal(JSON.stringify(worker).includes(workerConfig.signer),false);
  const rows=parseJSONL(await fs.readFile(FIXTURE,'utf8')).rows;
  const {manifest}=await buildDataset({rows,datasetId:'native-desktop-smoke',revision:'1',
    profileId:'tiny-test-ffa-r4',maxLength:256,tokenizer:jsTokenizer});
  const bytes=Buffer.from(canonicalJSON(manifest));
  const artifact=await app.api(versionRoute+'lab/import-artifact',{kind:'dataset',content:bytes.toString('base64')});
  assert.equal(artifact.status,200,JSON.stringify(artifact.body));
  assert.equal(artifact.body.sha256,createHash('sha256').update(bytes).digest('hex'));
  assert.equal((await app.api(versionRoute+'lab/catalog')).body.datasets[0].id,'native-desktop-smoke@1');

  const enabled=await app.api(versionRoute+'fusion-feature',{enabled:true});
  assert.equal(enabled.status,200,JSON.stringify(enabled.body));
  assert.equal((await app.api('/api/compute/fusion/evaluation-runs')).body.runs.length,0);
  assert.equal((await app.api('/api/compute/fusion/state')).body.experts.length,0);
  const unsupported=await app.api('/api/compute/fusion/generate',{});
  assert.equal(unsupported.status,422);
  assert.equal(unsupported.body.code,'RUNTIME_REQUIRED');
  const participation=await app.api(versionRoute+'participation',{enabled:true});
  assert.equal(participation.status,422);
  assert.equal(participation.body.code,'SETUP_REQUIRED');
  assert.equal((await app.api(versionRoute+'state')).body.participation,false);
  peer.close();peer=null;
  const stopped=await app.api(versionRoute+'lab/stop',{});
  assert.equal(stopped.status,200,JSON.stringify(stopped.body));
  assert.equal(stopped.body.lab,null);
  const stalePeer=createClient({endpoint:state.lab.info.endpoint,fingerprint:state.lab.info.fingerprint,timeoutMs:500});
  try{await assert.rejects(stalePeer.syncTime());}finally{stalePeer.close();}
  await app.stop();app=null;

  app=await startNative(executable,{data,env:allow});
  const reopened=(await app.api(versionRoute+'state')).body;
  assert.equal(reopened.lab,null);
  assert.equal(reopened.policy.revision,2);
  await fs.writeFile(fixtureFile,JSON.stringify({format:'kvalah-desktop-cpu-fixture/1',...keys(),worker:workerConfig}));
  const incompatible=await app.api(versionRoute+'lab/start',{port:0});
  assert.equal(incompatible.status,401);
  assert.equal(incompatible.body.code,'BAD_SIGNATURE');
  await fs.writeFile(fixtureFile,content);
  const resumed=await app.api(versionRoute+'lab/start',{port:state.lab.info.port});
  assert.equal(resumed.status,200,JSON.stringify(resumed.body));
  assert.equal(resumed.body.lab.info.fingerprint,state.lab.info.fingerprint);
  assert.equal(resumed.body.lab.datasets[0].manifest_hash,artifact.body.sha256);
  assert.equal(resumed.body.lab.devices.find(device=>device.id===identity.device_id).state,'active');
  assert.equal(resumed.body.lab.devices.find(device=>device.id===identity.device_id).alias,'Lab Worker');
  assert.equal(resumed.body.worker,null);
  assert.equal((await app.api(versionRoute+'lab/join-self',{})).status,200);
  const reopenedWorker=await observeWorker();
  assert.equal(reopenedWorker.device_id,workerConfig.device);
  assert.equal(reopenedWorker.registration,'active');
  assert.equal(reopenedWorker.training_invocations,0);
  assert.equal(resumed.body.lab.experiments.length,0);
  assert.equal((await app.api(versionRoute+'feature',{enabled:false})).body.feature_enabled,false);
  assert.equal((await app.api(versionRoute+'state')).body.feature_enabled,false);
  assert.equal(await fs.readFile(fixtureFile,'utf8'),content);
  assert.equal(await fs.readFile(legacy,'utf8'),previous);
  Object.assign(evidence,{status:'PASS',native_process:true,fixture_gate:true,loopback_boundary:true,pin_verified:true,
    binary_sha256:createHash('sha256').update(await fs.readFile(executable)).digest('hex'),
    signed_session:true,device_lifecycle:true,device_rename:{normalized:true,invalid_refused:true,retained_after_restart:true,matches_node:true},
    policy_revision:true,coordinator_reopened:true,rejected_changed_identity:true,
    rust_worker:{signed_enrollment:true,native_mock_sidecar_probe:true,heartbeat:true,registration_reopened:true,
      admission_enabled:false,training_invocations:0},
    legacy_profile_unchanged:true,no_autostart:true,
    protected_output:true,imported_synthetic_dataset:true,artifact_sha256:artifact.body.sha256,physical_worker:false,started_jobs:0,inference:'NOT RUN',offload:'pending',
    known_pending:['this fixture does not opt into participation','legacy experiment and model configuration','Fusion generation']});
  await fs.writeFile(output,JSON.stringify(evidence,null,2)+'\n');
  console.log('PASS native Compute Desktop and pinned KC2 Coordinator without physical work');
}finally{
  peer?.close();
  await app?.stop();
  await fs.rm(root,{recursive:true,force:true,maxRetries:5});
}
