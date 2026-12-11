// The network participants are the stock Coordinator and Worker in isolated profiles.
// The harness provisions synthetic data and observes their durable records.
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import {randomUUID} from 'node:crypto';
import {setTimeout as delay} from 'node:timers/promises';
import {DatabaseSync} from 'node:sqlite';
import assert from 'node:assert/strict';
import {lab} from '../rust04/lab.mjs';
import {rustWorker,workerConfig,testIdentity,sensors} from '../rust05/worker-lab.mjs';
import {tinyModel,PY_ROOT} from '../../../test/compute-helpers.mjs';
import {createCoordinatorService} from '../../../compute/coordinator/service.mjs';
import {openFusion} from '../../../compute/fusion/registry.mjs';
import {detectBase,buildExpert} from '../../../compute/fusion/builder.mjs';
import {createTensorFile} from '../../../compute/fusion/tensor-file.mjs';
import {createWorker} from '../../../compute/worker/worker.mjs';
import {createGovernor} from '../../../compute/governor/governor.mjs';
import {DEFAULT_POLICY} from '../../../compute/governor/policy.mjs';
import {startSidecar} from '../../../compute/worker/sidecar.mjs';
import {pairWithCoordinator} from '../../../compute/worker/pair.mjs';
import {createClient,pairingString} from '../../../compute/worker/client.mjs';
import {createIdentity,fileSecretBox} from '../../../compute/worker/identity.mjs';
import {checkedRuntimeProbe} from '../../../compute/fusion/runtime-evidence.mjs';
import {verifyJSON} from '../../../compute/protocol/sign.mjs';
import {sha256} from '../../../compute/protocol/hash.mjs';
import {startPhysicalManagedWorker} from '../../../scripts/lab/physical-managed-bootstrap.mjs';

const [coordinatorBin,workerBin,coordinator,implementation,output,fixture='smoke',privateBind,physicalConfig]=process.argv.slice(2);
assert.ok(['Node','Rust'].includes(coordinator)&&['Node','Rust'].includes(implementation));
assert.ok(['smoke','repeat-token','large-upload','withdraw-consent'].includes(fixture));
const withdrawConsent=fixture==='withdraw-consent';
const large=fixture==='large-upload'||withdrawConsent;
if(large)assert.ok(privateBind&&coordinator==='Rust'&&implementation==='Rust');
const physical=physicalConfig?JSON.parse(fs.readFileSync(physicalConfig,'utf8').replace(/^\uFEFF/,'')):null;
if(physical)assert.ok(large&&physical.local_ip===privateBind);
if(withdrawConsent)assert.equal(physical,null);
process.env.CUDA_VISIBLE_DEVICES='-1';
process.env.KVALAH_COMPUTE_TEST='1';
const extras={CUDA_VISIBLE_DEVICES:'-1',KVALAH_COMPUTE_TEST:'1'};
const root=fs.mkdtempSync(path.join(fs.realpathSync.native(os.tmpdir()),'kvalah-managed-matrix-'));
const profile=path.join(root,'lab'),local=path.join(root,'worker'),fusion=path.join(profile,'fusion');
const rt={python:process.env.KVALAH_COMPUTE_PYTHON,backend:'torch-cpu-test',model_dir:tinyModel(),variant_id:'cpu-test',
  appVersion:'v0.10.0-fusion.1.dev.8',profile_id:'tiny-test-ffa-r4',threads:1,extraEnv:extras};
const positive=fixture==='repeat-token';
const training={optimizer:'adamw',lr:positive?0.05:0.001,local_steps:positive?8:2,grad_accum:1,clip:1};
const expectedTokens=positive?48:37;
const result={coordinator,worker:implementation,fixture,execution:'synthetic tiny model, existing torch CPU Sidecar',
  physical:!!physical,commit:process.env.KVALAH_CANDIDATE_SHA??null,bind:privateBind?'private_ipv4':'loopback'};
let server,client,timer,db;
const report=()=>{if(output)fs.writeFileSync(output,JSON.stringify(result,null,2)+'\n');};
async function until(fn,description,ms=60000){
  const end=performance.now()+ms;
  while(performance.now()<end){const value=await fn();if(value)return value;await delay(350);}
  throw Error(description+' '+JSON.stringify(result.last));
}
try{
  assert.ok(rt.model_dir,'the specified Python needs torch, transformers and tokenizers');
  const initial=await lab(coordinatorBin,profile);
  await initial.stop();
  const catalog=createCoordinatorService({dir:path.join(profile,'coordinator'),evaluator:()=>rt});
  const registry=openFusion(fusion);
  let data,expert,authority=registry.publicKey;
  try{
    const model=await catalog.verifyModel({python:rt.python,model_dir:rt.model_dir});
    rt.files_digest=model.files_digest;
    catalog.coord.registerVariant({profile_id:rt.profile_id,variant_id:rt.variant_id,files_digest:rt.files_digest,provenance:'verified',
      manifest:{fixture:true,architecture:model.architecture,total_bytes:model.total_bytes}});
    let dataset={fixture:true};
    if(positive){
      const file=path.join(root,'repeat-token.jsonl');
      const rows=Array.from({length:40},(_,i)=>({id:'synthetic-'+i,group_id:'case-'+i,
        messages:[{role:'user',content:'What is the expected result for test case '+i+'?'},{role:'assistant',content:'test test test test test'}],
        source:'managed-cpu-lab',license:'CC0-1.0',domain:'qa',language:'en',quality_flags:['synthetic']}));
      fs.writeFileSync(file,rows.map(r=>JSON.stringify(r)).join('\n')+'\n');
      dataset={file,source:'managed-cpu-lab',provenance:'Generated independent fixture groups for the positive Quality Gate control'};
    }
    data=await catalog.importDataset({...dataset,dataset_id:'managed-tiny',revision:'1',profile_id:rt.profile_id,max_length:96,runtime:rt});
    const base=detectBase({...rt,architecture_ok:true});
    expert=registry.create({...buildExpert({model_id:base.id,key:'cpu_expert',name:'CPU fixture',
      kind:large?'ffn':'ffa-lora',...(large?{intermediate:8192}:{}),domain:'fixture',
      layers:[0],rank:4,alpha:8,training},base,catalog.coord.listDatasets().find(d=>d.id===data.id)),storage:'file'});
    registry.change(expert.id,'CREATED','PROVISIONING');
    const parent=path.join(root,'parent.safetensors');
    createTensorFile(parent,expert.tensors,(name,block)=>{for(let j=0;j<block.length;j++)block[j]=name.endsWith('.A')?((j%7)-3)/50:0;});
    registry.checkpointFile(expert.id,parent);registry.change(expert.id,'PROVISIONING','READY');
    result.parent=registry.get(expert.id).checkpoint.hash;
  }finally{registry.close();await catalog.close();}
  const probe=startSidecar({python:rt.python,threads:1,extraEnv:extras});
  try{rt.runtime_check={evidence:checkedRuntimeProbe(await probe.call('probe',{backend:rt.backend}).promise,rt),app_version:rt.appVersion,checked_at:Date.now()};}
  finally{await probe.stop(4000);}
  assert.ok(rt.runtime_check.evidence);
  let pairing,approve,device,preview,start,runId;
  const rust=coordinator==='Rust';
  if(rust){
    server=await lab(coordinatorBin,profile,{mode:'open',
      identity:{...initial.identity,...(privateBind?{bind_ip:privateBind}:{})},port:physical?.port??0});
    await server.command({op:'enable_fusion_training'});
    if(large)await server.command({op:'arm_training_transport_fixture'});
    pairing=pairingString({...server,code:(await server.command({op:'pair'})).code});
    approve=id=>server.command({op:'approve',device:id});
    device=id=>server.command({op:'device',device:id});
    runId=randomUUID();
  }else{
    server=createCoordinatorService({dir:path.join(profile,'coordinator'),evaluator:()=>rt});
    await server.start({bindIp:privateBind??'127.0.0.1',port:0});
    pairing=server.createPairing().pairing;approve=id=>server.coord.approveDevice(id);device=id=>server.coord.listDevices().find(d=>d.id===id);
  }
  let id,sample,recover,dropped=false;
  if(implementation==='Rust'){
    const keys=testIdentity();id=keys.device;
    const config={...workerConfig(rt.python,'auto',PY_ROOT),fusion_opt_in:false,fusion_model:{directory:path.resolve(rt.model_dir),files_digest:rt.files_digest,max_context:96}};
    // The Node lane uses one Sidecar thread. Set the same CPU budget for the Rust lab on CI hosts.
    config.policy.cpu_target_pct=5;
    assert.equal(config.data_path_bps,undefined);
    if(physical){
      result.bootstrap=startPhysicalManagedWorker(physical,{device:id,config,pairing});
      await until(async()=>{
        try{return await device(id);}
        catch(error){
          if(error.code!=='UNAUTHORIZED'||error.message!=='unknown device')throw error;
          return null;
        }
      },'physical Worker enrollment');
      sample=async()=>{const d=await device(id);return {ready:!!d?.capabilities?.preflight_ok,phase:d?.status?.state??null};};
    }else{
    client=await rustWorker(workerBin,local,{keys,config,pairing,fault:'after_commit'});
    sample=async()=>{const s=await client.sample();return {ready:s.ready,phase:s.phase,steps:s.optimizer_steps,invocations:s.training_invocations,
      accepted:s.accepted,committed:s.committed,reason:s.last_error,runtime_error:s.runtime_error,fault:s.injected_fault,
      download_renew_retries:s.download_renew_retries,journal_bytes:s.journal_bytes,artifact_bytes:s.staged_received_bytes,
      bytes_out:s.bytes_out,connected:s.connected,python_pid:s.python_pid,
      cancelled_uploads:s.fusion_upload_consent_cancellations};};
    recover=async()=>{
      const before=await sample();if(!before.fault)return false;
      assert.equal(before.fault,'after_commit');assert.equal(before.invocations,1);assert.equal(before.steps,training.local_steps);
      result.before_ack=before;
      await client.stop();
      client=await rustWorker(workerBin,local,{keys,config:{...config,
        python:'',fusion_model:{...config.fusion_model,directory:path.join(local,'missing-model')}}});
      dropped=true;return true;
    };
    }
  }else{
    const identity=await createIdentity(path.join(local,'identity'),fileSecretBox);id=identity.device_id;
    const link=await pairWithCoordinator({pairing,identity,alias:'Synthetic CPU Worker'});
    const governor=createGovernor({stateDir:local,policy:{...DEFAULT_POLICY,profile:'full',fusion_training:true,
      gpu_target_pct:25,cpu_target_pct:10,only_idle:false,only_ac:false,pause_on_games:false}});
    governor.setEnabled(true);const sensors=()=>governor.setSensors({ram_free_bytes:8*2**30});sensors();timer=setInterval(sensors,1000);timer.unref();
    client=createWorker({stateDir:local,identity,link,governor,runtime:rt,capabilities:()=>({backend:rt.backend,runtime:rt.runtime_check.evidence.runtime,
      runtime_version:'tiny-cpu-fixture',preflight_ok:true,preflight_max_length:96,runtime_check:rt.runtime_check,
      variants:[{profile_id:rt.profile_id,variant_id:rt.variant_id,files_digest:rt.files_digest}]}),
      startSidecar:opts=>startSidecar({...opts,threads:1,extraEnv:{...opts.extraEnv,...extras}}),
      makeClient:opts=>{const transport=createClient(opts);return Object.create(transport,{post:{value:async(route,...args)=>{
        const reply=await transport.post(route,...args);
        if(route.endsWith('/upload/complete')&&!dropped){dropped=true;throw Object.assign(Error('simulated loss after commit'),{code:'UNAVAILABLE'});}
        return reply;
      }}});}});client.start();
    sample=async()=>({phase:client.state.state,reason:client.state.reason,steps:client.state.metrics.optimizer_steps,accepted:client.state.metrics.tasks_accepted});
  }
  await approve(id);
  if(implementation==='Rust'&&!physical){
    await until(async()=>{const state=await sample();const d=await device(id);
      return state.ready&&state.invocations===0&&d?.capabilities?.backend==='mock'&&!d?.metrics?.fusion_opt_in;},'initial opt-out');
    await client.command({op:'fusion_consent',value:true});
    result.opt_in='confirmed locally';
  }
  const req={id:runId,expert_id:expert.id,dataset_id:data.id,workers:[id],rounds:1,epochs:1,token_budget:2048,partition:'full',adaptive:false,allow_waiting:false};
  if(rust){
    preview=()=>server.command({op:'fusion_training_preview',request:req});
    start=p=>server.command({op:'start_fusion_training',request:req,approved:p.contract_sha256});
  }else{
    const n={expert_id:expert.id,dataset_id:data.id,model_sha256:rt.files_digest,devices:[id],quorum:1,share_train:true,require_runtime:true,
      rounds:1,epochs:1,supervised_token_budget:2048,adaptive_steps:false,partition:'full'};
    preview=()=>server.previewFusion(n);
    start=p=>server.startFusion({...n,preview_id:p.preview_id,preview_sha256:p.contract_sha256});
  }
  const eligible=await until(async()=>{
    result.last={worker:await sample()};
    const d=await device(id);
    result.last.heartbeat={preflight:d?.capabilities?.preflight_ok,backend:d?.capabilities?.backend,opt_in:d?.metrics?.fusion_opt_in};
    if(!d?.capabilities?.runtime_check?.evidence)return false;
    try{const p=await preview(),slot=Array.isArray(p.slots[0])?p.slots[0][0]:p.slots[0];
      result.last.admission=slot.decision?.code??slot.code;return result.last.admission==='ELIGIBLE'&&p;
    }catch(e){result.last.admission=e.code+' '+e.message;return false;}
  },'Worker admission');
  result.admission='ELIGIBLE';result.runtime=(await device(id)).capabilities.runtime_check.evidence;
  const initialSession=physical||withdrawConsent?(await device(id)).session_id:null;
  const running=await start(eligible);runId=runId??running.id;
  const deliveryStarted=performance.now();
  result.started_at_ms=Date.now();
  let lastTraceAt=deliveryStarted,lastProgressAt=deliveryStarted,previousTrace='';
  if(!rust)db=new DatabaseSync(path.join(fusion,'fusion.sqlite'),{readOnly:true});
  const read=()=>db.prepare('SELECT id,status,config FROM runs WHERE expert=? ORDER BY created DESC LIMIT 1').get(expert.id);
  await until(async()=>{
    if(rust)await server.command({op:'tick'});
    const row=rust?await server.command({op:'fusion_training_evidence',id:runId}):read();
    const worker=await sample();result.last={worker,status:row?.status,leases:rust?row.assignments.map(a=>({state:a.state,steps:a.steps.length})):
      db.prepare('SELECT state,progress FROM leases WHERE run=?').all(row?.id??'')};
    if(withdrawConsent&&performance.now()-lastTraceAt>=2000){
      lastTraceAt=performance.now();
      const trace=await server.command({op:'training_transport_observations'});
      const progress=JSON.stringify([
        trace.downloads.length,trace.uploads.length,worker.steps,worker.cancelled_uploads,row?.status,worker.committed
      ]);
      if(progress!==previousTrace){
        lastProgressAt=lastTraceAt;
        previousTrace=progress;
      }
      result.observed_transfer={downloads:trace.downloads.length,uploads:trace.uploads.length,
        last_progress_ms:Math.round(lastProgressAt-deliveryStarted)};
      assert.ok(lastTraceAt-lastProgressAt<90000,'no new transfer or computation progress for 90 seconds');
    }
    if(physical&&row?.assignments.length){
      const latest=row.assignments.at(-1);
      if(!result.signed_synthetic_assignment){
        assert.ok(verifyJSON(row.coordinator_signing_key,latest.assignment.manifest,latest.assignment.signature));
        result.signed_synthetic_assignment={envelope:latest.assignment,coordinator_public_key:row.coordinator_signing_key};
      }
      if(latest.state==='expired'){
        result.lease_expired_at_ms??=Date.now();
      }
      if(['restart_required','cancelled'].includes(latest.state)){
        result.transport=await server.command({op:'training_transport_observations'});
        result.delivery_wall_ms=performance.now()-deliveryStarted;
        throw Error('physical assignment entered '+latest.state+' before output');
      }
    }
    if(withdrawConsent&&!result.consent_recovery&&worker.phase==='UPLOADING'&&worker.bytes_out>=256*2**10){
      assert.equal(worker.invocations,1);
      // Observe the first PUT before its paced 256 KiB body can finish.
      await delay(180);
      await client.command({op:'fusion_consent',value:false});
      const stopped=await until(async()=>{
        const state=await sample();
        return state.connected&&state.cancelled_uploads===1&&state;
      },'in-flight upload interrupted by local consent withdrawal',3000);
      assert.equal(stopped.invocations,worker.invocations);
      assert.equal(stopped.steps,worker.steps);
      assert.equal(stopped.journal_bytes,worker.journal_bytes);
      assert.equal(stopped.committed,0);
      const paused=await server.command({op:'training_transport_observations'});
      assert.deepEqual(paused.uploads,[]);
      assert.ok(initialSession);
      assert.equal((await device(id)).session_id,initialSession);
      await client.command({op:'fusion_consent',value:true});
      result.consent_recovery={cancelled_pending_put:true,journal_bytes:stopped.journal_bytes,
        preserved_live_session:true,optimizer_steps:stopped.steps};
      return false;
    }
    if(recover&&!dropped&&await recover())return false;
    const delivered=(physical||dropped&&worker.accepted===1)&&['EVALUATING','VALIDATED','REJECTED_QUALITY'].includes(row?.status);
    if(delivered&&dropped&&implementation==='Rust'&&!physical){
      assert.equal(worker.ready,false);
      assert.equal(worker.python_pid,null);
      assert.equal(worker.runtime_error,'SETUP_REQUIRED');
      assert.equal(worker.invocations,0);
      assert.equal(worker.steps,0);
      result.delivery_only_reopen={runtime_error:worker.runtime_error,python_pid:worker.python_pid,steps:worker.steps,
        accepted:worker.accepted,committed:worker.committed};
    }
    return delivered&&(!withdrawConsent||worker.committed===1);
  // This combined diagnostic interrupts a PUT and watches a durable restart.
  // Its observer uses the existing 480-second physical fixture budget.
  },'durable delivery',physical||withdrawConsent?480000:large?240000:100000);
  result.delivery_wall_ms=performance.now()-deliveryStarted;
  if(large){
    const observed=await server.command({op:'training_transport_observations'});
    assert.equal(observed.renew_failure,true);
    assert.ok(observed.renewals_after_failure>0);
    assert.equal(observed.releases,0);
    assert.equal(observed.lost_upload_ack,true);
    if(!physical)assert.equal(result.before_ack.download_renew_retries,1);
    const trace=(await server.command({op:'fusion_training_evidence',id:runId})).assignments[0];
    assert.ok(trace);
    const checkpoint=trace.assignment.manifest.artifacts.find(artifact=>artifact.kind==='expert');
    const train=trace.assignment.manifest.artifacts.find(artifact=>artifact.kind==='train');
    assert.equal(checkpoint.chunk_bytes,512*2**10);
    const expected=[...checkpoint.parts,...train.parts].map(part=>[part.sha256,part.bytes]);
    assert.deepEqual(observed.downloads,expected);
    const offered=observed.uploads.map(([index,bytes])=>{assert.ok(bytes>0&&bytes<=512*2**10);return index;});
    assert.deepEqual(offered,[...offered.keys()]);
    const bytes=observed.uploads.reduce((total,[,count])=>total+count,0);
    assert.ok(bytes>4*2**20);
    if(!physical)assert.equal(bytes,result.before_ack.journal_bytes);
    result.transport={...observed,network:'automatic',uploaded_bytes:bytes,acknowledged_parts:offered.length};
  }
  if(withdrawConsent){
    assert.ok(result.consent_recovery);
    assert.equal(result.before_ack.steps,result.consent_recovery.optimizer_steps);
    assert.equal((await sample()).committed,1);
    result.consent_recovery.local_committed_after_restart=true;
  }
  if(physical){
    assert.ok(initialSession);
    const replacement=await until(async()=>{
      const state=await device(id);
      return state.session_id&&state.session_id!==initialSession ? state.session_id : null;
    },'physical Worker reopens its registered session after the lost commit ACK');
    result.session_recovery={registration_preserved:true,
      initial_sha256:sha256(initialSession),replacement_sha256:sha256(replacement)};
    dropped=true;
  }
  if(rust){
    authority=(await server.command({op:'fusion_training_evidence',id:runId})).coordinator_signing_key;
    const config={python:rt.python,python_root:path.resolve(PY_ROOT),model_dir:rt.model_dir,app_version:rt.appVersion,
      policy:workerConfig(rt.python).policy,sensors:sensors(),consent:true,
      unix_guard:process.platform==='win32'?null:path.resolve(workerBin)};
    const checked=await server.command({op:'finish_cpu_validation',id:runId,config});
    assert.ok(verifyJSON(checked.public_key,checked.attestation.record,checked.attestation.signature));
    const replay=await server.command({op:'finish_cpu_validation',id:runId,config});
    assert.deepEqual(replay.attestation,checked.attestation);
    assert.deepEqual(replay.round.assessment,checked.round.assessment);
    result.validation_attestation=checked.attestation;
    await server.stop();server=null;
    db=new DatabaseSync(path.join(fusion,'fusion.sqlite'),{readOnly:true});
  }
  const row=read();runId=row.id;
  const leases=db.prepare('SELECT * FROM leases WHERE run=?').all(runId);
  assert.equal(leases.length,1);const lease=leases[0];
  assert.equal(lease.state,'committed');
  const assignment=JSON.parse(lease.manifest);
  assert.ok(verifyJSON(authority,assignment.manifest,assignment.signature));
  const signed=db.prepare('SELECT * FROM fusion_training_receipts_v1 WHERE assignment=?').get(lease.id);
  assert.ok(signed);const receipt=JSON.parse(signed.envelope);
  assert.ok(verifyJSON(signed.public_key,receipt.record,receipt.signature));
  result.synthetic_evidence={assignment,coordinator_public_key:authority,worker_receipt:receipt,worker_public_key:signed.public_key};
  assert.equal(receipt.record.parent_sha256,result.parent);
  assert.equal(receipt.record.train_sha256,assignment.manifest.artifacts.find(a=>a.kind==='train').sha256);
  assert.equal(receipt.record.runtime.fingerprint,result.runtime.fingerprint);
  assert.equal(receipt.record.steps,training.local_steps);assert.equal(receipt.record.supervised_tokens,expectedTokens);
  assert.equal(receipt.record.round_contract_sha256,eligible.contract_sha256);
  const versions=db.prepare('SELECT version,hash,frozen,parent FROM checkpoints WHERE expert=? ORDER BY version').all(expert.id);
  assert.equal(versions.length,2);assert.equal(versions[1].parent,result.parent);assert.equal(versions[1].frozen,versions[0].frozen);
  const steps=db.prepare('SELECT record FROM fusion_step_telemetry_v1 WHERE assignment=? ORDER BY step').all(lease.id).map(v=>JSON.parse(v.record));
  assert.equal(steps.length,training.local_steps);assert.equal(steps.reduce((s,e)=>s+e.supervised_tokens,0),expectedTokens);
  if(recover){assert.equal((await sample()).invocations,0);assert.equal((await sample()).steps,0);}
  const wire=rust?db.prepare('SELECT wire_sha256,envelope FROM kvalah_rust_fusion_receipt_bytes_v1 WHERE assignment=?').get(lease.id):null;
  if(withdrawConsent)assert.ok(wire,'exact signed Rust receipt bytes are required');
  if(wire){
    const raw=Buffer.from(wire.envelope);
    assert.equal(sha256(raw),wire.wire_sha256);
    assert.deepEqual(JSON.parse(raw),receipt);
    if(withdrawConsent)result.synthetic_evidence.worker_receipt_wire_b64=raw.toString('base64');
  }
  const meta={dataset:data.id,expert_id:expert.id,checkpoint:versions[1].hash,control_model:rt.files_digest};
  Object.assign(result,{managed_delivery:'PASS',signed_receipt_sha256:signed.sha256,wire_sha256:wire?.wire_sha256,
    steps,exact_tokens:expectedTokens,frozen_a:versions[1].frozen,lineage:versions,lost_ack_recovered:dropped,work:meta});
  if(!rust){await until(()=>{const row=read();result.last={status:row.status};return ['VALIDATED','REJECTED_QUALITY'].includes(row.status);},'Node Quality Gate',65000);}
  result.round_status=read().status;
  result.quality=JSON.parse(read().config).lastEvaluated??null;
  result.accepted_cursor=JSON.parse(read().config).acceptedPosition??null;
  assert.equal(result.quality.passed,result.round_status==='VALIDATED');
  assert.ok(Number.isFinite(result.quality.control_nll)&&Number.isFinite(result.quality.candidate_nll));
  assert.equal(result.accepted_cursor.index,result.quality.passed?training.local_steps:0);
  if(!large)assert.equal(result.quality.passed,positive);
  delete result.last;report();console.log('Managed receipt verified',coordinator,implementation,result.round_status);
}catch(e){result.error=e.message;report();throw e;}
finally{
  clearInterval(timer);db?.close();
  try{await client?.stop();}finally{if(coordinator==='Rust')await server?.stop();else await server?.close();}
  if(path.dirname(fs.realpathSync.native(root))===fs.realpathSync.native(os.tmpdir())&&path.basename(root).startsWith('kvalah-managed-matrix-')){
    fs.rmSync(root,{recursive:true,force:true,maxRetries:6});
  }
}
