import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {createHash, createPublicKey, createPrivateKey, randomUUID} from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import {createCoordinator} from '../../../compute/coordinator/coordinator.mjs';
import {buildDataset, parseJSONL} from '../../../compute/datasets/engine.mjs';
import {buildExpert, detectBase} from '../../../compute/fusion/builder.mjs';
import {openFusion} from '../../../compute/fusion/registry.mjs';
import {createTensorFile} from '../../../compute/fusion/tensor-file.mjs';
import {PINNED} from '../../../compute/registry.mjs';
import {canonicalJSON, hashJSON, sha256} from '../../../compute/protocol/hash.mjs';
import {getProfile, schemaHash} from '../../../compute/protocol/schema.mjs';
import {newKeyPair, verifyJSON} from '../../../compute/protocol/sign.mjs';
import {createClient} from '../../../compute/worker/client.mjs';
import {pairWithCoordinator} from '../../../compute/worker/pair.mjs';
import {FIXTURE, jsTokenizer, PY_ROOT} from '../../../test/compute-helpers.mjs';
import {tempDir} from '../../../test/helpers.mjs';
import {eventually, keys} from '../rust04/lab.mjs';
import {rustWorker, sensors, testIdentity, workerConfig} from '../rust05/worker-lab.mjs';
import {startNative} from '../rust07completion/http-client.mjs';

const [desktop,workerBin,output,python=process.env.KVALAH_COMPUTE_PYTHON]=process.argv.slice(2);
assert.ok(desktop&&workerBin&&output&&python);
const directory=await tempDir('kvalah-implementation-c-');
const data=path.join(directory,'desktop'), modelDir=path.join(directory,'tiny');
const owner=keys(), local=testIdentity(), GiB=2**30;
const sample=()=>({...sensors(),idle_s:1200,ram_available_bytes:10*GiB,vram_total_bytes:12*GiB,
  vram_used_bytes:4*GiB,temperature_c:52});
const format={format:'kvalah-desktop-cpu-fixture/1',...owner,worker:{device:local.device,signer:local.pkcs8,python:path.resolve(python),sensors:sample()}};
const source='ministral3b-ffa-r8-v1', pin=PINNED[source]['cuda-nf4'];
const fakeBackbone=sha256('loopback protocol fixture, never attached to a physical CUDA device');
const fakeTokenizer=sha256('synthetic tokenizer');
const fingerprint=createHash('sha256').update('tekken.json\0').update(Buffer.from(fakeTokenizer,'hex')).digest('hex');
const files=[{path:'synthetic-model.tensor',size:32,sha256:sha256('synthetic conversion output')}];
const variant={format:'kvalah-mlx-conversion/1',profile_id:source,variant_id:'mlx-4bit',files_digest:hashJSON(files),
  schema_hash:schemaHash(getProfile(source)),source:{status:'official_revision_verified',...pin,
    repo:pin.source_repo,revision:pin.source_revision,files:[{path:'tekken.json',sha256:fakeTokenizer}]},
  conversion:{status:'local_attestation',publisher_signed:false,admin_reviewed:true,output_files:files,
    manifest_sha256:sha256('synthetic manifest'),quantization:{mode:'affine',bits:4,group_size:64}}};
const proof={status:'FAIL',scope:'Rust Desktop; existing tiny Torch CPU Sidecar and separate signed loopback protocol fixture',platform:process.platform,
  executable_sha256:sha256(await fs.readFile(desktop)),routes:{}};
let app, worker, client, port;
const p='/api/compute/v2/', alias='/api/compute/';
const req=async(name,input,{base=p,error,timeout=45000}={})=>{
  const reply=await app.api(base+name,input,{timeout});
  if(error)assert.equal(reply.body.code,error,name+': '+JSON.stringify(reply.body).slice(0,800));
  else assert.equal(reply.status,200,name+': '+JSON.stringify(reply.body).slice(0,800));
  return reply.body;
};
const call=async(name,args,options)=>req('fusion/'+name,args,options);
const done=(name,facts)=>{proof.routes['fusion/'+name]={positive:true,...facts};console.log('PASS',name);};
const start=()=>startNative(desktop,{data,env:{KVALAH_NATIVE_COMPUTE_FIXTURE:'1',CUDA_VISIBLE_DEVICES:'-1'}});
const signKey=createPublicKey(createPrivateKey({key:Buffer.from(owner.signer,'base64'),format:'der',type:'pkcs8'}))
  .export({format:'der',type:'spki'}).toString('base64');
try{
  for(const folder of [data,path.join(directory,'workspace')])await fs.mkdir(folder);
  await fs.writeFile(path.join(data,'compute-rust-fixture.json'),JSON.stringify(format));
  const tiny=spawnSync(python,[path.join(PY_ROOT,'tests','tiny.py'),modelDir,FIXTURE],{encoding:'utf8',windowsHide:true,
    timeout:90000,env:{...process.env,CUDA_VISIBLE_DEVICES:'-1',PYTHONDONTWRITEBYTECODE:'1',PYTHONPATH:PY_ROOT}});
  assert.equal(tiny.status,0,tiny.stderr);
  app=await start();
  await req('feature',{enabled:true});
  port=(await req('lab/start',{port:0})).lab.info.port;
  await req('fusion-feature',{enabled:true});
  const invitation=await req('lab/pairing',{alias:'Local evaluator'});
  const paired=await req('link/pair',{pairing:invitation.pairing});
  await req('consent/accept',{project_id:owner.project,text_revision:paired.consent.text.text_revision});
  await req('lab/approve',{id:local.device});
  await req('runtime',{python:path.resolve(python),backend:'torch-cpu-test'});
  const setup=await req('model',{model_dir:modelDir,variant_id:'cpu-test'});
  await req('preflight',{max_length:256});
  await req('lab/register-model',{});
  const dataset=await req('lab/import-dataset',{fixture:true,dataset_id:'native-cpu',revision:'1'});
  const builder=await call('inputs');
  const detected=detectBase({...setup.model,model_dir:modelDir});
  assert.deepEqual(builder.model,detected);
  assert.equal(builder.datasets[0].manifest_hash,dataset.manifest_hash);
  const guiDraft={model_id:detected.id,dataset_id:dataset.id,kind:'ffa-lora',layers:[0],rank:4,
    key:'cpu_version',name:'CPU validation',domain:'Synthetic',training:{optimizer:'adamw',lr:.001,local_steps:2,grad_accum:1,clip:1}};
  await app.stop();
  app=null;

  const labRoot=path.join(data,'compute-rust-lab');
  const seed=createCoordinator({dir:path.join(labRoot,'coordinator')});
  let independent;
  try{
    independent=await buildDataset({rows:parseJSONL(await fs.readFile(FIXTURE,'utf8')).rows,datasetId:'synthetic-eval',revision:'1',
      profileId:source,maxLength:256,tokenizer:async(...args)=>({...await jsTokenizer(...args),tokenizer_hash:fingerprint})});
    seed.registerDataset(independent.manifest,independent.shards);
    seed.registerVariant({profile_id:source,variant_id:'cuda-nf4',files_digest:fakeBackbone,provenance:'verified',
      manifest:{pinned:pin,provenance_check:{verified:true,repo:pin.source_repo,revision:pin.source_revision},
        architecture:{hidden_size:3072,intermediate_size:8192,vocab_size:32000},total_bytes:1_000_000_000}});
    seed.db.prepare('INSERT INTO model_variants VALUES (?,?,?,?,?,?)')
      .run(source,'mlx-4bit',variant.files_digest,'locally_attested',canonicalJSON({local_conversion:variant}),1);
  }finally{seed.close();}
  const registry=openFusion(path.join(labRoot,'fusion'));
  let expert;
  try{
    const initial=registry.create(buildExpert(guiDraft,detected,builder.datasets[0]));
    registry.change(initial.id,'CREATED','PROVISIONING');
    const checkpoint=path.join(directory,'parent.safetensors');
    createTensorFile(checkpoint,initial.tensors,(name,values)=>{for(let i=0;i<values.length;i++)values[i]=name.endsWith('.A')?((i%11)-5)/50:0;});
    registry.checkpoint(initial.id,await fs.readFile(checkpoint));
    registry.change(initial.id,'PROVISIONING','READY');
    expert=registry.get(initial.id);
  }finally{registry.close();}

  app=await start();
  await req('lab/start',{port});
  for(const name of ['inputs','control','evaluation-preview','memory-preflight','recommend','version-evaluate']){
    for(const base of name==='inputs'?[p]:[p,alias]){
      const response=await app.api(base+'fusion/'+name,name==='inputs'?undefined:{},{headers:{'X-Local-Token':'forbidden'}});
      assert.equal(response.status,403);
    }
  }
  const current=await call('inputs');
  assert.deepEqual(current.model,detected);
  assert.equal(current.datasets.length,1);
  done('inputs',{exact_node_architecture_and_tokenizer:true,filtered_dataset:true});
  const runtime=setup.runtime.verification;
  const cpu=newKeyPair(),cpuId='dev-'+'1'.repeat(32);
  const identity={device_id:cpuId,private_key:cpu.privateKey,public_key:cpu.publicKey};
  const cpCaps={backend:'torch-cpu-test',fusion_reliable_v1:true,preflight_ok:true,preflight_max_length:256,
    runtime:runtime.runtime,runtime_check:{evidence:runtime,app_version:runtime.runtime.kvalah,checked_at:Date.now()},
    variants:[{profile_id:'tiny-test-ffa-r4',variant_id:'cpu-test',files_digest:detected.id}]};
  const pairing=(await req('lab/pairing',{})).pairing;
  const conn=await pairWithCoordinator({pairing,identity,alias:'Synthetic CPU admission',capabilities:cpCaps});
  await req('lab/approve',{id:cpuId});
  client=createClient({...conn,identity});
  await client.syncTime();
  const session=(await client.post('/v2/devices/session',{})).session_id;
  await client.post('/v2/devices/heartbeat',{session_id:session,capabilities:cpCaps,status:{state:'IDLE',eligible:true},metrics:{
    ram_available_bytes:8*GiB,ram_sample_age_ms:0,fusion_transport_age_ms:0,fusion_ram_reserve_bytes:GiB,fusion_cache_bytes:GiB,traffic_remaining:GiB,
    fusion_opt_in:1,fusion_duty_pct:25,fusion_cpu_target_pct:50}});
  for(const base of [p,alias]){
    await call('recommend',{...guiDraft,rank:0},{base,error:'INVALID_SCHEMA'});
    const {recommendation}=await call('recommend',guiDraft,{base});
    assert.equal(recommendation.rank,4);
    assert.equal(recommendation.devices[0].device_id,cpuId);
  }
  done('recommend',{two_paths:true,original_rank_admitted:true,admission_from_signed_heartbeat:true});

  const params={preview_id:randomUUID(),expert_id:expert.id,dataset_id:dataset.id,model_sha256:detected.id,devices:[cpuId],quorum:1,
    rounds:1,epochs:1,supervised_token_budget:1000,partition:'full',sampling:'sequential'};
  const before=await call('expert/history',{id:expert.id});
  const training=await call('preview',params);
  assert.equal(training.contract.slots[0].device_id,cpuId);
  assert.equal((await call('preview',params,{base:alias})).contract_sha256,training.contract_sha256);
  assert.deepEqual(await call('expert/history',{id:expert.id}),before);
  await call('start',{...params,preview_sha256:training.contract_sha256},{error:'CONSENT_REQUIRED'});
  await call('start',{...params,share_train:true,preview_sha256:'0'.repeat(64)},{error:'STALE'});
  const running=await call('start',{...params,share_train:true,preview_sha256:training.contract_sha256});
  assert.equal(running.status,'RUNNING');
  assert.equal((await call('control',{id:running.id,action:'pause'})).status,'PAUSED');
  assert.equal((await call('control',{id:running.id,action:'resume'},{base:alias})).status,'RUNNING');
  assert.equal((await call('control',{id:running.id,action:'stop'})).status,'STOPPED');
  await call('control',{id:running.id,action:'resume'},{base:alias,error:'INVALID_TRANSITION'});
  assert.equal((await call('training-evidence',{id:running.id})).assignments.length,0);
  done('control',{two_paths:true,persistent_pause_resume_stop:true,training_preview_idempotent:true,cursor_unchanged:true,no_training:true});

  for(const [split,base] of [['validation',p],['test',alias]]){
    const measured=await call('version-evaluate',{id:expert.id,version:1,split},{base,timeout:95000});
    assert.equal(measured.optimizer_steps,0);
    assert.equal(measured.tokens,dataset.manifest.tokens_by_split[split].supervised);
    assert.equal(measured.checkpoint_sha256,expert.checkpoint.hash);
    if(split==='test'){
      const evidence=await call('test-evidence',{id:measured.id});
      assert.ok(verifyJSON(signKey,evidence.assignment.manifest,evidence.assignment.signature));
      assert.ok(verifyJSON(signKey,evidence.receipt.manifest,evidence.receipt.signature));
    }
  }
  await call('version-evaluate',{id:expert.id,version:0},{error:'INVALID_SCHEMA'});
  const after=await call('expert/history',{id:expert.id});
  assert.deepEqual(after.versions[0].train_cursor,before.versions[0].train_cursor);
  done('version-evaluate',{two_paths:true,actual_cpu_forward:true,validation_and_test:true,test_signature:true,cursor_unchanged:true});

  const remote=testIdentity(),cfg=workerConfig(python,'auto',PY_ROOT);
  cfg.capacity={...cfg.capacity,ram_bytes:10*GiB,vram_bytes:8*GiB,gpu_slots:1};
  const evidence={protocol:1,backend:'cuda',fingerprint:sha256('synthetic CUDA IPC only'),
    runtime:{os:process.platform,os_version:'fixture',python:'3.12.10',mlx:null,torch:'synthetic-fixture',sidecar:'0.4.0',kvalah:cfg.app_version}};
  worker=await rustWorker(workerBin,path.join(directory,'mock-evaluation'),{keys:remote,config:cfg,pairing:(await req('lab/pairing',{})).pairing,sample,
    evaluationFixture:{model:fakeBackbone,source_repo:pin.source_repo,source_revision:pin.source_revision,
      dataset:hashJSON(independent.manifest),runtime:evidence}});
  await req('lab/approve',{id:remote.device});
  const target={device_id:remote.device,backend:'cuda',dataset_id:'synthetic-eval@1',evaluation_mode:'bare',split:'validation'};
  await eventually(async()=>{
    await worker.sample();
    try{return (await call('evaluation-preview',{...target,operation:'preflight'})).admission.code===null;}
    catch(error){proof.last_preview=String(error);return false;}
  },'signed evaluation Worker ready',45000);
  const list=await call('evaluation-runs');
  for(const base of [p,alias]){
    const planned=await call('evaluation-preview',{...target,operation:'evaluate'},{base});
    const {signature,...record}=planned;
    assert.ok(verifyJSON(signKey,record,signature));
    assert.equal(record.expected_rows,independent.manifest.split_counts.validation);
    assert.equal(record.expected_supervised_tokens,independent.manifest.tokens_by_split.validation.supervised);
  }
  assert.deepEqual(await call('evaluation-runs'),list);
  done('evaluation-preview',{two_paths:true,immutable:true,signature:true,exact_tokens:true});
  for(const base of [p,alias]){
    const pre=await call('memory-preflight',target,{base});
    const accepted=await eventually(async()=>{
      await worker.sample();
      const evidence=await call('evaluation-export',{id:pre.id});
      return evidence.run.result?.status==='CALIBRATED'&&evidence;
    },'calibration receipt from Rust Worker',65000);
    const record=accepted.attempts[0];
    assert.ok(verifyJSON(accepted.worker_signing_key,record.receipt.record,record.receipt.signature));
    const calibration=accepted.run.result.calibration_id;
    assert.ok((await call('evaluation-trust',{id:calibration,trusted:true})).trusted_at);
  }
  await call('memory-preflight',{}, {error:'RUNTIME_REQUIRED'});
  done('memory-preflight',{two_paths:true,remote_evaluation_calibration:true,synthetic_peaks:true,signature_and_trust:true,
    local_native_mlx_training_preflight:'NOT RUN'});
  delete proof.last_preview;
  proof.status='PASS';
}catch(error){
  proof.error=error.stack;
  proof.desktop_log=app?.log();
  throw error;
}finally{
  await fs.writeFile(output,JSON.stringify(proof,null,2)+'\n');
  client?.close();
  if(worker)await worker.stop();
  if(app)await app.stop();
  await fs.rm(directory,{recursive:true,force:true,maxRetries:4,retryDelay:100});
}
