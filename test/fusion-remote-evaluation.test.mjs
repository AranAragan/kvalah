import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {test} from 'node:test';
import {spawnSync} from 'node:child_process';
import {setTimeout as delay} from 'node:timers/promises';
import {createEvaluationQueue} from '../compute/fusion/evaluation-queue.mjs';
import {createFusionQueue} from '../compute/fusion/queue.mjs';
import {checkEvaluationAssignment,EVALUATION_FEATURE,evaluationProfile} from '../compute/fusion/evaluation-protocol.mjs';
import {openFusion,verifyEnvelope} from '../compute/fusion/registry.mjs';
import {indexStoredFile} from '../compute/fusion/stream.mjs';
import {canonicalJSON,hashJSON} from '../compute/protocol/hash.mjs';
import {newKeyPair,signJSON,verifyJSON} from '../compute/protocol/sign.mjs';
import {ComputeError} from '../compute/protocol/errors.mjs';
import {encode} from '../compute/protocol/safetensors.mjs';
import {PINNED} from '../compute/registry.mjs';
import {createWorker} from '../compute/worker/worker.mjs';
import {createOutbox} from '../compute/worker/outbox.mjs';
import {createRemoteEvaluationWorker} from '../compute/worker/evaluation.mjs';
import {PY_ROOT,python,skipNoPy,tinyModel} from './compute-helpers.mjs';
import {FUSION_SIDECAR_VERSION} from '../compute/fusion/runtime-evidence.mjs';
import {assignmentBoundary} from '../compute/fusion/assignment-control.mjs';

const GiB=2**30;
const profile_id='ministral3b-ffa-r8-v1';
const source=PINNED[profile_id]['cuda-nf4'];
const deviceId='physical-fixture';
const cudaDeviceUuid='a0123456-0123-0123-0123-0123456789ab';
const rows=[{input_ids:[1,7,8,2],target_mask:[0,0,1,1]}];
const data={group_audit:{ok:true},max_length:256,split_counts:{validation:1},tokens_by_split:{validation:{supervised:2}}};
const modeNames={bare:['bare'],candidate:['candidate'],paired:['candidate','bare']};

function fixture(t,backend='cuda'){
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'fusion-eval-'));
  const registry=openFusion(path.join(dir,'registry'));
  let at=Date.now(),session='session-a';
  const keys=newKeyPair(),model_sha256='a'.repeat(64);
  const runtime={os:backend==='mlx'?'darwin':'win32',os_version:'fixture',python:'3.12',sidecar:'2.0',kvalah:'dev.7',
    torch:backend==='cuda'?'2.11':null,mlx:backend==='mlx'?'0.31':null};
  const model_variant=backend==='mlx'?'mlx-4bit':'cuda-nf4';
  const device={id:deviceId,alias:'Fixture',state:'active',online:true,heartbeat_age_ms:20,status:{eligible:true},capabilities:{
    backend,runtime,...(backend==='cuda'?{cuda_device_uuid:cudaDeviceUuid}:{}),preflight_ok:true,preflight_max_length:256,fusion_evaluation_v1:true,variants:[{profile_id,variant_id:model_variant,files_digest:model_sha256}]
  },metrics:{fusion_opt_in:1,fusion_duty_pct:100,fusion_transport_age_ms:1,ram_sample_age_ms:1,gpu_sample_age_ms:1,temperature_c:42,
    cuda_device_uuid:backend==='cuda'?cudaDeviceUuid:null,vram_free_bytes:8*GiB,ram_available_bytes:8*GiB,fusion_ram_reserve_bytes:GiB,fusion_vram_reserve_bytes:GiB/2,
    fusion_cache_bytes:8*GiB,traffic_remaining:8*GiB,unified_memory:{
      version:1,available_bytes:8*GiB,reserve_bytes:GiB,total_bytes:16*GiB,pressure:'normal',source:'vm_stat'}}};
  const queue=()=>createEvaluationQueue(registry,{now:()=>at,devices:()=>[device],authDevice:()=>({public_key:keys.publicKey,session_id:session})});
  const index=(kind,bytes)=>{
    const h=registry.cas.put(Buffer.from(bytes));
    return {kind,...indexStoredFile(registry.cas.file(h))};
  };
  const v=index('validation',canonicalJSON({split:'validation',rows}));
  const manifest=index('manifest',canonicalJSON(data));
  const checkpoint=index('checkpoint','fixture-checkpoint');
  const tensors=[{name:'layers.12.fusion.A',shape:[4,16],dtype:'F32',trainable:false},
    {name:'layers.12.fusion.B',shape:[16,4],dtype:'F32',trainable:true}];
  const config=(mode='paired',operation='evaluate')=>{
    const f={operation,evaluation_mode:mode,backend,device_id:deviceId,model_variant,model_sha256,
      source_revision:source.source_revision,source_repo:source.source_repo,quantization:backend==='mlx'?'mlx-affine-4bit-g64':'cuda-nf4',
      model_provenance:{source_revision:source.source_revision,source_repo:source.source_repo,model_sha256,official_source_verified:true,
        conversion:backend==='mlx'?'local_attestation':'runtime_quantization',attestation_sha256:'b'.repeat(64)},
      validation_sha256:v.sha256,dataset_manifest_sha256:manifest.sha256,expected_rows:1,expected_supervised_tokens:2,context:256,
      checkpoint_sha256:mode==='bare'?null:checkpoint.sha256,adapter_schema:mode==='bare'?null:{sha256:hashJSON(tensors),tensors,
        spec:{key:'language',kind:'ffa-lora',layers:[12],rank:4,alpha:8}},artifacts:operation==='preflight'?[]:[v,manifest,...(mode==='bare'?[]:[checkpoint])],
      footprint:{model_bytes:2*GiB,adapter_bytes:mode==='bare'?0:512,width:1024,intermediate:2048,vocab:32000}};
    return {...f,memory_profile:evaluationProfile(f,runtime)};
  };
  const options=()=>({session_id:session,protocol_version:1,consent:true,backend,model_sha256,available_bytes:GiB});
  const verify=f=>checkEvaluationAssignment(f,{device:deviceId,backend,model:model_sha256,runtime,at});
  const signed=record=>({record,signature:signJSON(keys.privateKey,record)});
  const receipt=(f,fields={})=>signed({
    ...Object.fromEntries(['assignment_id','evaluation_id','device_id','model_sha256','checkpoint_sha256','validation_sha256',
      'dataset_manifest_sha256','backend','source_revision','quantization','evaluation_mode'].map(k=>[k,f[k]])),
    runtime,status:'COMPLETE',wall_ms:30,model_load_ms:3,allocator_peak_bytes:1250,process_peak_bytes:null,
    memory_pressure:backend==='mlx'?'normal':'unavailable',governor_events:[],
    passes:modeNames[f.evaluation_mode].map(mode=>({mode,rows:1,supervised_tokens:2,sum_nll:1.25,nll:9999,correct_tokens:1,
      elapsed_ms:5,compute_ms:4,finite_loss:true,finite_logits:null})),...fields
  });
  t.after(()=>{registry.close();fs.rmSync(dir,{recursive:true,force:true});});
  return {dir,registry,queue,config,verify,device,keys,model_sha256,runtime,backend,model_variant,options,signed,receipt,
    get now(){return at;},advance:ms=>{at+=ms;},restart:()=>{session='session-b';},get session(){return session;}};
}

for(const backend of ['cuda','mlx'])test(backend+' Test evidence is bound to its split and separate from historical Validation',t=>{
  const f=fixture(t,backend),q=f.queue();
  const legacy=q.start(f.config('bare'));
  const old=verifyEnvelope(q.claim(deviceId,f.options()).task,f.registry.publicKey);
  q.receipt(deviceId,old.assignment_id,{session_id:f.session,envelope:f.receipt(old)});
  const prior=f.registry.db.prepare('SELECT result FROM fusion_evaluation_runs_v1 WHERE id=?').get(legacy.id).result;
  Object.assign(f.runtime,{sidecar:FUSION_SIDECAR_VERSION,kvalah:'dev.8'});
  const runtime={...f.runtime,torch:f.runtime.torch??null,mlx:f.runtime.mlx??null};
  const attestation={protocol:1,backend,runtime,fingerprint:'e'.repeat(64)};
  f.device.capabilities.runtime_check={app_version:runtime.kvalah,checked_at:f.now,evidence:attestation};
  f.device.capabilities.fusion_reliable_v1=true;
  const original=f.config('bare');
  const testRows=Buffer.from(canonicalJSON({split:'test',rows})),rowsHash=f.registry.cas.put(testRows);
  const cfg={...original,split:'test',validation_sha256:undefined,rows_sha256:rowsHash,runtime_evidence:attestation,
    artifacts:[{kind:'test',...indexStoredFile(f.registry.cas.file(rowsHash))},original.artifacts[1]]};
  cfg.memory_profile=evaluationProfile(cfg,runtime);
  const testRun=q.start(cfg);
  const assignment=verifyEnvelope(q.claim(deviceId,f.options()).task,f.registry.publicKey);
  assert.equal(assignment.split,'test');
  assert.equal(assignment.rows_sha256,rowsHash);
  assert.equal(assignment.validation_sha256,undefined);
  const pause=q.controlAssignment(assignment.assignment_id,deviceId,'pause');
  const renew=boundary=>q.renew(deviceId,assignment.assignment_id,{session_id:f.session,phase:'PAUSED',rows:1,pass:'bare',boundary});
  assert.equal(renew(assignmentBoundary(pause)).control.state,'PAUSED');
  const resume=q.controlAssignment(assignment.assignment_id,deviceId,'resume');
  assert.equal(renew(assignmentBoundary(resume,{localReady:true})).control.state,'RUNNING');
  assert.equal(q.list().find(r=>r.id===testRun.id).progress.rows,1);
  const complete=envelope=>q.receipt(deviceId,assignment.assignment_id,{session_id:f.session,envelope});
  const fields={split:'test',rows_sha256:rowsHash,runtime_evidence:attestation};
  assert.throws(()=>complete(f.receipt(assignment,{...fields,split:'validation'})),{code:'INVALID_SCHEMA'});
  assert.throws(()=>complete(f.receipt(assignment,{...fields,runtime_evidence:{...attestation,fingerprint:'f'.repeat(64)}})),{code:'RUNTIME_MISMATCH'});
  assert.equal(complete(f.receipt(assignment,fields)).status,'COMPLETE');
  const saved=q.export(testRun.id);
  assert.equal(saved.run.result.split,'test');
  assert.equal(saved.run.result.passes[0].nll,.625);
  assert.equal(saved.attempts[0].receipt.record.rows_sha256,rowsHash);
  assert.equal(f.registry.db.prepare('SELECT result FROM fusion_evaluation_runs_v1 WHERE id=?').get(testRun.id).result,null);
  assert.equal(f.registry.db.prepare('SELECT result FROM fusion_evaluation_runs_v1 WHERE id=?').get(legacy.id).result,prior);
});

for(const backend of ['cuda','mlx'])test(backend+' signed evaluation, exclusive lease, verified receipt and immutable registry',t=>{
  const f=fixture(t,backend),q=f.queue();
  createFusionQueue(f.registry);
  const fixtureConfig=f.config();
  const tensors=fixtureConfig.adapter_schema.tensors;
  const digest=fixtureConfig.dataset_manifest_sha256;
  const expert=f.registry.create({key:'frozen',name:'Frozen fixture',domain:'evaluation testing',kind:'ffa-lora',
    base:{revision:source.source_revision,backbone_sha256:f.model_sha256,tokenizer_sha256:digest,architecture_sha256:digest,
      layers:26,width:16,parameters:1024},layers:[12],rank:4,alpha:8,license:'CC0-1.0',dataset_sha256:digest,tensors,
    training:{optimizer:'adamw',lr:.001,local_steps:1,grad_accum:1,clip:1}});
  f.registry.change(expert.id,'CREATED','PROVISIONING');
  const initial=encode(Object.fromEntries(tensors.map(t=>[t.name,{dtype:'F32',shape:t.shape,
    data:Float32Array.from({length:t.shape[0]*t.shape[1]},(_,i)=>i/100)}])));
  const stored=f.registry.checkpoint(expert.id,initial);
  f.registry.db.prepare('INSERT INTO train_positions VALUES (?,?,?)').run(expert.id,4,395);
  const model=f.registry.db.prepare("SELECT name FROM sqlite_schema WHERE name IN ('experts','checkpoints','expert_validation','train_positions','leases')").all();
  const before=model.map(({name})=>f.registry.db.prepare('SELECT * FROM '+name).all());
  for(const mode of ['bare','candidate','paired']){
    const run=q.start(f.config(mode));
    const {task,public_key}=q.claim(deviceId,f.options());
    const a=f.verify(verifyEnvelope(task,public_key));
    assert.equal(a.evaluation_id,run.id);
    assert.equal(a.backend,backend);
    assert.equal(a.checkpoint_sha256===null,mode==='bare');
    assert.ok(a.artifacts.every(artifact=>artifact.kind!=='train'));
    assert.equal(q.active(deviceId),true);
    assert.equal(q.claim(deviceId,f.options()).task,null);
    assert.ok(q.part(deviceId,a.assignment_id,a.artifacts[0].parts[0].sha256,f.session).length);
    assert.throws(()=>q.part(deviceId,a.assignment_id,'d'.repeat(64),f.session),{code:'FORBIDDEN_SCOPE'});
    const confirmed=q.receipt(deviceId,a.assignment_id,{session_id:f.session,envelope:f.receipt(a)});
    assert.equal(confirmed.status,'COMPLETE');
    const done=q.export(run.id);
    assert.equal(done.run.result.passes[0].nll,.625);
    assert.equal(done.run.result.passes[0].perplexity,Math.exp(.625));
    assert.equal(done.run.result.passes[0].token_accuracy,.5);
    assert.equal(q.active(deviceId),false);
    assert.equal(done.attempts[0].receipt_sha256,confirmed.receipt_sha256);
    assert.equal(verifyJSON(done.worker_signing_key,done.attempts[0].receipt.record,done.attempts[0].receipt.signature),true);
  }
  assert.deepEqual(model.map(({name})=>f.registry.db.prepare('SELECT * FROM '+name).all()),before);
  assert.deepEqual(fs.readFileSync(f.registry.weightFile(stored.checkpoint.hash)),initial);
});

test('legacy Worker, changed model, tampered artifacts, unsupported assignment, signature and expiry',t=>{
  const f=fixture(t),q=f.queue();
  f.device.capabilities.fusion_evaluation_v1=false;
  assert.equal(q.preview(f.config()).code,'UNSUPPORTED_PROTOCOL');
  assert.throws(()=>q.start(f.config()),{code:'PREFLIGHT_FAILED'});
  f.device.capabilities.fusion_evaluation_v1=true;
  const run=q.start(f.config());
  assert.equal(q.claim(deviceId,{...f.options(),protocol_version:0}).task,null);
  assert.equal(q.claim(deviceId,{...f.options(),model_sha256:'b'.repeat(64)}).decision.code,'MODEL_DIGEST_MISMATCH');
  const {task,public_key}=q.claim(deviceId,f.options());
  const a=verifyEnvelope(task,public_key);
  assert.throws(()=>f.verify({...a,kind:'worker-task'}),{code:'UNSUPPORTED_PROTOCOL'});
  assert.throws(()=>verifyEnvelope({...task,manifest:{...a,context:512}},public_key),/invalid Fusion manifest signature/);
  assert.throws(()=>f.verify({...a,model_sha256:'b'.repeat(64)}),{code:'MODEL_UNVERIFIED'});
  assert.throws(()=>f.verify({...a,checkpoint_sha256:'b'.repeat(64)}),{code:'HASH_MISMATCH'});
  assert.throws(()=>f.verify({...a,validation_sha256:'b'.repeat(64)}),{code:'HASH_MISMATCH'});
  assert.throws(()=>f.verify({...a,dataset_manifest_sha256:'b'.repeat(64)}),{code:'HASH_MISMATCH'});
  f.advance(91000);
  assert.throws(()=>f.verify(a),{code:'LEASE_EXPIRED'});
  assert.throws(()=>q.receipt(deviceId,a.assignment_id,{session_id:f.session,envelope:f.receipt(a)}),{code:'LEASE_EXPIRED'});
  assert.equal(q.list()[0].status,'QUEUED');
  const reissued=q.claim(deviceId,f.options()).task.manifest;
  assert.notEqual(reissued.assignment_id,a.assignment_id);
  assert.equal(reissued.evaluation_id,run.id);
  q.cancel(run.id);
  assert.throws(()=>q.renew(deviceId,reissued.assignment_id,{session_id:f.session,phase:'EVALUATING'}),{code:'STALE'});
  assert.throws(()=>q.receipt(deviceId,reissued.assignment_id,{session_id:f.session,envelope:f.receipt(reissued)}),{code:'STALE'});
  assert.equal(q.list()[0].status,'CANCELLED');
});

test('malformed or partial receipts do not commit; committed identity survives lease expiry and process restart',t=>{
  const f=fixture(t),q=f.queue();
  q.start(f.config('candidate'));
  const a=q.claim(deviceId,f.options()).task.manifest;
  const correct=f.receipt(a);
  const send=envelope=>q.receipt(deviceId,a.assignment_id,{session_id:f.session,envelope});
  assert.throws(()=>send({...correct,signature:'bad'}),{code:'BAD_SIGNATURE'});
  for(const patch of [{rows:0},{supervised_tokens:3},{sum_nll:NaN},{sum_nll:Infinity},{finite_logits:false}]){
    const p={...correct.record.passes[0],...patch};
    assert.throws(()=>send(f.receipt(a,{passes:[p]})),{code:'rows' in patch||'supervised_tokens' in patch?'TOKEN_MISMATCH':'NONFINITE'});
  }
  assert.equal(q.list()[0].status,'RUNNING');
  f.restart();
  const response=send(correct);
  f.advance(120000);
  assert.deepEqual(send(correct),response);
  assert.deepEqual(f.queue().status(deviceId,a.assignment_id,f.session).receipt_sha256,response.receipt_sha256);
  assert.throws(()=>send(f.receipt(a,{wall_ms:40})),{code:'DUPLICATE_DIFFERENT'});
});

test('separate signed cold/warm calibration, runtime and mode keying, revocable trust, fresh heartbeat and pressure',t=>{
  const f=fixture(t,'mlx'),q=f.queue();
  const cold=f.config('paired','preflight');
  const target=f.config();
  assert.equal(hashJSON(cold.memory_profile),hashJSON(target.memory_profile));
  assert.equal(hashJSON(evaluationProfile({...target,training:{lr:.2}},f.runtime)),hashJSON(target.memory_profile));
  assert.notEqual(hashJSON(f.config('bare').memory_profile),hashJSON(target.memory_profile));
  q.start(cold);
  const a=q.claim(deviceId,f.options()).task.manifest;
  const samples=['cold','warm'].map(residency=>({residency,memory_pressure:'normal',allocator_peak_bytes:GiB,
    process_peak_bytes:GiB,process_baseline_bytes:residency==='cold'?GiB/4:GiB-64*1024**2,
    system_available_start_bytes:5*GiB,system_available_min_bytes:4.75*GiB}));
  const record={assignment_id:a.assignment_id,evaluation_id:a.evaluation_id,version:1,method:'fusion-evaluation-cold-warm-v1',
    profile:a.memory_profile,recorded_at:f.now,expires_at:f.now+24*3600000,samples};
  const valid=f.signed(record);
  const send=envelope=>q.receipt(deviceId,a.assignment_id,{session_id:f.session,envelope});
  assert.throws(()=>send({...valid,signature:'incorrect'}),{code:'BAD_SIGNATURE'});
  assert.throws(()=>send(f.signed({...record,method:'darwin-task-vm-info-v1'})),{code:'BAD_SIGNATURE'});
  send(valid);
  const [stored]=q.calibrations();
  assert.equal(stored.trusted_at,null);
  const estimated=q.preview(target).required;
  assert.equal(estimated.calibration_id,null);
  assert.equal(q.trust(stored.id,true).trusted_at,f.now);
  const measured=q.preview(target).required;
  assert.equal(measured.calibration_id,stored.id);
  assert.ok(measured.ram_bytes<estimated.ram_bytes);
  f.device.metrics.resident_model=1;
  f.device.metrics.evaluation_resident_digest=f.model_sha256;
  assert.equal(q.preview(target).required.residency,'warm');
  f.device.metrics.unified_memory.pressure='critical';
  assert.equal(q.preview(target).code,'RESOURCE_POLICY_BLOCKED');
  f.device.metrics.unified_memory.pressure='normal';
  f.device.heartbeat_age_ms=21000;
  assert.equal(q.preview(target).code,'TELEMETRY_STALE');
  f.device.heartbeat_age_ms=10;
  assert.equal(q.preview(f.config('bare')).required.calibration_id,null);
  q.trust(stored.id,false);
  assert.equal(q.preview(target).required.calibration_id,null);
});

function loopback(f,q,{loseAck=false}={}){
  const reply={in:0,out:0};
  const client={
    features:[EVALUATION_FEATURE],offset:0,bytes:reply,syncTime:async()=>{},close(){},
    async get(route){
      const [url]=route.split('?'),parts=url.split('/');
      if(parts[5]==='status')return q.status(deviceId,parts[4],f.session);
      if(parts[5]==='parts')return {bytes:q.part(deviceId,parts[4],parts[6],f.session)};
      throw new Error('Unexpected GET '+route);
    },
    async post(route,input){
      if(route==='/v2/devices/session')return {session_id:f.session,state:'active'};
      if(route==='/v2/devices/heartbeat')return {state:'active'};
      if(route==='/v2/tasks/claim')return {task:null,retry_after_s:1};
      const [,v,fs,feature,id,action]=route.split('/');
      assert.deepEqual([v,fs,feature],['v2','fusion','evaluation']);
      if(id==='claim')return q.claim(deviceId,input);
      const result=q[action](deviceId,id,input);
      if(action==='receipt'&&loseAck){loseAck=false;throw new ComputeError('UNAVAILABLE','fixture dropped committed receipt ACK');}
      return result;
    }
  };
  return client;
}

function governorFixture(f){
  const sensors={ram_available_bytes:8*GiB,ram_total_bytes:16*GiB,ram_source:'vm_stat',memory_pressure:'normal',ram_observed_at:f.now,
    gpu:{observed_at:f.now,cuda_device_uuid:cudaDeviceUuid,memory_free_bytes:8*GiB,memory_total_bytes:12*GiB,temperature_c:46}};
  return {sensors,policy:{fusion_training:true,cache_limit_gib:1,min_free_ram_gib:1,min_free_vram_gib:.5,temp_limit_c:80,gpu_target_pct:100},
    decide:()=>({run:true}),trafficRemaining:()=>GiB,accountTraffic(){},setServerOffset(){},account(){},afterStep:()=>0,
    cpuThreads:()=>1,setSensors:update=>Object.assign(sensors,update),save(){}};
}

function workerRuntime(f){return {backend:f.backend,profile_id,files_digest:f.model_sha256,variant_id:f.model_variant,model_dir:f.dir,python:'fixture'};}
function workerIdentity(f){return {device_id:deviceId,private_key:f.keys.privateKey,public_key:f.keys.publicKey};}

test('durable evaluation outbox replays a lost ACK after Worker restart without training updates',async t=>{
  const f=fixture(t),q=f.queue();
  q.start(f.config('bare'));
  const outboxDir=path.join(f.dir,'outbox'),gov=governorFixture(f);
  const create=(client,outbox=createOutbox(outboxDir,{now:()=>f.now}))=>({outbox,remote:createRemoteEvaluationWorker({
    stateDir:f.dir,scope:'test',client,identity:workerIdentity(f),outbox,runtime:workerRuntime(f),
    governor:gov,capabilities:()=>f.device.capabilities,now:()=>f.now,serverNow:()=>f.now,networkDecision:()=>({run:true}),
    trafficRemaining:()=>GiB,ev(){},residentDigest:()=>null})});
  const first=create(loopback(f,q,{loseAck:true}));
  const signal=new AbortController().signal;
  await assert.rejects(first.remote.claim({session:f.session,signal,onJob(){},onPreparing(){},async execute(){
    return {passes:[{mode:'bare',rows:1,supervised_tokens:2,sum_nll:3,elapsed_ms:0,compute_ms:0,finite_loss:true}],model_load_ms:0};
  }}),{code:'UNAVAILABLE'});
  assert.equal(first.outbox.pending().length,1);
  assert.equal(q.list()[0].status,'COMPLETE');
  f.restart();
  const again=create(loopback(f,q));
  assert.equal(await again.remote.reconcile(f.session,signal),true);
  assert.equal(again.outbox.pending().length,0);
  assert.equal(again.outbox.all()[0].state,'committed');
  assert.equal(q.export(q.list()[0].id).attempts.length,1);
});

function sidecarFixture(onEvent,{slow=false}={}){
  let running=true,rejectCall,permit;
  const allowed=step=>new Promise((resolve,reject)=>{
    permit={resolve,reject};onEvent({type:'permit_request',id:'job',step});
  });
  return {
    get running(){return running;},
    call(command){
      assert.equal(command,'fusion_evaluate');
      return {promise:new Promise((resolve,reject)=>{
        rejectCall=reject;
        void (async()=>{
          await allowed(0);
          onEvent({type:'loaded',model_load_s:0});
          await allowed(1);
          if(slow)await delay(800);
          if(!running)return;
          onEvent({type:'evaluation_progress',pass:'bare',rows:1,compute_ms:0});
          await allowed(2);
          resolve({passes:[{mode:'bare',rows:1,supervised_tokens:2,sum_nll:2,elapsed_ms:0,compute_ms:0,finite_loss:true}],model_load_ms:0});
        })().catch(reject);
      })};
    },
    send(message){
      if(message.cmd==='permit')permit?.resolve();
      else if(message.cmd==='stop')permit?.reject(new ComputeError('STOPPED',message.reason));
    },
    async stop(){running=false;rejectCall?.(new ComputeError('STOPPED','stopped'));},
    kill(){running=false;rejectCall?.(new ComputeError('UNAVAILABLE','sidecar stopped by pressure watchdog'));}
  };
}

for(const critical of [false,true])test(critical?'critical memory stops the Worker without accepting a partial evaluation':'Worker pauses at a Governor permit and resumes the evaluation',async t=>{
  const f=fixture(t,'mlx'),q=f.queue();
  q.start(f.config('bare'));
  const gov=governorFixture(f),events=[];
  let blocked=false;
  gov.decide=({phase})=>{
    if(phase==='compute'&&!blocked){
      blocked=true;
      if(critical){
        setTimeout(()=>{gov.sensors.memory_pressure='critical';},60).unref();
        return {run:true};
      }
      return {run:false,reason:'memory_warning'};
    }
    if(gov.sensors.memory_pressure==='critical')return {run:false,reason:'memory_pressure'};
    return {run:true};
  };
  const client=loopback(f,q);
  const worker=createWorker({stateDir:f.dir,identity:workerIdentity(f),link:{endpoint:'https://127.0.0.1:7766',fingerprint:'fixture'},
    governor:gov,runtime:workerRuntime(f),capabilities:()=>f.device.capabilities,now:()=>f.now,
    onState:s=>events.push(s),startSidecar:({onEvent})=>sidecarFixture(onEvent,{slow:critical}),makeClient:()=>client});
  t.after(()=>worker.stop());
  worker.start();
  for(let i=0;i<180;i++){
    if(critical?events.some(e=>e.state==='ERROR_RECOVERABLE'):q.list()[0].status==='COMPLETE')break;
    await delay(15);
  }
  if(critical){
    assert.ok(events.some(e=>e.state==='ERROR_RECOVERABLE'));
    assert.notEqual(q.list()[0].status,'COMPLETE');
    assert.equal(q.list()[0].result,null);
  }else{
    assert.ok(events.some(e=>e.state==='PAUSED'&&e.reason==='memory_warning'));
    assert.deepEqual(q.list()[0].result.governor_events.map(e=>e.kind),['paused','resumed']);
    assert.equal(worker.state.metrics.optimizer_steps,0);
  }
});

const pythonModules=['torch','transformers','safetensors'];
test('sidecar read-only remote modes reuse the legacy Torch loss and reject corrupt inputs', {skip:skipNoPy(pythonModules)},()=>{
  const result=spawnSync(python(pythonModules),[path.join(PY_ROOT,'tests','check_fusion_remote_eval.py'),tinyModel()],{
    encoding:'utf8',env:{...process.env,PYTHONPATH:PY_ROOT,OMP_NUM_THREADS:'1',MKL_NUM_THREADS:'1',KVALAH_COMPUTE_TEST:'1'},timeout:90000});
  assert.equal(result.status,0,result.stderr||result.error?.message);
});
