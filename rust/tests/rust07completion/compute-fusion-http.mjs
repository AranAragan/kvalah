import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {createHash,createPrivateKey,createPublicKey,verify} from 'node:crypto';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {createTensorFile} from '../../../compute/fusion/tensor-file.mjs';
import {openFusion} from '../../../compute/fusion/registry.mjs';
import {canonicalJSON} from '../../../compute/protocol/hash.mjs';
import {FIXTURE,PY_ROOT} from '../../../test/compute-helpers.mjs';
import {eventually,keys} from '../rust04/lab.mjs';
import {acquireLocalOwnership} from '../../desktop/ownership.mjs';
import {startNative} from './http-client.mjs';

// Preserve the virtual environment entry point when Python is a symlink.
const [desktop,seeder,python,output] = process.argv.slice(2).map(file=>path.resolve(file));
assert.ok(desktop&&seeder&&python);
assert.ok((await fs.stat(python)).isFile());
const root=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-fusion-http-'));
const data=path.join(root,'data');
const model=path.join(data,'compute-rust-fusion-model');
const weights=path.join(root,'weights');
const endpoint='/api/compute/fusion/generate';
const alias='/api/compute/v2/fusion/generate';
const digest=bytes=>createHash('sha256').update(bytes).digest('hex');
let app;

function run(program,args,input){
  const result=spawnSync(program,args,{input,encoding:'utf8',windowsHide:true,timeout:60_000,
    env:{...process.env,KVALAH_COMPUTE_TEST:'1',PYTHONPATH:PY_ROOT,PYTHONUTF8:'1',PYTHONIOENCODING:'utf-8',
      HF_HUB_OFFLINE:'1',TRANSFORMERS_OFFLINE:'1',CUDA_VISIBLE_DEVICES:'',OMP_NUM_THREADS:'1',MKL_NUM_THREADS:'1'}});
  if(result.error)throw result.error;
  assert.equal(result.status,0,result.stderr);
  return result.stdout.trim().split(/\r?\n/).at(-1);
}

try{
  await fs.mkdir(data);await fs.mkdir(weights);await fs.mkdir(path.join(root,'workspace'));
  await fs.writeFile(path.join(data,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
  run(python,[path.join(PY_ROOT,'tests','tiny.py'),model,FIXTURE]);
  const manifest=JSON.parse(run(python,['-c',
    'import sys,json; from kvalah_compute.sidecar import verify_model; print(json.dumps(verify_model({"model_dir":sys.argv[1]})))',model]));
  const tensors=[{name:'layers.0.fusion.A',shape:[4,64],dtype:'F32',trainable:false},
    {name:'layers.0.fusion.B',shape:[64,4],dtype:'F32',trainable:true}];
  const keysByExpert=['fixture_code','fixture_math'];
  for(let i=0;i<keysByExpert.length;i++){
    for(const [stage,withUpdate] of [['initial',false],['expert',true]]){
      createTensorFile(path.join(weights,`${stage}-${i}.safetensors`),tensors,(name,values)=>{
        for(let j=0;j<values.length;j++)values[j]=name.endsWith('.A')?((j%13)-6)/128:withUpdate?((j%11)-5)*(i+1)/128:0;
      });
    }
  }
  createTensorFile(path.join(weights,'router.safetensors'),keysByExpert.map(key=>({name:`router.layers.0.${key}`,shape:[64],dtype:'F32'})),
    (name,values)=>{for(let j=0;j<values.length;j++)values[j]=((j%7)-3)*(name.endsWith('code')?0.25:-0.25);});
  createTensorFile(path.join(weights,'loop.safetensors'),[{name:'loop.gates',shape:[1],dtype:'F32'}],(_name,values)=>values.fill(0.75));
  const identity=keys();
  const seed={signer:identity.signer,model_sha256:manifest.files_digest,
    tokenizer_sha256:digest(await fs.readFile(path.join(model,'tokenizer.json'))),
    architecture_sha256:digest(await fs.readFile(path.join(model,'config.json')))};
  const published=JSON.parse(run(seeder,[data,weights],JSON.stringify(seed)));
  assert.equal(new Set(published.experts).size,2);
  const registryRoot=path.join(data,'compute-rust-lab','fusion');
  const legacyFixture=openFusion(registryRoot);
  let testResult,testEvidence;
  const corruptEvidenceId=digest('deliberately invalid held-out fixture');
  try {
    const [expert,other]=legacyFixture.list();
    const rows_sha256=digest('independent synthetic held-out rows');
    const assignment=legacyFixture.signed({kind:'local-evaluation-only',split:'test',expert_id:expert.id,
      expert_version:expert.version,checkpoint_sha256:expert.checkpoint.hash,rows_sha256,expected_tokens:4});
    testResult=legacyFixture.recordTestMeasurement(expert.id,expert.version,assignment,{split:'test',rows_sha256,tokens:4,nll:2});
    testEvidence=legacyFixture.exportTestMeasurement(testResult.id);
    legacyFixture.db.prepare('INSERT INTO fusion_expert_test_measurements_v1 VALUES (?,?,?,?,?)')
      .run(corruptEvidenceId,other.id,other.version,canonicalJSON(testEvidence),1);
  } finally { legacyFixture.close(); }
  const oracleRoot=path.join(root,'fusion-oracle');
  await fs.cp(registryRoot,oracleRoot,{recursive:true});
  const oracle=openFusion(oracleRoot);
  let expectedHistory,expectedComparison,base,expertId;
  try {
    const experts=oracle.list();
    assert.equal(experts.length,2);
    expertId=experts[0].id;
    base=experts[0].base;
    expectedHistory=oracle.versions(expertId);
    expectedComparison=oracle.compareVersions(expertId,1,2);
  } finally { oracle.close(); }
  await fs.writeFile(path.join(data,'compute-rust-fixture.json'),JSON.stringify({format:'kvalah-desktop-cpu-fixture/1',...identity,
    fusion_generation:{python,model_files_digest:seed.model_sha256,sensors:{on_battery:false,idle_s:1800,
      game:false,memory_pressure:'normal',ram_available_bytes:12*2**30}}}),{mode:0o600,flag:'wx'});
  app=await startNative(desktop,{data,env:{KVALAH_NATIVE_COMPUTE_FIXTURE:'1'}});
  const ask={hash:published.hash,prompt:'Объясни, как посчитать 2 + 2.',max_length:64,max_new_tokens:8};
  assert.equal((await app.api(endpoint,ask)).body.code,'DISABLED');
  for(const [route,body] of [['feature',{enabled:true}],['lab/start',{port:0}],['fusion-feature',{enabled:true}]]){
    const response=await app.api(`/api/compute/v2/${route}`,body);
    assert.equal(response.status,200,JSON.stringify(response));
  }
  const fusionApi=(route,body)=>app.api('/api/compute/fusion/'+route,body);
  const bareTestRoute='/api/compute/v2/fusion/test-evidence';
  assert.deepEqual(await app.api(bareTestRoute,{id:testResult.id}),{status:200,body:testEvidence});
  assert.equal((await app.api(bareTestRoute,{id:corruptEvidenceId})).body.code,'HASH_MISMATCH');
  assert.equal((await app.api(bareTestRoute,{id:'0'.repeat(64)})).body.code,'NOT_FOUND');
  const history=await fusionApi('expert/history',{id:expertId});
  assert.deepEqual(history,{status:200,body:{versions:expectedHistory}});
  assert.deepEqual(await fusionApi('expert/compare',{id:expertId,left:1,right:2}),{status:200,body:expectedComparison});
  assert.equal((await fusionApi('expert/compare',{id:expertId,left:1,right:99})).body.code,'NOT_FOUND');
  assert.equal((await fusionApi('expert/history',{id:'f0000000-0000-4000-a000-000000000099'})).body.code,'NOT_FOUND');
  const forkInput={id:expertId,version:2,key:'native_branch',name:'Native branch',cursor_mode:'continue',training:{lr:0.0001}};
  const branch=await fusionApi('expert/clone',forkInput);
  assert.equal(branch.status,200,JSON.stringify(branch.body));
  const fork=branch.body;
  assert.notEqual(fork.id,expertId);
  assert.equal(fork.status,'READY');
  assert.equal(fork.checkpoint.hash,expectedHistory[0].hash);
  assert.equal(fork.checkpoint.frozen,expectedHistory[0].frozen);
  assert.deepEqual(fork.branch,{source_expert:expertId,source_version:2,parent_sha256:fork.checkpoint.hash,
    cursor_mode:'continue',train_cursor:expectedHistory[0].train_cursor,optimizer_state:'reset_per_job'});
  assert.equal(fork.training.lr,0.0001);
  assert.equal(fork.training.local_steps,4);
  assert.equal((await fusionApi('expert/clone',{id:expertId,version:99,key:'refused',name:'Refused'})).body.code,'NOT_FOUND');
  assert.equal((await fusionApi('expert/archive',{id:fork.id,from:'PAUSED'})).body.code,'CONFLICT');
  const archived=(await fusionApi('expert/archive',{id:fork.id,from:'READY'})).body;
  assert.equal(archived.status,'ARCHIVED');
  assert.deepEqual((await fusionApi('expert/history',{id:expertId})).body.versions,expectedHistory);
  assert.equal((await fusionApi('expert/history',{id:fork.id})).body.versions[0].hash,fork.checkpoint.hash);

  const recipe={base,experts:['f0000000-0000-4000-a000-000000000001','f0000000-0000-4000-a000-000000000002']
    .map(id=>({id,version:2})), router:{mode:'token',top_k:1,sha256:published.router},
    loop:{start:0,end:1,passes:2,sha256:published.loop}};
  const assembly=await fusionApi('models/assemble',recipe);
  assert.equal(assembly.status,200,JSON.stringify(assembly.body));
  const candidate=assembly.body;
  assert.equal(candidate.parent,published.hash);
  assert.equal(candidate.status,'CANDIDATE');
  const manifestBytes=Buffer.from(canonicalJSON(candidate.envelope.manifest));
  const publicKey=createPublicKey(createPrivateKey({key:Buffer.from(identity.signer,'base64'),format:'der',type:'pkcs8'}));
  assert.equal(digest(manifestBytes),candidate.hash);
  assert.ok(verify(null,manifestBytes,publicKey,Buffer.from(candidate.envelope.signature,'base64')));
  const comparison=openFusion(oracleRoot);
  let nodePublished,nodeRollback;
  try {
    const comparable=({id:_,checkpoint:{created_at:__,...checkpoint},...spec})=>({...spec,checkpoint});
    const nodeFork=comparison.clone(expertId,2,forkInput);
    assert.deepEqual(comparable(fork),comparable(nodeFork));
    assert.deepEqual(comparable(archived),comparable(comparison.change(nodeFork.id,'READY','ARCHIVED')));
    const nodeCandidate=comparison.assemble(recipe);
    assert.deepEqual(candidate.envelope.manifest,nodeCandidate.envelope.manifest);
    assert.equal(candidate.hash,nodeCandidate.hash);
    comparison.assess(candidate.hash,{dataset_sha256:digest('synthetic validation'),control_nll:2,candidate_nll:1.9,
      experts:keysByExpert.map(key=>({key,control_nll:2,candidate_nll:1.9}))});
    nodePublished=comparison.publish(candidate.hash);
    nodeRollback=comparison.rollback(published.hash);
  } finally { comparison.close(); }
  assert.equal((await fusionApi('models/assemble',recipe)).body.hash,candidate.hash);
  assert.equal((await fusionApi('models/assemble',{...recipe,experts:[recipe.experts[0],recipe.experts[0]]})).body.code,'INVALID_SCHEMA');
  assert.equal((await fusionApi('models/publish',{hash:candidate.hash})).body.code,'CONFLICT');
  assert.equal((await fusionApi('models/rollback',{hash:published.hash})).body.code,'CONFLICT');
  assert.equal((await fusionApi('state')).body.active,published.hash);
  await app.stop(); app=null;
  const assessment=JSON.parse(run(seeder,[data,weights,'--assess-fixture'],JSON.stringify(candidate.hash)));
  assert.deepEqual(assessment,{hash:candidate.hash,status:'VALIDATED',synthetic_scores:true});
  app=await startNative(desktop,{data,env:{KVALAH_NATIVE_COMPUTE_FIXTURE:'1'}});
  assert.equal((await app.api('/api/compute/v2/lab/start',{port:0})).status,200);
  const promotion=await fusionApi('models/publish',{hash:candidate.hash});
  assert.equal(promotion.status,200,JSON.stringify(promotion.body));
  assert.deepEqual(promotion.body.assessment,nodePublished.assessment);
  assert.equal(promotion.body.status,nodePublished.status);
  assert.equal((await fusionApi('state')).body.active,candidate.hash);
  const promoted=await app.api(endpoint,{...ask,hash:candidate.hash});
  assert.equal(promoted.status,200,JSON.stringify(promoted.body));
  assert.equal(promoted.body.hash,candidate.hash);
  const rollback=await fusionApi('models/rollback',{hash:published.hash});
  assert.equal(rollback.status,200,JSON.stringify(rollback.body));
  assert.equal(rollback.body.hash,nodeRollback.hash);
  assert.equal(rollback.body.status,nodeRollback.status);
  const rolledBack=(await fusionApi('state')).body;
  assert.equal(rolledBack.active,published.hash);
  assert.equal(rolledBack.models.find(record=>record.hash===candidate.hash).status,'ROLLED_BACK');
  const mismatch=await app.api(endpoint,{...ask,hash:'0'.repeat(64)});
  assert.equal(mismatch.status,409);assert.equal(mismatch.body.code,'STALE');
  const state=(await app.api('/api/compute/v2/state')).body;
  const policyRoute='/api/compute/v2/policy';
  const restricted=await app.api(policyRoute,{revision:state.policy.revision,policy:{min_free_ram_gib:24}});
  assert.equal(restricted.status,200);
  assert.equal((await app.api(endpoint,ask)).body.code,'PAUSED');
  const restored=await app.api(policyRoute,{revision:restricted.body.policy.revision,policy:{min_free_ram_gib:state.policy.min_free_ram_gib}});
  assert.equal(restored.status,200);
  const competing=await acquireLocalOwnership('training',{env:{...process.env,KVALAH_TEST_ROOT:root,
    KVALAH_RUST_DESKTOP_BINARY:desktop,KVALAH_DESKTOP_BACKEND:'rust-lab'}});
  try{assert.equal((await app.api(endpoint,ask)).body.code,'RESOURCE_BUSY');}
  finally{await competing.release();}
  const normal=await app.api(alias,ask);
  assert.equal(normal.status,200,JSON.stringify(normal));
  assert.equal(normal.body.hash,published.hash);
  assert.equal(normal.body.runtime_mode,'synthetic_cpu_fixture');
  assert.equal(normal.body.prompt_sha256,digest(ask.prompt));
  assert.equal(normal.body.generated_tokens,8);
  assert.deepEqual(Object.keys(normal.body.expert_selections).sort(),keysByExpert);
  assert.ok(Object.values(normal.body.expert_selections).some(count=>count>0));
  const streamed=await app.turn({...ask,stream:true},()=>{},endpoint);
  assert.ok(streamed.some(event=>event.type==='text'));
  const final=streamed.at(-1);
  assert.equal(final.type,'result',JSON.stringify(final));
  assert.deepEqual(final.data.expert_selections,normal.body.expert_selections);
  assert.equal(final.data.prompt_ids_sha256,normal.body.prompt_ids_sha256);
  const fence=path.join(data,'resource-ownership.json');
  const ownership=async()=>JSON.parse(await fs.readFile(fence,'utf8'));
  const interrupted=await app.request(endpoint,{...ask,max_new_tokens:64,stream:true});
  assert.equal(interrupted.status,200);
  assert.match(interrupted.headers.get('content-type'),/^application\/x-ndjson/);
  await eventually(async()=> (await ownership()).owner==='inference','Fusion never bound the durable fence',10_000);
  await interrupted.body.cancel();
  await eventually(async()=> (await ownership()).owner===null,'Fusion did not quiesce after disconnect',10_000);
  const quiescent=await ownership();
  assert.equal(quiescent.owner,null);
  assert.ok(quiescent.generation>=2);
  const routerFile=path.join(data,'compute-rust-lab','fusion','artifacts',published.router.slice(0,2),published.router);
  const original=await fs.readFile(routerFile);
  const changed=Buffer.from(original);changed[changed.length-1]^=1;
  await fs.writeFile(routerFile,changed);
  assert.notEqual(digest(changed),published.router);
  const rejected=await app.api(endpoint,ask);
  assert.ok(rejected.status>=400);
  assert.equal(rejected.body.code,'HASH_MISMATCH');
  assert.deepEqual(await ownership(),quiescent);
  await fs.writeFile(routerFile,original);
  await app.stop(); app=null;
  app=await startNative(desktop,{data,env:{KVALAH_NATIVE_COMPUTE_FIXTURE:'1'}});
  assert.equal((await app.api('/api/compute/v2/lab/start',{port:0})).status,200);
  const reopened=(await fusionApi('state')).body;
  assert.equal(reopened.experts.find(expert=>expert.id===fork.id).status,'ARCHIVED');
  assert.equal(reopened.models.find(record=>record.hash===candidate.hash).status,'ROLLED_BACK');
  assert.equal(reopened.active,published.hash);
  assert.deepEqual((await fusionApi('expert/history',{id:expertId})).body.versions,expectedHistory);
  assert.deepEqual((await app.api(bareTestRoute,{id:testResult.id})).body,testEvidence);
  const evidence={status:'PASS',platform:process.platform,arch:process.arch,mode:'synthetic_cpu_fixture',physical:false,
    binary_sha256:digest(await fs.readFile(desktop)),
    publication:published,backbone_sha256:seed.model_sha256,json_route:true,ndjson_route:true,
    governor_memory_refusal:'PAUSED',competing_workload_refusal:'RESOURCE_BUSY',durable_fence_generation:quiescent.generation,
    quiescence_confirmed:true,cancelled_stream_quiesced:true,wrong_publication:'STALE',
    tampered_router:'HASH_MISMATCH',tampered_router_started:false,generated_tokens:normal.body.generated_tokens,
    prompt_sha256:normal.body.prompt_sha256,selected_experts:normal.body.expert_selections,
    expert_routes:{history_matches_node:true,compare_matches_node:true,fork_cursor_and_weights_verified:true,
      clone_matches_node:true,archive_matches_node:true,stale_archive_refused:true,archived_branch_reopened:true,source_history_preserved:true},
    test_export:{node_receipt_exact:true,corrupt_digest_refused:true,reopens:true},
    composition_routes:{candidate_signed:true,idempotent:true,duplicate_expert_refused:true,
      manifest_matches_node:true,unvalidated_publication_refused:true,rollback_nonancestor_refused:true,
      validation:'TEST_ONLY_SYNTHETIC_SCORES',published_via_http:true,published_composition_used_by_http_generation:true,
      publish_matches_node:true,rollback_matches_node:true,rolled_back_and_reopened:true}};
  if(output)await fs.writeFile(output,JSON.stringify(evidence,null,2)+'\n');
  console.log('PASS native HTTP generation from a signed CPU Fusion publication, tampered CAS rejected');
}finally{
  await app?.stop();
  await fs.rm(root,{recursive:true,force:true,maxRetries:5,retryDelay:200});
}
