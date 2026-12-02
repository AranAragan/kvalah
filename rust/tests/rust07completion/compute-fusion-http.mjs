import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {createTensorFile} from '../../../compute/fusion/tensor-file.mjs';
import {FIXTURE,PY_ROOT} from '../../../test/compute-helpers.mjs';
import {eventually,keys} from '../rust04/lab.mjs';
import {acquireLocalOwnership} from '../../desktop/ownership.mjs';
import {startNative} from './http-client.mjs';

const [desktop,seeder,pythonPath,output] = process.argv.slice(2).map(file=>path.resolve(file));
assert.ok(desktop&&seeder&&pythonPath);
const python=await fs.realpath(pythonPath);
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
  const evidence={status:'PASS',platform:process.platform,arch:process.arch,mode:'synthetic_cpu_fixture',physical:false,
    publication:published,backbone_sha256:seed.model_sha256,json_route:true,ndjson_route:true,
    governor_memory_refusal:'PAUSED',competing_workload_refusal:'RESOURCE_BUSY',durable_fence_generation:quiescent.generation,
    quiescence_confirmed:true,cancelled_stream_quiesced:true,wrong_publication:'STALE',
    tampered_router:'HASH_MISMATCH',tampered_router_started:false,generated_tokens:normal.body.generated_tokens,
    prompt_sha256:normal.body.prompt_sha256,selected_experts:normal.body.expert_selections};
  if(output)await fs.writeFile(output,JSON.stringify(evidence,null,2)+'\n');
  console.log('PASS native HTTP generation from a signed CPU Fusion publication, tampered CAS rejected');
}finally{
  await app?.stop();
  await fs.rm(root,{recursive:true,force:true,maxRetries:5,retryDelay:200});
}
