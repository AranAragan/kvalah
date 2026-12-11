import assert from 'node:assert/strict';
import {randomUUID} from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import {test} from 'node:test';
import {DatabaseSync} from 'node:sqlite';
import app from '../package.json' with {type:'json'};
import {createController} from '../compute/controller.mjs';
import {createWorker} from '../compute/worker/worker.mjs';
import {createGovernor} from '../compute/governor/governor.mjs';
import {ADMIN_PAUSE_MS,assignmentBoundary} from '../compute/fusion/assignment-control.mjs';
import {createFusionQueue} from '../compute/fusion/queue.mjs';
import {openFusion,verifyEnvelope} from '../compute/fusion/registry.mjs';
import {createRenewObserver,renewCategory} from '../compute/fusion/renew-diagnostics.mjs';
import {checkedRuntimeProbe,assertLoadedRuntime,FUSION_SIDECAR_VERSION} from '../compute/fusion/runtime-evidence.mjs';
import {createStepOutbox} from '../compute/fusion/training-evidence.mjs';
import {ComputeError} from '../compute/protocol/errors.mjs';
import {hashJSON,sha256} from '../compute/protocol/hash.mjs';
import {decode,encode} from '../compute/protocol/safetensors.mjs';
import {newKeyPair,signJSON,verifyJSON} from '../compute/protocol/sign.mjs';
import {tmp} from './compute-helpers.mjs';

const GiB=2**30;
const official='a'.repeat(64), mlx='b'.repeat(64), datasetSha='c'.repeat(64);
const rows=Array.from({length:8},(_,i)=>({input_ids:[11,...Array.from({length:i%4+1},(_,j)=>30+i+j)],target_mask:[0,...Array(i%4+1).fill(1)]}));
const validation=[{input_ids:[10,1,2],target_mask:[0,1,1]}];
const tensorA='layers.0.fusion.A',tensorB='layers.0.fusion.B';

function observed(backend,python){
  return {backend_ok:true,python:'3.12.10',platform:backend==='mlx'?'darwin':process.platform,os_version:'fixture',
    executable:python,prefix:path.dirname(python),package_sha256:'d'.repeat(64),fusion_protocol:1,sidecar:FUSION_SIDECAR_VERSION,
    ...(backend==='mlx'?{mlx:'0.32.5'}:{torch:'2.11.0'}),precision:'fp32'};
}

function fixture(t){
  const dir=tmp('fusion-dev8-'),regPath=path.join(dir,'fusion');
  let registry=openFusion(regPath),at=100000;
  const keys=new Map();
  const devices=['mac','rog','other'].map((id,i)=>{
    const backend=i===0?'mlx':'cuda',python=path.join(dir,id,'python');
    const evidence=checkedRuntimeProbe(observed(backend,python),{python,backend,appVersion:app.version});
    keys.set(id,newKeyPair());
    return {id,alias:id,state:'active',online:true,heartbeat_age_ms:1,status:{eligible:true},runtime_version:'fixture',
      capabilities:{backend,precision:'fp32',runtime:evidence.runtime,runtime_check:{evidence,app_version:app.version,checked_at:at},
        fusion_reliable_v1:true,preflight_ok:true,preflight_max_length:256,
        variants:[{variant_id:backend==='mlx'?'mlx-4bit':'cuda-nf4',files_digest:backend==='mlx'?mlx:official}]},
      metrics:{fusion_opt_in:1,fusion_duty_pct:25,ram_available_bytes:32*GiB,vram_free_bytes:16*GiB,
        ram_sample_age_ms:1,gpu_sample_age_ms:1,fusion_transport_age_ms:0,fusion_cache_bytes:GiB,traffic_remaining:GiB,temperature_c:39,
        unified_memory:{version:1,available_bytes:16*GiB,reserve_bytes:GiB,total_bytes:32*GiB,pressure:'normal',source:'vm_stat'}}};
  });
  const queue=()=>createFusionQueue(registry,{now:()=>at,devices:()=>devices,readTrain:(_id,_sha,start,count)=>rows.slice(start,start+count),
    authDevice:id=>({public_key:keys.get(id).publicKey})});
  const expert=registry.create({key:'language',name:'Tiny language',kind:'ffa-lora',domain:'synthetic',license:'CC0-1.0',
    base:{revision:'fixture',architecture_sha256:official,backbone_sha256:official,tokenizer_sha256:official,layers:1,width:4,parameters:100},
    layers:[0],rank:2,alpha:4,dataset_sha256:datasetSha,runtimes:['cuda-nf4','mlx'],
    tensors:[{name:tensorA,dtype:'F32',shape:[2,4]},{name:tensorB,dtype:'F32',shape:[4,2]}],
    training:{optimizer:'adamw',lr:.0001,local_steps:2,grad_accum:1,clip:1}});
  const options={expertId:expert.id,dataset:'synthetic',trainCount:rows.length,validation,devices:['mac','rog'],quorum:2,
    modelDigest:official,backend:'cuda',modelVariants:[{backend:'mlx',digest:mlx}],maxLength:64,estimatedTrainBytes:512,controlled:true,requireRuntime:true};
  const workers=Object.fromEntries(devices.map(({id,capabilities})=>[id,{consent:true,available_bytes:GiB,
    backend:capabilities.backend,model_sha256:capabilities.variants[0].files_digest,worker_instance:randomUUID()}]));
  t.after(()=>{registry.close();fs.rmSync(dir,{recursive:true,force:true});});
  return {dir,queue,options,expert,devices,workers,keys,now:()=>at,advance:ms=>{at+=ms;},get registry(){return registry;},
    reopen(){registry.close();registry=openFusion(regPath);return queue();}};
}

function start(q,options){
  const preview=q.preview(options);
  const run=q.start({...options,previewId:preview.preview_id,previewHash:preview.contract_sha256});
  return {run,preview};
}

function resultFor(f,m,value){
  const parent=decode(f.registry.cas.get(m.parent)).tensors;
  const update=encode({[tensorB]:{shape:[4,2],data:new Float32Array(8).fill(value)}});
  const file=path.join(f.dir,`${m.id}.safetensors`);
  fs.writeFileSync(file,update);
  assert.equal(parent[tensorA].data.length,8);
  const artifact={sha256:sha256(update),bytes:update.length},tokens=m.expected_tokens;
  const record={format:'kvalah-fusion-training-receipt/1',assignment_id:m.id,device_id:m.device,round_contract_sha256:m.round_contract_sha256,
    parent_sha256:m.parent,train_sha256:m.artifacts.find(a=>a.kind==='train').sha256,runtime:m.runtime_evidence,update_sha256:artifact.sha256,
    steps:m.training.local_steps,supervised_tokens:tokens,frozen_unchanged:true,status:'UPDATE_READY',metrics:{compute_ms:5},governor_events:[]};
  const receipt={record,signature:signJSON(f.keys.get(m.device).privateKey,record)};
  return {file,record,result:{artifact,tokens,receipt}};
}

test('named slots and draft hash are stable across registration order, heartbeat and reconnect',t=>{
  const f=fixture(t),q=f.queue(),options={...f.options,previewId:randomUUID()};
  const db=f.registry.db;
  const pointers=()=>['train_positions','fusion_accepted_progress_v1'].map(table=>db.prepare('SELECT * FROM '+table).all());
  const before=pointers();
  const preview=q.preview(options);
  assert.deepEqual(preview.contract.slots.map(slot=>slot.device_id),['mac','rog']);
  assert.equal(preview.contract.quorum,2);
  assert.deepEqual(preview.contract.slots.map(slot=>slot.train_indices),[[0,1],[2,3]]);
  f.devices.reverse();
  f.advance(2000);
  for(const device of f.devices){device.heartbeat_age_ms=3;device.capabilities.runtime_check.checked_at=f.now();}
  assert.equal(q.preview(options).contract_sha256,preview.contract_sha256);
  const mac=f.devices.pop();
  assert.equal(mac.id,'mac');
  const disconnected=q.preview(options);
  assert.equal(disconnected.ready,false);
  assert.deepEqual(disconnected.contract.slots.map(slot=>slot.device_id),['mac','rog']);
  f.devices.unshift(mac);
  const restored=q.preview(options);
  assert.equal(restored.contract.id,preview.contract.id);
  assert.equal(restored.contract_sha256,preview.contract_sha256);
  assert.deepEqual(pointers(),before);
  assert.equal(db.prepare('SELECT count(*) n FROM runs').get().n,0);
  assert.equal(db.prepare('SELECT count(*) n FROM fusion_round_contracts_v1').get().n,0);
});

test('a confirmed round rejects slot drift, duplicate devices and unchecked starts',t=>{
  const f=fixture(t),q=f.queue(),options={...f.options,previewId:randomUUID()};
  const proposed=q.preview(options);
  const approve={...options,previewHash:proposed.contract_sha256};
  assert.throws(()=>q.start(options),{code:'INVALID_SCHEMA'});
  assert.throws(()=>q.preview({...options,devices:['rog','rog']}),{code:'INVALID_SCHEMA'});
  assert.throws(()=>q.start({...approve,devices:['rog','mac']}),{code:'STALE'});
  const initial=q.start(approve);
  const saved=f.registry.db.prepare('SELECT sha256,record FROM fusion_round_contracts_v1 WHERE run=?');
  const first=saved.get(initial.id);
  assert.equal(first.sha256,proposed.contract_sha256);
  assert.throws(()=>q.start({...approve,devices:['rog','mac']}),{code:'CONFLICT'});
  assert.equal(q.start(approve).id,initial.id);
  f.devices.reverse();
  assert.equal(q.claim('mac',f.workers.mac).task.manifest.artifacts.find(a=>a.kind==='train').sha256,proposed.contract.slots[0].train_sha256);
  assert.equal(q.claim('rog',f.workers.rog).task.manifest.artifacts.find(a=>a.kind==='train').sha256,proposed.contract.slots[1].train_sha256);
  assert.deepEqual(saved.get(initial.id),first);
});

for(const order of [['mac','rog'],['rog','mac']])test(`sealed heterogeneous round commits exactly once with ${order[0]} first`,t=>{
  const f=fixture(t),q=f.queue();
  assert.throws(()=>q.preview({...f.options,quorum:1}),{code:'INVALID_SCHEMA'});
  const {run,preview}=start(q,f.options);
  const {contract}=preview;
  assert.equal(contract.id,`${run.id}:1`);
  assert.deepEqual(contract.allowed_workers,['mac','rog']);
  assert.deepEqual(contract.slots.map(s=>[s.backend,s.model_variant,s.train_indices,s.tokens]),[
    ['mlx','mlx-4bit',[0,1],3],['cuda','cuda-nf4',[2,3],7]]);
  assert.equal(preview.ready,true);
  assert.equal(q.start({...f.options,previewId:preview.preview_id,previewHash:preview.contract_sha256}).id,run.id);
  assert.equal(q.claim('other',f.workers.other).task,null);
  f.devices[1].online=false;
  assert.equal(q.claim('mac',f.workers.mac).decision.code,'WAITING_FOR_NAMED_WORKER');
  f.devices[1].online=true;
  const stale=f.devices[1].capabilities.runtime_check;
  f.devices[1].capabilities.runtime_check={...stale,evidence:{...stale.evidence,fingerprint:'e'.repeat(64)}};
  assert.equal(q.claim('rog',f.workers.rog).decision.code,'RUNTIME_MISMATCH');
  f.devices[1].capabilities.runtime_check=stale;
  const leases=Object.fromEntries(order.map(id=>{
    const reply=q.claim(id,f.workers[id]),manifest=verifyEnvelope(reply.task,reply.public_key);
    assert.equal(hashJSON(q.claim(id,f.workers[id]).task),hashJSON(reply.task));
    assert.equal(manifest.parent,contract.parent);
    assert.equal(manifest.round_contract_sha256,preview.contract_sha256);
    return [id,manifest];
  }));
  const update=(id,value,queue)=>{
    const m=leases[id],{result,file}=resultFor(f,m,value);
    return {id,m,result,file,send:()=>queue.result(id,m.id,result,file)};
  };
  const staleSig=update(order[0],.25,q);
  assert.throws(()=>q.result(staleSig.id,staleSig.m.id,{...staleSig.result,receipt:{...staleSig.result.receipt,signature:'a'}},staleSig.file),{code:'BAD_SIGNATURE'});
  const a=update(order[0],order[0]==='mac'?.25:.75,q);
  assert.equal(a.send().status,'accepted');
  assert.equal(a.send().status,'accepted');
  assert.equal(f.registry.get(f.expert.id).checkpoint.hash,contract.parent);
  const next=f.reopen();
  assert.equal(next.resultStatus(a.id,a.m.id).status,'accepted');
  const b=update(order[1],order[1]==='mac'?.25:.75,next);
  assert.equal(b.send().status,'committed');
  assert.equal(b.send().status,'committed');
  const checkpoint=f.registry.get(f.expert.id).checkpoint;
  const reduced=decode(f.registry.cas.get(checkpoint.hash)).tensors;
  assert.deepEqual(reduced[tensorA].data,decode(f.registry.cas.get(contract.parent)).tensors[tensorA].data);
  assert.deepEqual(reduced[tensorB].data,new Float32Array(8).fill(Math.fround((.25*3+.75*7)/10)));
  const evidence=next.exportEvidence(b.m.id);
  assert.equal(evidence.evidence,'worker_ed25519');
  assert.equal(hashJSON(evidence.contract.record),evidence.contract.sha256);
  assert.ok(verifyJSON(evidence.worker_signing_key,evidence.receipt.record,evidence.receipt.signature));
  const job=next.nextEvaluation();
  assert.equal(next.finishEvaluation(run.id,{control:{tokens:2,nll_sum:4},candidate:{tokens:2,nll_sum:3}},job.evaluation).status,'VALIDATED');
  assert.deepEqual(next.list()[0].accepted_position,{epoch:0,index:4});
});

test('lossless step receipts survive loss of ACK, out-of-order delivery and restart',t=>{
  const f=fixture(t),q=f.queue();start(q,f.options);
  const m=q.claim('rog',f.workers.rog).task.manifest;
  const file=path.join(f.dir,'outbox.sqlite'),step1={step:1,loss:1.25,supervised_tokens:3,compute_ms:50},step2={step:2,loss:1.1,supervised_tokens:4};
  let outbox=createStepOutbox(file);
  outbox.add(m.id,step2);
  assert.deepEqual(q.renew('rog',m.id,{step:2,step_events:outbox.batch(m.id)}).step_ack,[2]);
  outbox.close();
  const reopened=f.reopen();
  outbox=createStepOutbox(file);
  try{
    outbox.add(m.id,step1);
    const pending=outbox.batch(m.id),reply=reopened.renew('rog',m.id,{step:2,step_events:pending});
    assert.deepEqual(reply.step_ack,[1,2]);
    outbox.ack(m.id,pending,reply.step_ack);
    assert.deepEqual(outbox.batch(m.id),[]);
    assert.deepEqual(reopened.exportEvidence(m.id).steps,[step1,step2]);
    assert.throws(()=>reopened.renew('rog',m.id,{step_events:[{...step1,loss:98}]}),{code:'DUPLICATE_DIFFERENT'});
  }finally{outbox.close();}
});

test('pause and resume fence exact assignments and use current admission; held lease can require restart',t=>{
  const f=fixture(t),q=f.queue();start(q,f.options);
  const m=q.claim('mac',f.workers.mac).task.manifest;
  const renew=boundary=>q.renew('mac',m.id,{step:1,boundary}).control;
  assert.throws(()=>q.controlAssignment(m.id,'rog','pause'),{code:'NOT_OWNER'});
  const requested=q.controlAssignment(m.id,'mac','pause');
  assert.equal(requested.state,'PAUSE_REQUESTED');
  assert.equal(renew().state,'PAUSE_REQUESTED');
  assert.equal(renew(assignmentBoundary(requested)).state,'PAUSED');
  const resume=q.controlAssignment(m.id,'mac','resume');
  assert.equal(assignmentBoundary(resume,{localReady:false}),undefined);
  assert.equal(renew().state,'RESUME_REQUESTED');
  f.devices[0].metrics.unified_memory.pressure='critical';
  assert.ok(renew(assignmentBoundary(resume,{localReady:true})).admission);
  f.devices[0].metrics.unified_memory.pressure='normal';
  assert.equal(renew(assignmentBoundary(resume,{localReady:true})).state,'RUNNING');
  assert.equal(q.claim('mac',f.workers.mac).task.manifest.id,m.id);
  const second=q.controlAssignment(m.id,'mac','pause');
  assert.equal(renew(assignmentBoundary(second)).state,'PAUSED');
  f.advance(ADMIN_PAUSE_MS+1);
  q.tick();
  assert.equal(q.exportEvidence(m.id).control.state,'RESTART_REQUIRED');
  assert.equal(q.claim('mac',f.workers.mac).task,null);
});

test('Worker pauses a live sidecar, preserves its step and honors local pause before remote resume', {timeout:15000},async t=>{
  const f=fixture(t),q=f.queue();start(q,f.options);
  const {capabilities}=f.devices[0],python=path.join(f.dir,'mac','python');
  const root=path.join(f.dir,'worker');
  const governor=createGovernor({stateDir:root,now:f.now,policy:{only_idle:false,only_ac:false,pause_on_games:false,
    fusion_training:true,profile:'full',gpu_target_pct:100}});
  const sensors=pressure=>governor.setSensors({ram_available_bytes:16*GiB,ram_total_bytes:32*GiB,ram_source:'vm_stat',memory_pressure:pressure});
  governor.setEnabled(true);sensors('normal');
  const paused=Promise.withResolvers(),resumed=Promise.withResolvers(),local=Promise.withResolvers(),released=Promise.withResolvers();
  let assignment,permits=0,trainingProcesses=0;
  const worker=createWorker({stateDir:root,identity:{device_id:'mac',private_key:f.keys.get('mac').privateKey},
    link:{endpoint:'https://127.0.0.1:1',project_id:'synthetic',fingerprint:'fixture'},governor,now:f.now,capabilities:()=>capabilities,
    runtime:{backend:'mlx',files_digest:mlx,model_dir:f.dir,python,appVersion:app.version},
    onState:s=>{if(s.reason==='admin_pause')paused.resolve();if(s.reason==='manual_pause')local.resolve();},
    makeClient:()=>({features:['fusion-work-v2'],syncTime:async()=>{},bytes:{in:0,out:0},
      post:async(route,body)=>{
        if(route.startsWith('/v2/devices/'))return {session_id:'fixture',state:'active'};
        if(route==='/v2/fusion/work/claim'){
          const reply=q.claim('mac',body);if(reply.task)assignment=reply.task.manifest.id;return reply;
        }
        if(route==='/v2/tasks/claim')return {task:null};
        if(route.endsWith('/release')){const reply=q.release('mac',assignment,body);released.resolve(reply);return reply;}
        return q.renew('mac',assignment,body);
      },get:async(route)=>({bytes:q.chunk('mac',assignment,route.split('/').at(-1))})}),
    startSidecar:({onEvent})=>{
      let running=true;
      const work=Promise.withResolvers();
      return {get running(){return running;},async stop(){running=false;},kill(){running=false;work.reject(new ComputeError('STOPPED'));},
        call(cmd){
          if(cmd==='probe')return {promise:Promise.resolve(observed('mlx',python))};
          assert.equal(cmd,'fusion_train');trainingProcesses++;
          queueMicrotask(()=>onEvent({type:'permit_request',id:'job',step:0}));
          return {promise:work.promise};
        },send(message){
          if(message.cmd==='stop'){work.reject(new ComputeError('STOPPED'));return;}
          if(message.cmd!=='permit')return;
          if(++permits===1){
            q.controlAssignment(assignment,'mac','pause');
            onEvent({type:'loaded',id:'job'});
            onEvent({type:'step',id:'job',step:1,loss:1.2,supervised_tokens:1,compute_ms:1});
            queueMicrotask(()=>onEvent({type:'permit_request',id:'job',step:2}));
          }else resumed.resolve();
        }};
    }});
  try{
    worker.start();await paused.promise;
    const waitUntil=async state=>{
      const end=Date.now()+5000;
      while(Date.now()<end){
        if(q.exportEvidence(assignment).control.state===state)return;
        await new Promise(resolve=>setTimeout(resolve,30));
      }
      assert.fail('control never entered '+state);
    };
    await waitUntil('PAUSED');
    assert.equal(permits,1);
    governor.setManualPause(true);
    q.controlAssignment(assignment,'mac','resume');
    await local.promise;
    assert.equal(permits,1);
    assert.equal(q.exportEvidence(assignment).control.state,'RESUME_REQUESTED');
    governor.setManualPause(false);
    await resumed.promise;assert.equal(trainingProcesses,1);
    assert.equal(worker.state.task.step,1);
    sensors('critical');
    assert.equal((await released.promise).released,true);
    assert.equal(q.exportEvidence(assignment).control.state,'RESTART_REQUIRED');
  }finally{await worker.stop();}
});

test('a missing Worker or expired assignment cannot commit the remaining update by itself',t=>{
  const f=fixture(t),q=f.queue();
  const {run,preview}=start(q,f.options);
  const m=q.claim('rog',f.workers.rog).task.manifest;
  f.advance(130000);
  q.tick();
  const {result,file}=resultFor(f,m,.25);
  assert.equal(q.result('rog',m.id,result,file).status,'accepted','durable completion can arrive after the lease');
  assert.equal(q.claim('rog',f.workers.rog).task,null);
  f.advance(preview.contract.missing_result.timeout_ms);
  q.tick();
  assert.equal(q.list()[0].status,'REJECTED_QUORUM');
  assert.equal(q.resultStatus('rog',m.id).status,'cancelled');
  assert.equal(q.list()[0].id,run.id);
  assert.equal(f.registry.get(f.expert.id).checkpoint.hash,m.parent);
});

test('app update invalidates the old runtime probe and checks the configured Python',async t=>{
  const dir=tmp('dev8-runtime-upgrade-'),python=path.join(dir,'fixture-python');
  fs.writeFileSync(python,'fixture');
  const probe=observed('cuda',python);
  fs.writeFileSync(path.join(dir,'state.json'),JSON.stringify({runtime:{python,backend:'cuda',probe:{...probe,sidecar:'0.3.0'},checked_app_version:'0.10.0-fusion.1.dev.7'},
    preflight:{ok:true,max_length:256,files_digest:official,backend:'cuda'},model:{files_digest:official},participation:false}));
  let count=0;
  const controller=createController({dir,sensorsEnabled:false,startSidecar:()=>({call(cmd){assert.equal(cmd,'probe');count++;return {promise:Promise.resolve(probe)};},stop:async()=>{}})});
  t.after(async()=>{await controller.shutdown();fs.rmSync(dir,{recursive:true,force:true});});
  const ready=await controller.boot();
  assert.equal(count,1);
  assert.equal(ready.runtime.checked_app_version,app.version);
  assert.equal(ready.runtime.verification.evidence.runtime.sidecar,FUSION_SIDECAR_VERSION);
  assert.equal(ready.preflight.files_digest,official);
  assert.equal(ready.runtime.loaded_evidence,null);
  assert.equal(JSON.parse(fs.readFileSync(path.join(dir,'state.json'),'utf8')).runtime.cuda_identity_check_version,1);
  assert.equal(checkedRuntimeProbe({...probe,executable:python+'-other'},{python,backend:'cuda',appVersion:app.version}),null);
  assert.throws(()=>assertLoadedRuntime({...ready.runtime.verification.evidence,fingerprint:'e'.repeat(64)},ready.runtime.verification.evidence),{code:'RUNTIME_MISMATCH'});
  await controller.boot();assert.equal(count,1);
});

test('additive v7 database upgrade keeps checkpoint, Validation and branch bytes and writes a backup',t=>{
  const f=fixture(t),q=f.queue();
  const e=q.preview(f.options).contract;
  const before=f.registry.get(f.expert.id);
  const measured={validation_sha256:'f'.repeat(64),checkpoint_sha256:e.parent,model_sha256:official,backend:'cuda',tokens:2,nll:1.5};
  f.registry.recordMeasurement(f.expert.id,before.version,measured);
  const branch=f.registry.clone(f.expert.id,before.version,{key:'audit',name:'Audit branch',training:{lr:.001},cursor_mode:'continue'});
  const priorKey=f.registry.publicKey,priorWeights=f.registry.cas.get(e.parent);
  f.registry.db.exec(`DROP TABLE fusion_expert_test_measurements_v1; DROP TABLE fusion_round_contracts_v1;
    DROP TABLE fusion_assignment_controls_v1; DROP TABLE fusion_training_receipts_v1; DROP TABLE fusion_step_telemetry_v1;
    DROP TABLE fusion_training_calibration_signatures_v1;`);
  const reopened=f.reopen();
  assert.equal(f.registry.publicKey,priorKey);
  assert.deepEqual(f.registry.cas.get(e.parent),priorWeights);
  assert.deepEqual(f.registry.get(branch.id).branch,branch.branch);
  const [version]=f.registry.versions(f.expert.id);
  assert.equal(version.measurements[0].nll,1.5);
  assert.deepEqual(version.test_measurements,[]);
  assert.deepEqual(reopened.list(),[]);
  const backups=path.join(f.dir,'fusion','backups');
  const [file]=fs.readdirSync(backups);
  assert.match(file,/^fusion-before-dev8-/);
  const backup=new DatabaseSync(path.join(backups,file),{readOnly:true});
  try{assert.equal(backup.prepare('SELECT hash FROM checkpoints WHERE expert=?').get(f.expert.id).hash,e.parent);}
  finally{backup.close();}
  const assignment=f.registry.signed({kind:'local-evaluation-only',split:'test',expert_id:f.expert.id,expert_version:before.version,
    checkpoint_sha256:e.parent,expected_tokens:2,rows_sha256:'9'.repeat(64)});
  const result=f.registry.recordTestMeasurement(f.expert.id,before.version,assignment,{split:'test',tokens:2,nll:1.4,rows_sha256:'9'.repeat(64)});
  assert.equal(verifyEnvelope(f.registry.exportTestMeasurement(result.id).receipt,priorKey).measurement.nll,1.4);
  assert.equal(f.registry.versions(f.expert.id)[0].measurements[0].nll,1.5);
  assert.equal(f.registry.get(f.expert.id).checkpoint.hash,e.parent);
});

test('renew diagnostics distinguish confirmed HTTP, timeout, transport, signature, lease and unknown errors',async()=>{
  const cases=[
    ['UNAVAILABLE','http',503,null,'UNAVAILABLE'],['RATE_LIMITED','http',429,null,'RATE_LIMITED'],
    ['UNAVAILABLE','transport',null,'ECONNRESET','TRANSPORT_ERROR'],['UNAVAILABLE','transport',null,'ETIMEDOUT','TIMEOUT'],
    ['BAD_SIGNATURE','http',401,null,'INVALID_SIGNATURE'],['LEASE_EXPIRED','http',410,null,'EXPIRED_LEASE'],['UNAVAILABLE','local',null,null,'UNKNOWN']
  ];
  const events=[],observed=createRenewObserver(e=>events.push(e),()=>{});
  for(const [code,source,status,errno,expected] of cases){
    assert.equal(renewCategory({code,source,status,errno}),expected);
    const e=new ComputeError(code,'PRIVATE_TEXT');
    e.rpc={source,status,errno,stage:'read',correlation_id:'cid'};
    await assert.rejects(observed('assignment',async()=>{throw e;}),{renewCategory:expected});
  }
  await observed('assignment',async()=>({correlation_id:'recovered'}));
  assert.equal(events.at(-1).retry_count,7);
  assert.ok(!JSON.stringify(events).includes('PRIVATE_TEXT'));
});
