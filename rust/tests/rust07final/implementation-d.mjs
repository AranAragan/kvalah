import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {createPrivateKey,createPublicKey} from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import {estimateComposition} from '../../../compute/fusion/lab.mjs';
import {openFusion} from '../../../compute/fusion/registry.mjs';
import {createTensorFile} from '../../../compute/fusion/tensor-file.mjs';
import {hashJSON,sha256} from '../../../compute/protocol/hash.mjs';
import {decode,encode} from '../../../compute/protocol/safetensors.mjs';
import {verifyJSON} from '../../../compute/protocol/sign.mjs';
import {FIXTURE,PY_ROOT} from '../../../test/compute-helpers.mjs';
import {tempDir} from '../../../test/helpers.mjs';
import {eventually,keys} from '../rust04/lab.mjs';
import {sensors,testIdentity} from '../rust05/worker-lab.mjs';
import {startNative} from '../rust07completion/http-client.mjs';

const [desktop,output,python=process.env.KVALAH_COMPUTE_PYTHON]=process.argv.slice(2);
assert.ok(desktop&&output&&python);
const root=await tempDir('kvalah-implementation-d-'),data=path.join(root,'desktop'),model=path.join(root,'tiny');
const owner=keys(),local=testIdentity();
const signKey=createPublicKey(createPrivateKey({key:Buffer.from(owner.signer,'base64'),format:'der',type:'pkcs8'}))
  .export({format:'der',type:'spki'}).toString('base64');
const p='/api/compute/v2/',alias='/api/compute/';
let app,port;
const evidence={status:'FAIL',scope:'Rust Desktop with actual tiny Torch CPU Router/Loop fitting, Validation and main chat',
  platform:process.platform,executable_sha256:sha256(await fs.readFile(desktop)),routes:{}};
const req=async(name,input,{base=p,error,timeout=45000}={})=>{
  const reply=await app.api(base+name,input,{timeout});
  if(error)assert.equal(reply.body.code,error,name+': '+JSON.stringify(reply.body).slice(0,900));
  else assert.equal(reply.status,200,name+': '+JSON.stringify(reply.body).slice(0,900));
  return reply.body;
};
const call=(name,input,options)=>req('fusion/'+name,input,options);
const pass=(name,facts)=>{evidence.routes['fusion/'+name]={positive:true,...facts};console.log('PASS',name);};
const start=()=>startNative(desktop,{data,env:{KVALAH_NATIVE_COMPUTE_FIXTURE:'1',CUDA_VISIBLE_DEVICES:'-1'}});
try{
  for(const d of [data,path.join(root,'workspace')])await fs.mkdir(d);
  const fixture={format:'kvalah-desktop-cpu-fixture/1',...owner,worker:{device:local.device,signer:local.pkcs8,
    python:path.resolve(python),sensors:{...sensors(),idle_s:1000}}};
  await fs.writeFile(path.join(data,'compute-rust-fixture.json'),JSON.stringify(fixture));
  const tiny=spawnSync(python,[path.join(PY_ROOT,'tests','tiny.py'),model,FIXTURE],{encoding:'utf8',timeout:90000,windowsHide:true,
    env:{...process.env,CUDA_VISIBLE_DEVICES:'-1',PYTHONDONTWRITEBYTECODE:'1',PYTHONPATH:PY_ROOT}});
  assert.equal(tiny.status,0,tiny.stderr);
  app=await start();
  await req('feature',{enabled:true});
  port=(await req('lab/start',{port:0})).lab.info.port;
  await req('fusion-feature',{enabled:true});
  const invitation=(await req('lab/pairing',{alias:'CPU composition'})).pairing;
  const paired=await req('link/pair',{pairing:invitation});
  await req('consent/accept',{project_id:owner.project,text_revision:paired.consent.text.text_revision});
  await req('lab/approve',{id:local.device});
  await req('runtime',{backend:'torch-cpu-test',python:path.resolve(python)});
  await req('model',{model_dir:model,variant_id:'cpu-test'});
  await req('preflight',{max_length:256});
  await req('lab/register-model',{});
  const dataset=await req('lab/import-dataset',{fixture:true,dataset_id:'composition-fixture',revision:'1'});
  const inputs=await call('inputs');
  const modelId=inputs.model.id;
  const draft={model_id:modelId,dataset_id:dataset.id,kind:'ffa-lora',layers:[0],rank:4};
  const experts=[];
  for(const name of ['code','math']){
    const e=await call('expert/create',{...draft,key:name,name:'Expert '+name,domain:name});
    assert.equal(e.status,'READY');
    assert.equal(e.version,1);
    assert.equal(e.dataset_sha256,dataset.manifest_hash);
    assert.ok(e.checkpoint.frozen);
    experts.push(e);
  }
  await call('expert/create',{...draft,key:'rejected',name:'Wrong tokenizer/model',domain:'Test',model_id:'0'.repeat(64)},{error:'MODEL_REQUIRED'});
  pass('expert/create',{through_api:2,initialized:true,immutable_dataset:true,invalid_model_refused:true});

  const exportDir=path.join(root,'exports');
  await fs.mkdir(exportDir);
  const exports=[];
  for(const expert of experts){
    const result=await call('expert/export',{id:expert.id,version:1,dir:exportDir});
    const initial=await fs.readFile(path.join(result.directory,'weights.safetensors'));
    const envelope=JSON.parse(await fs.readFile(path.join(result.directory,'manifest.json'),'utf8'));
    assert.ok(verifyJSON(signKey,envelope.manifest,envelope.signature));
    assert.equal(sha256(initial),expert.checkpoint.hash);
    const expected=path.join(root,expert.key+'-initial-node.safetensors');
    let seed=Number.parseInt(hashJSON(expert.id).slice(0,8),16)>>>0;
    const scales=new Map(expert.tensors.map(t=>[t.name,2/Math.sqrt(t.shape.at(-1))]));
    createTensorFile(expected,expert.tensors,(name,block)=>{
      if(name.endsWith('.B'))return;
      for(let i=0;i<block.length;i++){
        seed=(Math.imul(seed,1664525)+1013904223)>>>0;
        block[i]=(seed/2**32-.5)*scales.get(name);
      }
    });
    assert.deepEqual(initial,await fs.readFile(expected));
    exports.push(initial);
  }
  await call('expert/export',{id:experts[0].id,version:1,dir:'relative'},{error:'INVALID_SCHEMA'});
  pass('expert/export',{two_bundles:true,node_initial_bytes:true,sha256:true,signature:true});

  const estimateInput={model_id:modelId,count:3,intermediate:256,context:64,top_k:2,layers:[0,1],loop:{start:0,end:1,passes:2}};
  const estimate=await call('estimate',estimateInput);
  const reference=estimateComposition({base:experts[0].base,experts:Array.from({length:3},()=>({kind:'ffn',intermediate:256,layers:[0,1]})),
    context:64,top_k:2,kv_width:inputs.model.kv_width,loop:estimateInput.loop});
  assert.deepEqual(estimate,reference);
  await call('estimate',{...estimateInput,context:10000000},{error:'INVALID_SCHEMA'});
  pass('estimate',{node_exact:true,logical_layers:estimate.logical_layers,parameters:estimate.parameters});

  // Model quality is out of scope for this tiny fixture. The registry seeds
  // two historically validated expert versions before fitting the composition.
  // The Router, Loop and composition Validation are executed by the Sidecar.
  await app.stop();
  app=null;
  const seeded=openFusion(path.join(data,'compute-rust-lab','fusion'));
  const refs=[];
  try{
    for(const [index,e] of experts.entries()){
      seeded.change(e.id,'READY','TRAINING');
      const tensors=decode(exports[index]).tensors;
      for(const [name,tensor] of Object.entries(tensors)){
        if(name.endsWith('.B')) for(let i=0;i<tensor.data.length;i++)tensor.data[i]=((i%13)-6)*(index===0?.003:-.003);
      }
      const version=seeded.checkpoint(e.id,encode(tensors),{parent:e.checkpoint.hash});
      seeded.change(e.id,'TRAINING','AGGREGATING');
      seeded.change(e.id,'AGGREGATING','EVALUATING');
      const accepted=seeded.assessExpert(e.id,{version:version.version,dataset_sha256:sha256('seeded historical CPU expert validation'),
        control_nll:3,candidate_nll:2.9});
      assert.equal(accepted.status,'VALIDATED');
      assert.equal(accepted.checkpoint.frozen,e.checkpoint.frozen);
      refs.push({id:e.id,version:version.version,sha256:version.checkpoint.hash});
    }
  }finally{seeded.close();}
  app=await start();
  await req('lab/start',{port});
  for(const name of ['compose','composition-control','estimate','expert/create','expert/export']){
    const bases=['compose','composition-control'].includes(name)?[p,alias]:[p];
    for(const base of bases)assert.equal((await app.api(base+'fusion/'+name,{},{headers:{'X-Local-Token':'forbidden'}})).status,403);
  }
  const composition={experts:refs.map(({id,version})=>({id,version})),router_mode:'token',top_k:2,
    loop:{start:0,end:1,passes:2},steps:3,lr:.002,fit_loop:true};
  await call('compose',{...composition,steps:1},{error:'INVALID_SCHEMA'});
  const queued=await call('compose',composition);
  const paused=await call('composition-control',{id:queued.id,action:'pause'},{base:alias});
  assert.equal(paused.state,'PAUSED');
  assert.equal((await call('inputs')).composition_runs.find(job=>job.id===queued.id).state,'PAUSED');
  await app.stop();
  app=null;
  app=await start();
  await req('lab/start',{port});
  assert.equal((await call('inputs')).composition_runs.find(job=>job.id===queued.id).state,'PAUSED');
  assert.equal((await call('composition-control',{id:queued.id,action:'resume'})).state,'QUEUED');
  const obtain=async jobId=>eventually(async()=>{
    const job=(await call('inputs')).composition_runs.find(item=>item.id===jobId);
    evidence.latest=job;
    if(job?.state==='FAILED')throw Error(JSON.stringify(job));
    return job?.state==='DONE'&&job;
  },'actual composition stages finish',130000);
  const fitted=await obtain(queued.id);
  assert.deepEqual(fitted.stages.map(s=>s.stage),['router','loop','validation']);
  for(const stage of fitted.stages.slice(0,2)){
    assert.equal(stage.result.steps,3);
    assert.ok(stage.result.supervised_tokens>0&&stage.result.max_gradient_norm>0);
    assert.match(stage.result.sha256,/^[a-f0-9]{64}$/);
  }
  assert.equal(fitted.stages[2].result.passed,true,JSON.stringify(fitted.stages));
  const published=await call('models/publish',{hash:fitted.candidate});
  assert.equal(published.status,'PUBLISHED');
  assert.deepEqual(published.envelope.manifest.experts.map(e=>e.sha256),refs.map(ref=>ref.sha256));
  assert.equal(published.envelope.manifest.router.sha256,fitted.stages[0].result.sha256);
  assert.equal(published.envelope.manifest.loop.sha256,fitted.stages[1].result.sha256);
  const models=await app.api('/api/models');
  assert.equal(models.status,200,JSON.stringify(models.body));
  assert.ok(models.body.models.some(m=>m.name==='fusion:'+fitted.candidate&&m.fusion===true));
  const chat=(await app.api('/api/chats',{})).body.id;
  const events=await app.turn({chatId:chat,text:'What is a regression test?',model:'fusion:'+fitted.candidate,agent:false});
  assert.equal(events.at(-1).type,'done',JSON.stringify(events.at(-1)));
  const stored=(await app.api('/api/chats/get?id='+chat)).body.messages.at(-1);
  assert.equal(stored.fusion.hash,fitted.candidate);
  assert.ok(stored.content.trim());
  assert.ok(stored.stats.tokens>0);
  const second=await call('compose',{...composition,router_mode:'uniform',top_k:1,loop:{start:0,end:0,passes:1},fit_loop:false},{base:alias});
  const refreshed=await obtain(second.id);
  assert.equal(refreshed.stages[0].result.passed,true);
  assert.notEqual(refreshed.candidate,fitted.candidate);
  await call('models/publish',{hash:refreshed.candidate});
  await call('models/rollback',{hash:fitted.candidate});
  assert.equal((await call('state')).active,fitted.candidate);
  await call('composition-control',{id:queued.id,action:'stop'},{error:'INVALID_TRANSITION'});
  pass('composition-control',{pause_resume_two_paths:true,persisted_restart:true,reject_finished_mutation:true});
  pass('compose',{two_paths:true,router_and_loop:fitted.stages.slice(0,2),actual_validation:published.assessment,
    published:fitted.candidate,chat_tokens:stored.stats.tokens,restored:fitted.candidate,second_candidate:refreshed.candidate,
    expert_seed:'Seeded accepted tiny experts; actual composition Validation performed by Python'});
  evidence.status='PASS';
  delete evidence.latest;
}catch(error){
  evidence.error=error.stack;
  evidence.desktop_log=app?.log();
  throw error;
}finally{
  await fs.writeFile(output,JSON.stringify(evidence,null,2)+'\n');
  if(app)await app.stop();
  await fs.rm(root,{recursive:true,force:true,maxRetries:4,retryDelay:100});
}
