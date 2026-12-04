import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {createTensorFile} from '../../../compute/fusion/tensor-file.mjs';
import {FIXTURE,PY_ROOT} from '../../../test/compute-helpers.mjs';

const [binary,python,guard,output] = process.argv.slice(2).map(file=>path.resolve(file));
assert.ok(binary && python && guard);
const root=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-native-fusion-'));
const model=path.join(root,'model');
const directory=path.join(root,'job');
const digest=data=>createHash('sha256').update(data).digest('hex');

function invoke(program,args,input){
  const run=spawnSync(program,args,{encoding:'utf8',input,timeout:65_000,windowsHide:true,
    env:{...process.env,PYTHONUTF8:'1',PYTHONIOENCODING:'utf-8',PYTHONPATH:PY_ROOT,
      CUDA_VISIBLE_DEVICES:'',OMP_NUM_THREADS:'1',MKL_NUM_THREADS:'1',HF_HUB_OFFLINE:'1'}});
  if(run.error)throw run.error;
  assert.equal(run.status,0,run.stderr);
  return run.stdout;
}

try{
  await fs.mkdir(directory);
  invoke(python,[path.join(PY_ROOT,'tests','tiny.py'),model,FIXTURE]);
  const modelInfo=JSON.parse(invoke(python,['-c',
    'import sys,json; from kvalah_compute.sidecar import verify_model; print(json.dumps(verify_model({"model_dir":sys.argv[1]})))',model]).trim().split(/\r?\n/).at(-1));
  const schemaExpert=[{name:'layers.0.fusion.A',shape:[4,64],dtype:'F32',trainable:false},
    {name:'layers.0.fusion.B',shape:[64,4],dtype:'F32',trainable:true}];
  const experts=[];
  for(const [index,key] of ['fixture_code','fixture_math'].entries()){
    const file=path.join(directory,`expert-${index}.safetensors`);
    createTensorFile(file,schemaExpert,(_name,values)=>{
      for(let i=0;i<values.length;i++)values[i]=((i%13)-6)/128;
    });
    experts.push({key,layers:[0],rank:4,alpha:8,sha256:digest(await fs.readFile(file))});
  }
  const router=path.join(directory,'router.safetensors');
  createTensorFile(router,experts.map(({key})=>({name:`router.layers.0.${key}`,shape:[64],dtype:'F32',trainable:true})),
    (name,values)=>{
      for(let i=0;i<values.length;i++)values[i]=((i%7)-3)*(name.endsWith('code')?0.25:-0.25);
    });
  const loop=path.join(directory,'loop.safetensors');
  createTensorFile(loop,[{name:'loop.gates',shape:[1],dtype:'F32',trainable:true}],(_name,values)=>values.fill(0.75));
  const prompt='Объясни, как посчитать 2 + 2.';
  const request={model_files_digest:modelInfo.files_digest,experts,
    router:{mode:'token',top_k:1,sha256:digest(await fs.readFile(router))},
    loop:{start:0,end:1,passes:2,sha256:digest(await fs.readFile(loop))},
    messages:[{role:'user',content:prompt}],max_new_tokens:8,max_length:64,use_cache:true,stream:true};
  const launch=(data,job=directory)=>JSON.parse(invoke(binary,[python,PY_ROOT,model,job,guard],JSON.stringify(data)));
  const positive=launch(request);
  assert.ok(positive.result,JSON.stringify(positive));
  assert.equal(positive.result.prompt_sha256,digest(prompt));
  assert.ok(positive.result.prompt_tokens>0);
  assert.ok(positive.result.generated_tokens>0);
  assert.equal(positive.result.kv_cache,true);
  assert.ok(Object.values(positive.result.expert_selections).some(count=>count>0));
  assert.equal(positive.permits[0],0);
  assert.deepEqual(positive.permits,Array.from({length:positive.permits.length},(_,i)=>i));
  assert.equal(positive.text_events,Math.floor(positive.result.generated_tokens/4));
  const failures=[];
  for(const [name,change,code] of [
    ['malformed-size',{max_new_tokens:65},'INVALID_SCHEMA'],
    ['router-digest',{router:{...request.router,sha256:'0'.repeat(64)}},'HASH_MISMATCH'],
    ['loop-digest',{loop:{...request.loop,sha256:'0'.repeat(64)}},'HASH_MISMATCH'],
    ['checkpoint-digest',{experts:[{...experts[0],sha256:'0'.repeat(64)},experts[1]]},'HASH_MISMATCH'],
    ['model-digest',{model_files_digest:'0'.repeat(64)},'MODEL_UNVERIFIED'],
  ]){
    const actual=launch({...request,...change});
    assert.equal(actual.error,code,name);
    failures.push({name,code,phase:actual.phase});
  }
  const evidence={status:'PASS',platform:process.platform,backend:'torch-cpu-test',physical:false,
    model_sha256:request.model_files_digest,expert_sha256:experts.map(item=>item.sha256),
    router_sha256:request.router.sha256,loop_sha256:request.loop.sha256,
    prompt_sha256:positive.result.prompt_sha256,prompt_tokens:positive.result.prompt_tokens,
    generated_tokens:positive.result.generated_tokens,routing:positive.result.expert_selections,
    kv_cache:positive.result.kv_cache,permits:positive.permits,stream_events:positive.text_events,failures};
  if(output)await fs.writeFile(output,JSON.stringify(evidence,null,2)+'\n');
  console.log('PASS typed Rust Supervisor and synthetic CPU Fusion generation');
}finally{
  await fs.rm(root,{recursive:true,force:true,maxRetries:5,retryDelay:200});
}
