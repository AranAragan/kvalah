import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {createInterface} from 'node:readline';
import {setTimeout as delay} from 'node:timers/promises';
import {createApi} from '../../../compute/coordinator/api.mjs';
import {createCoordinator} from '../../../compute/coordinator/coordinator.mjs';
import {makeCertificate} from '../../../compute/coordinator/tls.mjs';
import {DEFAULT_POLICY} from '../../../compute/governor/policy.mjs';
import {newKeyPair} from '../../../compute/protocol/sign.mjs';
import {createClient,pairingString} from '../../../compute/worker/client.mjs';
import {pairWithCoordinator} from '../../../compute/worker/pair.mjs';
import {lab,keys} from '../rust04/lab.mjs';

const [exe, assets, coordinatorExe, output]=process.argv.slice(2).map(p=>path.resolve(p));
assert.ok(exe&&assets&&coordinatorExe&&output&&process.platform==='win32');
const scratch=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-node-compute-handoff-'));
const tally={status:'FAIL',source:process.env.KVALAH_CANDIDATE_SHA,checks:{},platform:process.platform,
  service_sha256:createHash('sha256').update(await fs.readFile(exe)).digest('hex'),
  old_key_scope:'synthetic legacy safeStorage frame; actual DPAPI in the new service'};
const children=new Set();
let nodeCoord, nodeApi, rustCoord;
const sha=bytes=>createHash('sha256').update(bytes).digest('hex');

function processFor(args,identity){
  const child=spawn(exe,args,{
    env:{...process.env,KVALAH_DESKTOP_PUBLIC:assets},stdio:['pipe','pipe','pipe'],windowsHide:true
  });
  const closed=once(child,'close');
  children.add(child);
  child.once('close',()=>children.delete(child));
  child.stdin.on('error',()=>{});
  if(identity){
    const framed=Buffer.from(JSON.stringify({device:identity.device_id,public_key:identity.public_key,pkcs8:identity.private_key}));
    const length=Buffer.alloc(4);
    length.writeUInt32BE(framed.length);
    child.stdin.write(length);
    child.stdin.write(framed,()=>framed.fill(0));
  }
  let error='';
  child.stderr.setEncoding('utf8').on('data',data=>{error=(error+data).slice(-4096);});
  return {child,closed,error:()=>error};
}

async function command(args,identity){
  const task=processFor(args,identity);
  task.child.stdin.end();
  let output='';
  task.child.stdout.setEncoding('utf8').on('data',data=>{output+=data;});
  const [code]=await Promise.race([task.closed,delay(35000,undefined,{ref:false}).then(()=>assert.fail('profile command timeout'))]);
  return {code,error:task.error(),output};
}

async function seed(tag,pairing,approve){
  const host=path.join(scratch,tag);
  const compute=path.join(host,'data','compute-v2');
  const box=path.join(compute,'identity');
  await fs.mkdir(box,{recursive:true});
  await fs.mkdir(path.join(compute,'governor'));
  const keys=newKeyPair();
  const identity={device_id:'dev-'+sha(Buffer.from('node-compute-migration-'+tag)).slice(0,32),public_key:keys.publicKey,private_key:keys.privateKey};
  const link=await pairWithCoordinator({pairing,identity,alias:'Disposable '+tag});
  await approve(identity.device_id);
  const auth=createClient({endpoint:link.endpoint,fingerprint:link.fingerprint,identity});
  try{
    await auth.syncTime();
    link.device_state=(await auth.get('/v2/devices/state')).state;
    assert.equal(link.device_state,'active');
  }finally{auth.close();}
  const now=Date.now();
  const current=new Date(now).toISOString().slice(0,10);
  const sourceState={schema:1,participation:true,manual_pause:true,link,policy:{
    ...DEFAULT_POLICY,revision:7,idle_minutes:9,daily_traffic_mb:64
  },consents:[{project_id:link.project_id,endpoint:link.endpoint,fingerprint:link.fingerprint,
      text_revision:'kc2-consent-2026-11-1',accepted_at:now,scopes:{remote_coordinator:false,automatic_setup:false}}]};
  await fs.writeFile(path.join(compute,'state.json'),JSON.stringify(sourceState));
  await fs.writeFile(path.join(box,'identity.json'),JSON.stringify({version:1,sealed:true,
    device_id:identity.device_id,public_key:identity.public_key,private_key:'sealed-by-legacy-fixture'}));
  await fs.writeFile(path.join(compute,'governor','budget.json'),JSON.stringify({
    version:1,max_day:current,days:{[current]:{wall_ms:66000.2,cpu_ms:14000.4,gpu_ms:22000.6,bytes:333333}}
  }));
  return {host,compute,identity,link,state:sourceState,file:path.join(compute,'state.json')};
}

async function verifyRuntime(fixture){
  const store=path.join(fixture.host,'rust-storage');
  const launch=processFor(['--registered-workspace',store]);
  const lines=createInterface({input:launch.child.stdout,crlfDelay:Infinity});
  const [line]=await Promise.race([once(lines,'line'),launch.closed.then(()=>assert.fail(launch.error())),
    delay(15000,undefined,{ref:false}).then(()=>assert.fail('registered runtime did not start'))]);
  const ready=JSON.parse(line);
  const invite=JSON.parse(await fs.readFile(path.join(store,'node-compute-origin-v1.json')));
  try{
    const fetchState=async()=>{
      const reply=await fetch(ready.origin+'/api/compute/v2/state',{headers:{'X-Local-Token':ready.token,Origin:ready.origin}});
      assert.equal(reply.status,200);
      return reply.json();
    };
    const state=await fetchState();
    assert.equal(state.link.device_id,fixture.identity.device_id);
    assert.equal(state.manual_pause,true);
    assert.equal(state.roles.storage.consented,false);
    assert.equal(state.roles.evaluation.consented,false);
    assert.equal(state.consent.current,null);
    assert.equal(invite.node_state_sha256,sha(await fs.readFile(fixture.file)));
    assert.equal(invite.coordinator_boundary.record.key_digest,sha(Buffer.from(fixture.identity.public_key,'base64')));
    assert.equal(invite.coordinator_boundary.record.device,fixture.identity.device_id);
    assert.equal(invite.coordinator_boundary.record.project,fixture.link.project_id);
    assert.equal(invite.consent_history_records,1);
    const worker=path.join(store,'compute-rust-worker');
    const page=JSON.parse(await fs.readFile(path.join(worker,'worker-enrollment.json')));
    assert.equal(page.coordinator_key,fixture.link.coordinator_key);
    assert.equal(page.pin,fixture.link.fingerprint.replaceAll(':','').toLowerCase());
    const ledger=JSON.parse(await fs.readFile(path.join(worker,'worker-ledger.json')));
    assert.equal(ledger.bytes,333333);
    assert.equal(ledger.wall_ms,66001);
    assert.equal(ledger.cpu_ms,14001);
    assert.equal(ledger.gpu_ms,22001);
    const prefs=JSON.parse(await fs.readFile(path.join(store,'compute-rust-desktop.json')));
    assert.equal(prefs.policy.idle_minutes,9);
    assert.equal(prefs.policy.daily_traffic_mb,64);
    assert.equal(prefs.policy.revision,7);
    tally.checks[fixture.identity.device_id]={same_device:true,pinned:true,paused:true,daily_usage_preserved:true,new_scopes_require_consent:true};
  }finally{
    launch.child.stdin.end();
    const [exit]=await launch.closed;
    assert.equal(exit,0,launch.error());
  }
}

async function handoff(fixture, negative){
  const old=sha(await fs.readFile(fixture.file));
  const planned=await command(['--node-compute-profile-plan',fixture.host]);
  assert.equal(planned.code,0,planned.error);
  const preview=JSON.parse(planned.output);
  const plan=preview.plan;
  assert.equal(preview.phase,'ready_for_bridge');
  assert.equal(preview.device,fixture.identity.device_id);
  assert.equal(preview.endpoint,fixture.link.endpoint);
  assert.equal(preview.project,fixture.link.project_id);
  assert.equal(preview.pin,fixture.link.fingerprint.replaceAll(':','').toLowerCase());
  assert.equal(preview.policy.daily_traffic_mb,64);
  assert.equal(preview.recorded_usage.usage.bytes,333333);
  assert.equal(preview.paused,true);
  assert.equal(preview.native_storage_requires_consent,true);
  assert.equal(preview.target_path,null);
  const args=['--import-node-compute-profile',fixture.host,plan];
  if(negative){
    const unknown=await command(args,{...fixture.identity,private_key:newKeyPair().privateKey});
    assert.notEqual(unknown.code,0);
    const marker=path.join(fixture.compute,'.kvalah-node-'+process.pid+'-0011223344556677.writer');
    await fs.writeFile(marker,'kvalah-node-writer/1\n');
    const live=await command(args,fixture.identity);
    assert.notEqual(live.code,0);
    assert.match(live.error,/SOURCE_REQUIRES_QUIESCENCE/);
    const blockedPlan=await command(['--node-compute-profile-plan',fixture.host]);
    assert.notEqual(blockedPlan.code,0);
    assert.match(blockedPlan.error,/SOURCE_REQUIRES_QUIESCENCE/);
    await fs.unlink(marker);
    const original=await fs.readFile(fixture.file);
    try {
      const wrongPin=JSON.parse(original);
      wrongPin.link.fingerprint='0'.repeat(64);
      await fs.writeFile(fixture.file,JSON.stringify(wrongPin));
      const proposed=await command(['--node-compute-profile-plan',fixture.host]);
      assert.equal(proposed.code,0,proposed.error);
      const refused=await command(['--import-node-compute-profile',fixture.host,
        JSON.parse(proposed.output).plan],fixture.identity);
      assert.notEqual(refused.code,0);
      await assert.rejects(fs.stat(path.join(fixture.compute,'.kvalah-node-workspace-fence.json')),{code:'ENOENT'});
    } finally { await fs.writeFile(fixture.file,original); }
    const entries=path.join(fixture.compute,'worker','outbox','a'.repeat(64));
    await fs.mkdir(entries,{recursive:true});
    const rec={key:'a'.repeat(64),payload_sha256:'b'.repeat(64),state:'awaiting_ack'};
    await fs.writeFile(path.join(entries,'meta.json'),JSON.stringify(rec));
    const unresolved=await command(args,fixture.identity);
    assert.notEqual(unresolved.code,0);
    assert.match(unresolved.error,/NODE_PROFILE_OUTBOX_PENDING/);
    await fs.unlink(path.join(entries,'meta.json')); await fs.rmdir(entries);
    const stale=await command(['--import-node-compute-profile',fixture.host,'0'.repeat(64)],fixture.identity);
    assert.notEqual(stale.code,0);
    await assert.rejects(fs.stat(path.join(fixture.compute,'.kvalah-node-workspace-fence.json')),{code:'ENOENT'});
    tally.checks.negative={wrong_key:true,live_writer:true,pending_outbox:true,stale_plan:true,wrong_pin:true};
  }
  const done=await command(args,fixture.identity);
  assert.equal(done.code,0,done.error);
  assert.equal(done.output,'');
  const imported=await command(['--node-compute-profile-plan',fixture.host]);
  assert.equal(imported.code,0,imported.error);
  const assembled=JSON.parse(imported.output);
  assert.equal(assembled.plan,plan);
  assert.equal(assembled.phase,'published');
  assert.equal(path.resolve(assembled.target_path),path.join(fixture.host,'rust-storage'));
  const second=await command(args,fixture.identity);
  assert.equal(second.code,0,second.error);
  assert.equal(sha(await fs.readFile(fixture.file)),old);
  await verifyRuntime(fixture);
  if(negative){
    const reverted=await command(['--rollback-node-compute-profile',fixture.host,plan],fixture.identity);
    assert.equal(reverted.code,0,reverted.error);
    await assert.rejects(fs.stat(path.join(fixture.compute,'.kvalah-node-workspace-fence.json')),{code:'ENOENT'});
    await assert.rejects(fs.stat(path.join(fixture.host,'rust-storage')),{code:'ENOENT'});
    const restored=(await fs.readdir(fixture.host)).find(item=>item.startsWith('.kvalah-node-workspace-rollback-'));
    assert.ok(restored);
    assert.equal(JSON.parse(await fs.readFile(path.join(fixture.host,restored,'node-compute-origin-v1.json'))).plan,plan);
    assert.equal(sha(await fs.readFile(fixture.file)),old);
    tally.checks.quiescent_rollback=true;
  }
}

try{
  rustCoord=await lab(coordinatorExe,path.join(scratch,'rust-authority'),{identity:keys()});
  const invitation=await rustCoord.command({op:'pair'});
  const rust=await seed('rust',pairingString({...rustCoord,code:invitation.code}),
    device=>rustCoord.command({op:'approve',device}));
  await handoff(rust,true);
  nodeCoord=createCoordinator({dir:path.join(scratch,'node-authority')});
  const cert=makeCertificate({days:2});
  nodeApi=createApi(nodeCoord,cert);
  nodeApi.listen(0,'127.0.0.1');
  await once(nodeApi,'listening');
  const code=nodeCoord.createPairing().code;
  const fp=(new (await import('node:crypto')).X509Certificate(cert.cert)).fingerprint256;
  const node=await seed('node',pairingString({endpoint:'https://127.0.0.1:'+nodeApi.address().port,fingerprint:fp,code}),
    device=>nodeCoord.approveDevice(device));
  const planned=await command(['--node-compute-profile-plan',node.host]);
  assert.equal(planned.code,0,planned.error);
  const plan=JSON.parse(planned.output).plan;
  nodeCoord.db.prepare(`INSERT INTO tasks(task_id,lease_id,attempt,assignment_id,device_id,state,leased_at,lease_expires_at,manifest)
    VALUES('fixture-task','fixture-lease',1,'fixture-assignment',?,'leased',?,?, '{}')`).run(node.identity.device_id,Date.now(),Date.now()+10000);
  const active=await command(['--import-node-compute-profile',node.host,plan],node.identity);
  assert.notEqual(active.code,0);
  assert.match(active.error,/PROFILE_BOUNDARY_BUSY/);
  await assert.rejects(fs.stat(path.join(node.compute,'.kvalah-node-workspace-fence.json')),{code:'ENOENT'});
  nodeCoord.db.prepare("UPDATE tasks SET state='cancelled' WHERE task_id='fixture-task'").run();
  tally.checks.authority_busy=true;
  await handoff(node,false);
  tally.status='PASS';
} catch(error) {
  tally.error=error.message.replaceAll(scratch,'<fixture>');
  tally.test_line=error.stack?.match(/node-compute-profile\.mjs:(\d+):/)?.[1]??null;
  process.exitCode=1;
} finally {
  for(const child of children)child.kill();
  if(nodeApi)await new Promise(resolve=>nodeApi.close(resolve));
  nodeCoord?.db.close();
  await rustCoord?.stop();
  await fs.writeFile(output,JSON.stringify(tally,null,2)+'\n');
}
