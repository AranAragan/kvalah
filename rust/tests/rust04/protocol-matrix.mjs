import assert from 'node:assert/strict';
import fs from 'node:fs';
import https from 'node:https';
import os from 'node:os';
import path from 'node:path';
import {setTimeout as sleep} from 'node:timers/promises';
import {createCoordinator} from '../../../compute/coordinator/coordinator.mjs';
import {buildDataset,parseJSONL} from '../../../compute/datasets/engine.mjs';
import {canonicalJSON,hashJSON,sha256} from '../../../compute/protocol/hash.mjs';
import {requestPayload,signBytes,nonce} from '../../../compute/protocol/sign.mjs';
import {encode,decode} from '../../../compute/protocol/safetensors.mjs';
import {onlyB} from '../../../compute/protocol/schema.mjs';
import {pairingString,createClient} from '../../../compute/worker/client.mjs';
import {createIdentity,fileSecretBox} from '../../../compute/worker/identity.mjs';
import {pairWithCoordinator} from '../../../compute/worker/pair.mjs';
import {FIXTURE,jsTokenizer} from '../../../test/compute-helpers.mjs';
import {lab} from './lab.mjs';

const [binary,output]=process.argv.slice(2);
assert.ok(binary&&output);
const now=Date.now();
const base=fs.realpathSync.native(os.tmpdir());
const root=fs.mkdtempSync(path.join(base,'kvalah-rust04-protocol-'));
const profile=path.join(root,'rust');
const reference=createCoordinator({dir:path.join(root,'reference'),now:()=>now});
const observations=[];
const clients=new Set();
const profileId='tiny-test-ffa-r4';
let app;
let time=now-600_001;
let loss;
let agent;
const err=code=>e=>e.code===code;
const pass=(name,data={})=>observations.push({name,status:'PASS',...data});
const caps={backend:'mock',runtime_version:'mock-0.4.0',preflight_ok:true,variants:[
  {profile_id:profileId,variant_id:'mock',files_digest:null}]};
function client(id){
  const result=createClient({endpoint:app.endpoint,fingerprint:app.fingerprint,identity:id,timeoutMs:5000});
  clients.add(result);
  return result;
}
function clearClients(){for(const c of clients)c.close();clients.clear();}
const makeIdentity=name=>createIdentity(path.join(root,name),fileSecretBox);
const clock=async at=>{time=at;await app.command({op:'clock',at});};
async function enroll(identity,alias='Виртуальный Worker',code){
  code??=(await app.command({op:'pair'})).code;
  return pairWithCoordinator({pairing:pairingString({...app,code}),identity,alias});
}
async function activate(identity,alias){
  const link=await enroll(identity,alias);
  assert.equal(link.device_state,'pending');
  await app.command({op:'approve',device:identity.device_id});
  return client(identity);
}
function evidence(session,patch={}){
  return {session_id:session.session_id,capabilities:caps,runtime_version:'mock-0.4.0',
    status:{state:'READY',eligible:true},
    metrics:{ram_available_bytes:8*2**30,ram_sample_age_ms:0,fusion_ram_reserve_bytes:2*2**30,
      fusion_vram_reserve_bytes:0,fusion_duty_pct:25,traffic_remaining:2**30,disk_free_bytes:2**30},...patch};
}
function proof(identity,method,target,bytes,ts=time,n=nonce()){
  return {'x-kc-device':identity.device_id,'x-kc-ts':String(ts),'x-kc-nonce':n,
    'x-kc-sig':signBytes(identity.private_key,requestPayload({method,path:target,bodySha:sha256(bytes),ts,nonce:n,deviceId:identity.device_id}))};
}
function raw(method,target,body,headers={},onSocket){
  const data=Buffer.isBuffer(body)?body:Buffer.from(JSON.stringify(body));
  return new Promise((resolve,reject)=>{
    const request=https.request(new URL(target,app.endpoint),{method,agent,headers:{'content-length':data.length,...headers}},response=>{
      const chunks=[];response.on('data',chunk=>chunks.push(chunk));
      response.on('error',reject);response.on('end',()=>resolve({status:response.statusCode,headers:response.headers,
        value:JSON.parse(Buffer.concat(chunks).toString('utf8'))}));
    });
    if(onSocket)request.once('socket',onSocket);
    request.setTimeout(3000,()=>request.destroy(Error('isolated HTTPS request timed out')));
    request.on('error',reject);request.end(data);
  });
}
function transport(){
  const cert=app.identity.cert.match(/.{1,64}/g).join('\n');
  agent=new https.Agent({ca:'-----BEGIN CERTIFICATE-----\n'+cert+'\n-----END CERTIFICATE-----\n',
    keepAlive:true,maxSockets:16});
}
async function prepared(a,b,suffix,lease=30){
  const {rows}=parseJSONL(fs.readFileSync(FIXTURE,'utf8'));
  const data=await buildDataset({rows,datasetId:'rust04-protocol-'+suffix,revision:'1',profileId,maxLength:256,tokenizer:jsTokenizer});
  const ds=reference.registerDataset(data.manifest,data.shards);
  const e=reference.createExperiment({preset:'smoke',name:'Protocol '+suffix,profile_id:profileId,variants:['mock'],
    dataset_id:ds.id,local_steps:1,rounds:1,lease_ttl_s:lease,round_deadline_s:60,
    eval:{initial:false,final:false,every:0},quorum:{mode:'all',min:2,target:2}});
  reference.startExperiment(e.id);
  const parent=reference.latestCheckpoint(e.id).hash;
  const assignments=reference.db.prepare('SELECT * FROM assignments WHERE experiment_id=? ORDER BY slot').all(e.id);
  const slots=assignments.map((x,i)=>({slot:i,worker:[a,b][i].device_id,shard:x.rows_sha,
    mask_checksum:x.mask_checksum,row_ids:JSON.parse(x.row_ids),train_indices:[i+4],tokens:x.expected_tokens,steps:1}));
  const dataSha=hashJSON(data.manifest);
  const contract={id:'plan-'+suffix,parent,dataset_id:ds.id,dataset_sha256:dataSha,context:256,
    cursor:{epoch:0,index:4},next_cursor:{epoch:0,index:6},slots,quorum:{...e.config.quorum,min_tokens:0}};
  const put=async(kind,buffer,expected)=>{
    const created=await app.command({op:'import',kind,content:buffer.toString('base64')});
    assert.equal(created.sha256,expected);
  };
  await put('dataset',Buffer.from(canonicalJSON(data.manifest)),dataSha);
  await put('checkpoint',reference.cas.get(parent),parent);
  for(const s of slots)await put('assignment',reference.cas.get(s.shard),s.shard);
  const preview=await app.command({op:'preview',contract});
  const blue={id:e.id,run_id:e.run_id,config:e.config,variant:'mock',model_digest:null,contract,confirmed_digest:preview.digest};
  await app.command({op:'create',plan:blue});
  await app.command({op:'start',id:e.id});
  return {id:e.id,contract,blue};
}
function declare(client,session,task,bytes){
  const select=Object.fromEntries(['task_id','lease_id','experiment_id','run_id','round','base_adapter_hash',
    'schema_hash','config_hash','dataset_shard_hash','model_variant_id'].map(k=>[k,task[k]]));
  const hash=sha256(bytes);
  return client.post('/v2/updates',{session_id:session.session_id,...select,payload_sha256:hash,bytes:bytes.length,
    idempotency_key:hashJSON({task_id:task.task_id,lease_id:task.lease_id,payload:hash}),steps:task.local_steps,
    supervised_tokens:task.expected_supervised_tokens,update_kind:'absolute_b',runtime_version:'synthetic',backend:'mock'});
}

try{
  app=await lab(path.resolve(binary),profile,{fixed_time:time});
  transport();
  const live=await raw('GET','/v2/health/live',{});
  assert.equal(live.status,200);
  assert.deepEqual(live.value.features,['chunked-update-v1','storage-delivery-v1']);
  assert.equal((await raw('GET','/v2/health/ready',{})).value.ready,true);
  const temporary=await makeIdentity('expire');
  const old=(await app.command({op:'pair'})).code;
  await clock(now);
  await assert.rejects(enroll(temporary,'expired',old),err('PAIRING_EXPIRED'));
  const first=await makeIdentity('first'),second=await makeIdentity('second'),third=await makeIdentity('third');
  const wrong=(await app.command({op:'pair'})).code;
  await assert.rejects(enroll(first,'wrong','AAAAA-AAAAA'),err('UNAUTHORIZED'));
  const link=await enroll(first,'Ｍac\u0001',wrong);
  assert.equal(link.device_state,'pending');
  await assert.rejects(enroll(second,'consumed code',wrong),err('PAIRING_EXPIRED'));
  let a=client(first);
  const state=await a.get('/v2/devices/state');
  assert.equal(state.state,'pending');
  await assert.rejects(a.post('/v2/tasks/claim',{}),err('PENDING_APPROVAL'));
  await app.command({op:'approve',device:first.device_id});
  await assert.rejects(a.post('/v2/tasks/claim',{}),err('SESSION_REQUIRED'));
  await assert.rejects(enroll({...second,device_id:first.device_id},'ID substitution'),err('CONFLICT'));
  await assert.rejects(enroll({...first,device_id:third.device_id},'key substitution'),err('CONFLICT'));
  pass('device_registry_pairing_code_consumption_and_key_scope',{expired:'PAIRING_EXPIRED',wrong:'UNAUTHORIZED',reused:'PAIRING_EXPIRED',wrong_identity:'CONFLICT'});

  let b=await activate(second,'ROG synthetic');
  const outsider=await activate(third,'outside named slot');
  const oldSession=await a.post('/v2/devices/session',{});
  let aSession=await a.post('/v2/devices/session',{});
  let bSession=await b.post('/v2/devices/session',{});
  const thirdSession=await outsider.post('/v2/devices/session',{});
  await assert.rejects(a.post('/v2/devices/heartbeat',evidence(oldSession)),err('SESSION_SUPERSEDED'));
  const hb=evidence(aSession);
  const target='/v2/devices/heartbeat',bytes=Buffer.from(JSON.stringify(hb));
  const header=proof(first,'POST',target,bytes);
  assert.equal((await raw('POST',target,bytes,header)).status,200);
  const duplicate=await raw('POST',target,bytes,header);
  assert.equal(duplicate.value.error.code,'REPLAY');
  assert.equal(typeof duplicate.value.error.correlation_id,'string');
  const delayed=Buffer.from(JSON.stringify(evidence(aSession,{runtime_version:'older',
    capabilities:{...caps,backend:'cuda',runtime_version:'older'}})));
  assert.equal((await raw('POST',target,delayed,proof(first,'POST',target,delayed,time-1))).status,200);
  assert.equal((await app.command({op:'device',device:first.device_id})).capabilities.runtime_version,'mock-0.4.0');
  await b.post('/v2/devices/heartbeat',evidence(bSession));
  await outsider.post('/v2/devices/heartbeat',evidence(thirdSession));
  pass('heartbeat_duplicate_older_and_session_fencing',{replay:'REPLAY',superseded:'SESSION_SUPERSEDED'});

  const fake=await raw('POST',target,bytes,proof(first,'POST',target,bytes,time-120_001));
  assert.equal(fake.value.error.code,'CLOCK_SKEW');
  const changed=Buffer.from(JSON.stringify({...hb,runtime_version:'untrusted'}));
  assert.equal((await raw('POST',target,changed,proof(first,'POST',target,bytes))).value.error.code,'BAD_SIGNATURE');
  const oversize=Buffer.alloc(65_537,0);
  assert.equal((await raw('POST',target,oversize)).value.error.code,'TOO_LARGE');
  await assert.rejects(a.post('/v2/fusion/evaluation/claim',{}),err('NOT_FOUND'));
  pass('kc2_raw_digest_clock_size_and_capabilities');

  const round=await prepared(first,second,'a');
  const pick=(c,s)=>c.post('/v2/tasks/claim',{session_id:s.session_id,available_payload_bytes:2**30});
  const out=await pick(outsider,thirdSession);
  assert.equal(out.task,null);
  let bt=(await pick(b,bSession)).task;
  assert.equal(bt.dataset_shard_hash,round.contract.slots[1].shard);
  const claims=await Promise.all(Array.from({length:6},()=>pick(a,aSession)));
  const at=claims[0].task;
  assert.equal(at.dataset_shard_hash,round.contract.slots[0].shard);
  assert.equal(new Set(claims.map(r=>r.task.task_id)).size,1);
  assert.equal(claims.filter(r=>r.resumed===true).length,5);
  assert.equal((await app.command({op:'status',id:round.id})).cursor.index,4);
  const renew='/v2/tasks/'+at.task_id+'/renew';
  const renewal={lease_id:at.lease_id,session_id:aSession.session_id,phase:'upload'};
  const renewed=await Promise.all([a.post(renew,renewal),a.post(renew,{...renewal,phase:'compute'})]);
  assert.equal(Math.max(...renewed.map(r=>r.lease_expires_at)),now+45000);
  assert.ok(renewed.every(r=>r.lease_expires_at>=now+30000));
  assert.equal((await a.post(renew,{...renewal,phase:'compute'})).lease_expires_at,now+45000);
  await assert.rejects(a.post(renew,{...renewal,lease_id:'lease-stale'}),err('STALE'));
  await assert.rejects(b.post(renew,{...renewal,session_id:bSession.session_id}),err('NOT_OWNER'));
  await assert.rejects(outsider.get('/v2/artifacts/'+at.dataset_shard_hash),err('FORBIDDEN_SCOPE'));
  assert.equal(sha256((await a.get('/v2/artifacts/'+at.dataset_shard_hash,{json:false})).bytes),at.dataset_shard_hash);
  pass('controlled_slots_concurrent_claim_renew_and_artifact_scope',{claim_requests:6,distinct_task_ids:1,foreign_renew:'NOT_OWNER'});

  const payload=encode(onlyB(decode(reference.cas.get(round.contract.parent)).tensors));
  const declared=await declare(a,aSession,at,payload);
  const upload='/v2/updates/'+declared.update_id;
  const apiSession={session_id:aSession.session_id};
  assert.deepEqual((await a.post(upload+'/transfer/begin',{...apiSession,chunk_bytes:262144})).missing,[0]);
  const query='?sha256='+sha256(payload)+'&session_id='+aSession.session_id;
  assert.deepEqual((await a.put(upload+'/parts/0'+query,payload)).received,[0]);
  loss={endpoint:app.endpoint,heartbeat:header};
  agent.destroy();clearClients();
  const port=Number(new URL(app.endpoint).port),identity=app.identity;
  await app.crash();
  app=await lab(path.resolve(binary),profile,{mode:'open',port,identity,fixed_time:time});
  assert.equal(app.endpoint,loss.endpoint);
  transport();
  assert.equal((await raw('POST',target,bytes,loss.heartbeat)).value.error.code,'REPLAY');
  a=client(first);b=client(second);
  aSession=await a.post('/v2/devices/session',{});
  bSession=await b.post('/v2/devices/session',{});
  await a.post('/v2/devices/heartbeat',evidence(aSession));
  await b.post('/v2/devices/heartbeat',evidence(bSession));
  const finished=await a.post(upload+'/transfer/complete',{session_id:aSession.session_id});
  assert.equal(finished.state,'uploaded');
  assert.equal((await a.post(upload+'/transfer/complete',{session_id:aSession.session_id})).state,'uploaded');
  const applied=await a.post(upload+'/commit',{session_id:aSession.session_id});
  assert.equal(applied.state,'accepted');
  assert.equal(applied.round_state,'COLLECTING');
  assert.deepEqual(await a.post(upload+'/commit',{session_id:aSession.session_id}),applied);
  pass('coordinator_process_crash_pending_chunks_session_and_lost_ack',{received_parts:[0],update:'accepted',round:'COLLECTING'});

  await clock(now+30_000);
  await assert.rejects(b.post('/v2/tasks/'+bt.task_id+'/renew',{session_id:bSession.session_id,lease_id:bt.lease_id}),err('LEASE_EXPIRED'));
  await b.post('/v2/devices/heartbeat',evidence(bSession));
  await app.command({op:'tick'});
  assert.equal((await pick(b,bSession)).reason,'no_compatible_task');
  await b.syncTime();
  await b.post('/v2/devices/heartbeat',evidence(bSession));
  const replacement=(await pick(b,bSession)).task;
  assert.equal(replacement.dataset_shard_hash,bt.dataset_shard_hash);
  assert.equal(replacement.attempt,bt.attempt+1);
  assert.notEqual(replacement.lease_id,bt.lease_id);
  bt=replacement;
  const pending=await declare(b,bSession,bt,payload);
  const bUrl='/v2/updates/'+pending.update_id;
  assert.equal((await b.put(bUrl+'/content?session_id='+bSession.session_id,payload)).state,'uploaded');
  await clock(now+60_000);
  await assert.rejects(b.post(bUrl+'/commit',{session_id:bSession.session_id}),err('LEASE_EXPIRED'));
  assert.equal((await b.get(bUrl+'/status')).state,'quarantined');
  await app.command({op:'tick'});
  let blocked=await app.command({op:'status',id:round.id});
  assert.equal(blocked.state,'BLOCKED');
  assert.equal(blocked.cursor.index,4);
  await app.command({op:'retry',id:round.id});
  blocked=await app.command({op:'status',id:round.id});
  assert.equal(blocked.round.attempt,2);
  assert.equal(blocked.cursor.index,4);
  await a.syncTime();
  await b.syncTime();
  await a.post('/v2/devices/heartbeat',evidence(aSession));
  assert.equal((await pick(a,aSession)).reason,'waiting_round');
  await b.post('/v2/devices/heartbeat',evidence(bSession));
  const tentative=(await pick(b,bSession)).task;
  const abandon='/v2/tasks/'+tentative.task_id+'/abandon';
  const release={lease_id:tentative.lease_id,session_id:bSession.session_id,reason:'laboratory retry'};
  assert.equal((await b.post(abandon,release)).ok,true);
  assert.equal((await b.post(abandon,release)).state,'abandoned');
  const active=(await pick(b,bSession)).task;
  assert.equal(active.attempt,tentative.attempt+1);
  assert.equal(active.dataset_shard_hash,bt.dataset_shard_hash);
  const race=await Promise.allSettled([
    app.command({op:'cancel',id:round.id}),
    b.post('/v2/tasks/'+active.task_id+'/renew',{session_id:bSession.session_id,lease_id:active.lease_id}),
  ]);
  assert.equal(race[0].status,'fulfilled');
  await assert.rejects(b.post('/v2/tasks/'+active.task_id+'/renew',
    {session_id:bSession.session_id,lease_id:active.lease_id}),err('LEASE_EXPIRED'));
  assert.equal((await app.command({op:'status',id:round.id})).cursor.index,4);
  assert.equal((await a.get(upload+'/status')).state,'accepted');
  pass('deadline_quarantine_round_recovery_expiry_generation_and_cancellation',{replacement_generation:replacement.attempt,late:'LEASE_EXPIRED',
    round_attempt:blocked.round.attempt,cancellation_race:race[1].status});

  const rateId=await makeIdentity('rate');
  const limited=await activate(rateId,'rate fixture');
  for(let i=0;i<40;i++)await limited.get('/v2/devices/state');
  await assert.rejects(limited.get('/v2/devices/state'),err('RATE_LIMITED'));
  await clock(now+60_050);
  assert.equal((await limited.get('/v2/devices/state')).state,'active');
  await app.command({op:'revoke',device:rateId.device_id});
  await assert.rejects(limited.get('/v2/devices/state'),err('REVOKED'));
  pass('per_device_rate_refill_and_revocation');

  agent.destroy();
  transport();
  const currentHeartbeat=Buffer.from(JSON.stringify(evidence(aSession)));
  let retiredAt;
  const beforeIdle=await raw('POST',target,currentHeartbeat,proof(first,'POST',target,currentHeartbeat),
    socket=>socket.once('close',()=>{retiredAt=performance.now();}));
  const idleAt=performance.now();
  assert.equal(beforeIdle.status,200);
  await sleep(9_500);
  assert.ok(retiredAt,'HTTP/1 socket must retire before the next heartbeat');
  await sleep(Math.max(0,10_000-(performance.now()-idleAt)));
  await clock(time+10_000);
  assert.equal((await raw('POST',target,currentHeartbeat,proof(first,'POST',target,currentHeartbeat))).status,200);
  pass('idle_connection_retires_before_legacy_heartbeat',{target_ms:10_000,retired_ms:retiredAt-idleAt});
}catch(e){
  observations.push({name:'exception',status:'FAIL',error:e.stack});
  process.exitCode=1;
}finally{
  clearClients();agent?.destroy();
  await app?.stop().catch(()=>{});
  reference.close();
  const status=observations.some(o=>o.status!=='PASS')?'FAIL':'PASS';
  fs.writeFileSync(output,JSON.stringify({status,source:process.env.KVALAH_CANDIDATE_SHA??null,observations},null,2)+'\n');
  console.log(JSON.stringify({status,groups:observations.length,error:observations.find(o=>o.status==='FAIL')?.error}));
  if(path.dirname(root)===base&&fs.realpathSync.native(root)===root)fs.rmSync(root,{recursive:true,force:true,maxRetries:3});
}
