import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';
import {createCoordinator} from '../../../compute/coordinator/coordinator.mjs';
import {buildDataset,parseJSONL} from '../../../compute/datasets/engine.mjs';
import {canonicalJSON,hashJSON} from '../../../compute/protocol/hash.mjs';
import {FIXTURE,jsTokenizer} from '../../../test/compute-helpers.mjs';
import {tempDir} from '../../../test/helpers.mjs';
import {eventually,keys} from '../rust04/lab.mjs';
import {testIdentity,sensors} from '../rust05/worker-lab.mjs';
import {startNative} from '../rust07completion/http-client.mjs';
import {acquireLocalOwnership} from '../../desktop/ownership.mjs';

const [binary,report,pythonArgument=process.env.KVALAH_COMPUTE_PYTHON]=process.argv.slice(2);
assert.ok(binary&&report&&pythonArgument);
process.env.KVALAH_COMPUTE_TEST='1';
const route='/api/compute/v2/';
const home=await tempDir('kvalah-implementation-a-');
const data=path.join(home,'data');
const model=path.join(home,'existing-model');
const assets=path.join(home,'public-fixture-assets');
const SHA=bytes=>createHash('sha256').update(bytes).digest('hex');
const identity=keys(),worker=testIdentity(),profile='tiny-test-ffa-r4';
const evidence={status:'FAIL',scope:'isolated Native Rust Desktop, pinned loopback KC2, synthetic CPU/mock',platform:process.platform,
  executable_sha256:SHA(await fs.readFile(binary)),routes:{}};
let app,oracle;
const fixtureEnv={KVALAH_NATIVE_COMPUTE_FIXTURE:'1',CUDA_VISIBLE_DEVICES:'-1',KVALAH_ADMISSION_TRACE:'1'};
const expect=async(id,input,code)=>{
  const reply=await app.api(route+id,input);
  if(code) assert.equal(reply.body.code,code,`${id} ${JSON.stringify(reply.body)}`);
  else assert.equal(reply.status,200,`${id} ${JSON.stringify(reply.body)}`);
  return reply.body;
};
const proof=(id,details)=>{
  evidence.routes[id]={positive:true,...details};
  console.log('PASS',id);
};
const get=()=>expect('state');
const active=async()=>eventually(async()=>{
  const view=await get();
  return view.link?.device_state==='active'&&view.worker?.runtime_ready&&view;
},'signed active Worker heartbeat');

async function waitForPreparation(expectation, description){
  const trace=evidence.preparation??=[];
  let previous;
  return eventually(async()=>{
    const view=await get();
    const {phase,status,reason,bytes,total_bytes}=view.preparation??{};
    const state={expectation,phase,status,reason,bytes,total_bytes,
      offer_kind:view.download_offer?.kind,offer_bytes:view.download_offer?.bytes,
      connected:view.link?.connected,registration:view.link?.device_state,
      worker_state:view.worker?.state,worker_error:view.worker?.last_error,
      runtime_error:view.worker?.runtime_error,participation:view.participation};
    const observed=JSON.stringify(state);
    if(observed!==previous){
      previous=observed;
      trace.push({at_ms:Math.round(performance.now()),...state});
      console.log('PREPARATION',observed);
    }
    const offered=status==='blocked'&&reason==='DOWNLOAD_APPROVAL'&&view.download_offer;
    if(expectation==='offer'?offered:status==='ready') return view;
    assert.ok(!['blocked','waiting','cancelled'].includes(status),description+' ended at '+observed);
    return null;
  },description,60000);
}

async function planTest(dataset,experimentTag){
  const id=`${dataset.manifest.dataset_id}@${dataset.manifest.revision}`;
  const ds=oracle.listDatasets().find(value=>value.id===id)??oracle.registerDataset(dataset.manifest,dataset.shards);
  const exp=oracle.createExperiment({preset:'smoke',name:experimentTag,profile_id:profile,variants:['mock'],
    dataset_id:ds.id,seed:experimentTag.endsWith('revocation')?43:42,local_steps:1,rounds:1,
    eval:{initial:false,final:false,every:0},quorum:{mode:'all',min:1,target:1}});
  oracle.startExperiment(exp.id);
  const parent=oracle.latestCheckpoint(exp.id).hash;
  const assigned=oracle.db.prepare('select * from assignments where experiment_id=?').get(exp.id);
  const slots=[{slot:0,worker:worker.device,shard:assigned.rows_sha,mask_checksum:assigned.mask_checksum,
    row_ids:JSON.parse(assigned.row_ids),train_indices:[0],tokens:assigned.expected_tokens,steps:1}];
  const contract={id:exp.id,parent,dataset_id:ds.id,dataset_sha256:hashJSON(dataset.manifest),context:256,
    cursor:{epoch:0,index:0},next_cursor:{epoch:0,index:1},slots,quorum:{...exp.config.quorum,min_tokens:0}};
  for(const [kind,bytes,hash] of [['dataset',Buffer.from(canonicalJSON(dataset.manifest)),contract.dataset_sha256],
    ['checkpoint',oracle.cas.get(parent),parent],['assignment',oracle.cas.get(assigned.rows_sha),assigned.rows_sha]]){
    assert.equal((await expect('lab/import-artifact',{kind,content:bytes.toString('base64')})).sha256,hash);
  }
  const approval=await expect('lab/dry-run',{contract});
  assert.equal(approval.digest,hashJSON(contract));
  await expect('lab/create',{plan:{id:exp.id,run_id:exp.run_id,config:exp.config,variant:'mock',model_digest:null,contract,confirmed_digest:approval.digest}});
  await expect('lab/experiment/start',{id:exp.id});
  return exp.id;
}

try{
  for(const folder of [data,model,assets,path.join(home,'workspace')]) await fs.mkdir(folder);
  const config=JSON.stringify({model_type:'mistral',num_hidden_layers:2,hidden_size:64,vocab_size:1024});
  await fs.writeFile(path.join(model,'config.json'),config);
  await fs.writeFile(path.join(assets,'config.json'),config);
  const fixture={format:'kvalah-desktop-cpu-fixture/1',...identity,worker:{device:worker.device,signer:worker.pkcs8,
    python:path.resolve(pythonArgument),sensors:{...sensors(),idle_s:1000},model_assets:assets}};
  await fs.writeFile(path.join(data,'compute-rust-fixture.json'),JSON.stringify(fixture));
  app=await startNative(binary,{data,env:fixtureEnv});
  await expect('feature',{enabled:true});
  const first=await expect('lab/start',{port:0});
  const port=first.lab.info.port;
  const d=await expect('onboarding/detect');
  assert.equal(d.existing_runtime,true);
  assert.equal(d.existing_model,false);
  assert.ok(d.disk_bytes>0);
  proof('onboarding/detect',{candidate_discovery:true});
  await expect('participation',{enabled:true},'SETUP_REQUIRED');
  const invitation=(await expect('lab/pairing',{alias:'Native implementation fixture'})).pairing;
  const url=new URL(invitation);
  url.searchParams.set('e','https://192.0.2.40:8765');
  await expect('link/pair',{pairing:url.href},'FORBIDDEN_SCOPE');
  const paired=await expect('link/pair',{pairing:invitation});
  assert.equal(paired.link.project_id,identity.project);
  assert.equal(paired.participation,false);
  assert.equal(paired.consent.required,true);
  proof('link/pair',{pinned:true,unauthorized_endpoint_refused:true});
  const same=await expect('onboarding/join',{invitation});
  assert.equal(same.link.device_id,worker.device);
  assert.equal((await expect('lab/catalog')).devices.length,1);
  proof('onboarding/join',{same_invitation_idempotent:true});
  await expect('participation',{enabled:true},'CONSENT_REQUIRED');
  await expect('onboarding/retry',{},'CONSENT_REQUIRED');
  await expect('preflight',{max_length:256},'CONSENT_REQUIRED');
  await expect('consent/accept',{project_id:identity.project,text_revision:'obsolete'},'CONFLICT');
  const consent=paired.consent.text;
  const accepted=await expect('consent/accept',{project_id:consent.project_id,text_revision:consent.text_revision});
  assert.equal(accepted.consent.current.project_id,identity.project);
  proof('consent/accept',{project_and_text_revision:true,stale_terms_refused:true});
  await expect('lab/approve',{id:worker.device});
  await expect('link/refresh',{});
  assert.equal((await active()).worker.owner,'rust');
  proof('link/refresh',{active_signed_heartbeat:true});

  await expect('runtime',{python:'relative.exe',backend:'mock'},'RUNTIME_REQUIRED');
  const inspected=await expect('runtime',{python:path.resolve(pythonArgument),backend:'mock'});
  assert.equal(inspected.runtime.probe.sidecar,'0.4.0');
  assert.match(inspected.runtime.verification.fingerprint,/^[a-f0-9]{64}$/);
  proof('runtime',{observed_sidecar:true,fingerprint:inspected.runtime.verification.fingerprint});
  await expect('model',{model_dir:model,variant_id:'cuda-nf4'},'INVALID_SCHEMA');
  const selected=await expect('model',{model_dir:model,variant_id:'mock'});
  assert.equal(selected.model.architecture_ok,true);
  assert.equal(selected.model.file_list[0].sha256,SHA(config));
  proof('model',{verified_file:SHA(config),wrong_backend_refused:true});
  const provenance=await expect('model/provenance',{});
  assert.equal(provenance.model.provenance_check.status,'synthetic_fixture');
  assert.equal(provenance.model.provenance,'unverified');
  proof('model/provenance',{synthetic_stays_unverified:true});
  assert.equal((await expect('pause',{})).manual_pause,true);
  await expect('preflight',{max_length:256},'PAUSED');
  proof('pause',{manual_pause_persists:true,preflight_refused:true});
  assert.equal((await expect('resume',{})).manual_pause,false);
  proof('resume',{manual_pause_cleared:true});
  await expect('preflight',{max_length:32},'INVALID_SCHEMA');
  const measured=await expect('preflight',{max_length:256});
  assert.equal(measured.preflight.ok,true);
  assert.equal(measured.preflight.files_digest,measured.model.files_digest);
  assert.equal(measured.preflight.fingerprint,measured.runtime.verification.fingerprint);
  proof('preflight',{real_sidecar_permits:['before_hash','before_load','before_step'],context:measured.preflight.max_length});
  await expect('lab/register-model',{variant_id:'mlx-test'},'INVALID_SCHEMA');
  const stored=await expect('lab/register-model',{});
  assert.equal(stored.files_digest,measured.model.files_digest);
  assert.equal((await expect('lab/catalog')).variants.find(v=>v.variant_id==='mock').files_digest,stored.files_digest);
  proof('lab/register-model',{durable_registry:true,wrong_variant_refused:true});
  assert.equal((await expect('participation',{enabled:true})).participation,true);
  await eventually(async()=> (await get()).worker?.ready,'native Resource Governor admission');

  oracle=createCoordinator({dir:path.join(home,'node-oracle')});
  const dataset=await buildDataset({rows:parseJSONL(await fs.readFile(FIXTURE,'utf8')).rows,datasetId:'impl-a-cpu',revision:'1',
    profileId:profile,maxLength:256,tokenizer:jsTokenizer});
  const experiment=await planTest(dataset,'Native Desktop maintained enrollment');
  const committed=await eventually(async()=>{
    const state=await expect('lab/experiment/status',{id:experiment});
    evidence.last_round_observation={status:state.status.state,round:state.rounds[0],worker:(await get()).worker};
    return state.rounds[0]?.state==='COMMITTED'&&state;
  },'native Worker commits one round',65000);
  const worked=await eventually(async()=>{
    const view=await get();
    return view.worker?.committed===1&&view;
  },'Worker durably observes COMMITTED after ACCEPTED',25000);
  assert.ok(worked.worker.optimizer_steps>=1);
  assert.match(committed.rounds[0].checkpoint_hash,/^[a-f0-9]{64}$/);
  proof('participation',{accepted_and_committed:true,checkpoint:committed.rounds[0].checkpoint_hash,node_oracle_contract:true,
    sidecar_steps:worked.worker.optimizer_steps,accepted_count:worked.worker.accepted,committed_count:worked.worker.committed});
  const revoked=await expect('consent/revoke',{});
  assert.equal(revoked.consent.current,null);
  assert.equal(revoked.participation,false);
  await expect('participation',{enabled:true},'CONSENT_REQUIRED');
  const blockedPlan=await planTest(dataset,'Native Desktop declines work after revocation');
  await delay(1400);
  const settled=await expect('lab/experiment/status',{id:blockedPlan});
  assert.ok(['OPEN','COLLECTING'].includes(settled.rounds[0].state));
  assert.equal((await get()).worker.optimizer_steps,worked.worker.optimizer_steps);
  await expect('lab/experiment/cancel',{id:blockedPlan});
  proof('consent/revoke',{history_revoked:true,no_second_job:true});

  const s=await expect('profile',{profile_id:'ministral3b-ffa-r8-v1'});
  assert.equal(s.runtime,null);assert.equal(s.model,null);assert.equal(s.preflight,null);
  await expect('profile',{profile_id:'nonexistent-profile'},'INVALID_SCHEMA');
  await expect('lab/import-mlx-conversion',{manifest_file:'fixture.json',source_dir:model,output_dir:assets,reviewed:false},'CONVERSION_INVALID');
  evidence.routes['lab/import-mlx-conversion']={positive:false,negative:true,reason:'official BF16/MLX conversion bytes absent from this fixture'};
  await expect('profile',{profile_id:profile});
  proof('profile',{incompatible_state_cleared:true,unknown_profile_refused:true});
  await expect('link/refresh',{});
  await active();
  await expect('consent/accept',{project_id:consent.project_id,text_revision:consent.text_revision,prepare:true});
  const cancelled=await expect('onboarding/cancel',{});
  assert.equal(cancelled.preparation.status,'cancelled');
  assert.equal(cancelled.participation,false);
  proof('onboarding/cancel',{pending_job_cancelled:true,participation_stayed_disabled:true});
  await expect('onboarding/retry',{});
  const waiting=await waitForPreparation('offer','background setup finds a download offer');
  const offer=waiting.download_offer;
  assert.equal(offer.bytes,Buffer.byteLength(config));
  await expect('onboarding/download',{id:offer.id,bytes:offer.bytes+1},'DOWNLOAD_APPROVAL');
  const owner=await acquireLocalOwnership('model_loading',{env:{
    ...process.env,KVALAH_DESKTOP_BACKEND:'rust-lab',KVALAH_TEST_ROOT:home,
    KVALAH_RUST_DESKTOP_BINARY:await fs.realpath(binary)
  }});
  try{
    await expect('onboarding/download',{id:offer.id,bytes:offer.bytes});
    await eventually(async()=>{
      const view=await get();
      return view.preparation.phase==='runtime'&&view;
    },'approved setup reaches runtime while the profile lease is held',3000);
    await delay(250);
    const held=await get();
    const fence=JSON.parse(await fs.readFile(path.join(data,'resource-ownership.json'),'utf8'));
    evidence.onboarding_contention={preparation:held.preparation,generation:fence.generation,
      owner:fence.owner,participation:held.participation};
    assert.equal(fence.generation,owner.generation);
    assert.equal(fence.owner,'model_loading');
    assert.equal(held.participation,false);
    assert.equal(held.preparation.phase,'runtime');
    assert.equal(held.preparation.status,'running',JSON.stringify(evidence.onboarding_contention));
  }finally{
    await owner.release();
  }
  const prepared=await waitForPreparation('ready','background setup installs approved fixture and performs preflight');
  assert.equal(await fs.readFile(path.join(data,'models',offer.id,'config.json'),'utf8'),config);
  assert.equal(prepared.preflight.ok,true);
  assert.equal(prepared.participation,true);
  proof('onboarding/download',{approved_bytes:offer.bytes,hash_verified:SHA(config),wrong_size_refused:true,
    resumed_after_resource_release:true});
  proof('onboarding/retry',{recovered_after_cancel:true,preflight_and_enable:true});
  await app.stop();app=null;
  app=await startNative(binary,{data,env:fixtureEnv});
  const reboot=await get();
  assert.equal(reboot.link.device_id,worker.device);
  assert.equal(reboot.preflight.ok,true);
  assert.equal(reboot.worker,null);
  await expect('lab/start',{port});
  await expect('link/refresh',{});
  await active();
  const off=await expect('link/forget',{});
  assert.equal(off.link,null);assert.equal(off.worker,null);assert.equal(off.participation,false);
  assert.equal((await expect('lab/catalog')).devices[0].state,'active');
  proof('link/forget',{local_link_cleared:true,historical_registration_preserved:true});
  for(const operation of Object.keys(evidence.routes)){
    const denied=await app.api(route+operation,operation==='onboarding/detect'?undefined:{}, {headers:{'X-Local-Token':'forbidden'}});
    assert.equal(denied.status,403,operation);
    evidence.routes[operation].local_auth_denied=true;
  }
  evidence.status='PASS';
  evidence.persistent_restart=true;
}catch(error){
  evidence.failure=error.message;
  throw error;
}finally{
  if(evidence.status!=='PASS') evidence.log=app?.log();
  await fs.writeFile(report,JSON.stringify(evidence,null,2)+'\n');
  await app?.stop();
  oracle?.close();
  await fs.rm(home,{recursive:true,force:true,maxRetries:5});
}
