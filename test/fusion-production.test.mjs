import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';
import {test} from 'node:test';
import {DatabaseSync} from 'node:sqlite';
import {python,tinyModel,tmp} from './compute-helpers.mjs';
import {sidecarEnv,startSidecar} from '../compute/worker/sidecar.mjs';
import {createWorker} from '../compute/worker/worker.mjs';
import {createCoordinatorService} from '../compute/coordinator/service.mjs';
import {createIdentity,fileSecretBox} from '../compute/worker/identity.mjs';
import {pairWithCoordinator} from '../compute/worker/pair.mjs';
import {createClient} from '../compute/worker/client.mjs';
import {createGovernor} from '../compute/governor/governor.mjs';
import {DEFAULT_POLICY} from '../compute/governor/policy.mjs';
import {openFusion} from '../compute/fusion/registry.mjs';
import {setTimeout as delay} from 'node:timers/promises';
import {detectBase,buildExpert,selectExpertConfiguration} from '../compute/fusion/builder.mjs';
import {createFusionLab} from '../compute/fusion/lab.mjs';
import {sha256} from '../compute/protocol/hash.mjs';
import {signJSON,verifyJSON} from '../compute/protocol/sign.mjs';
import {decode,encode} from '../compute/protocol/safetensors.mjs';
import {aggregateTensorFiles,checkUpdateFile,createTensorFile,verifyTensorFile} from '../compute/fusion/tensor-file.mjs';
import {createFusionQueue} from '../compute/fusion/queue.mjs';
import {indexStoredFile} from '../compute/fusion/stream.mjs';
import {applyFusionCalibration,assessTrainingMemory,fusionFootprint,fusionMemoryMinimum} from '../compute/fusion/admission.mjs';
import {fusionEligibility} from '../compute/fusion/eligibility.mjs';
import {assessUnifiedMemory,mlxMemoryProfile,unifiedBudget,unifiedRequirements,MLX_MEMORY_METHOD,MLX_MEMORY_QUANTIZATION} from '../compute/fusion/unified-memory.mjs';
import {adaptiveStepCap,partitionExpertLayers,planRound} from '../compute/fusion/round-plan.mjs';
import {parseNvidiaLine} from '../compute/governor/sensors.mjs';
import {createFusionStoragePeer,storageManifest} from '../compute/fusion/storage-peer.mjs';

const py=python(['torch','transformers','safetensors','numpy']);
const training={optimizer:'sgd',lr:.01,local_steps:2,grad_accum:1,clip:1};
const rows=[{input_ids:[1,5,7,9],target_mask:[0,0,1,1]},{input_ids:[1,6,8,9],target_mask:[0,0,0,1]}];

test('the native MLX memory probe inspects packed 4-bit shards with the dense source architecture',()=>{
  const root=tmp('fusion-packed-mlx-'),pack=path.join(root,'packed'),dense=path.join(root,'dense');
  const q={bits:4,group_size:64,mode:'affine'};
  const config={model_type:'mistral3',text_config:{model_type:'ministral3',num_hidden_layers:1,hidden_size:64,
    intermediate_size:128,vocab_size:32,max_position_embeddings:256,num_key_value_heads:1,num_attention_heads:1,head_dim:64}};
  const name='language_model.model.layers.0.mlp.down_proj.weight';
  for(const dir of [pack,dense]){
    fs.mkdirSync(dir);
    fs.writeFileSync(path.join(dir,'config.json'),JSON.stringify(dir===pack?{...config,quantization:q}:config));
    fs.writeFileSync(path.join(dir,'tokenizer.json'),'{}');
  }
  const header=Buffer.from(JSON.stringify({[name]:{dtype:'U32',shape:[2,8],data_offsets:[0,64]}}).padEnd(112,' '));
  const prefix=Buffer.alloc(8);prefix.writeBigUInt64LE(BigInt(header.length));
  fs.writeFileSync(path.join(pack,'model.safetensors'),Buffer.concat([prefix,header,Buffer.alloc(64)]));
  fs.writeFileSync(path.join(dense,'model.safetensors'),encode({[name]:{shape:[2,64],data:new Float32Array(128)}}));
  const model={architecture_ok:true,files_digest:'9'.repeat(64),model_dir:pack,variant_id:'mlx-4bit'};
  assert.throws(()=>detectBase(model),{code:'MODEL_UNVERIFIED'});
  const inspected=detectBase(model,{packedMlx:true}),original=detectBase({...model,model_dir:dense,variant_id:'cuda-nf4'});
  assert.equal(inspected.architecture_sha256,original.architecture_sha256);
  assert.equal(inspected.parameters,original.parameters);
  fs.writeFileSync(path.join(pack,'config.json'),JSON.stringify({...config,quantization:{...q,group_size:32}}));
  assert.throws(()=>detectBase(model,{packedMlx:true}),{code:'MODEL_UNVERIFIED'});
});

test('adaptive layer partition honors different device limits and keeps the expert schema intact',()=>{
  const names=Array.from({length:4},(_,i)=>`layers.${i}.fusion.B`);
  const expert={base:{layers:4},tensors:names.flatMap(name=>[
    {name,shape:[16,8],trainable:true},{name:name.replace(/B$/,'A'),shape:[8,16],trainable:false}
  ])};
  const weak={tokensPerSecond:1,assess:task=>task.parameter_mask.length===1&&!task.parameter_mask.includes(names[0])?0.9:null};
  const strong={tokensPerSecond:100,assess:()=>0.5};
  const profiles=[weak,strong];
  const result=partitionExpertLayers(expert,2,profiles);
  assert.equal(result[0].parameter_mask.length,1);
  assert.equal(result[1].parameter_mask.length,3);
  assert.ok(result[1].parameter_mask.includes(names[0]));
  assert.deepEqual(result.flatMap(task=>task.parameter_mask).sort(),names);
  assert.equal(partitionExpertLayers(expert,2,[weak,weak]),null);
});

test('legacy MLX peaks only raise estimates and versioned cold/warm measurements keep the reserve',()=>{
  const GiB=2**30,original={ram:8*GiB,vram:0,backbone:3*GiB,weights:16*2**20,gradients:8*2**20,optimizer:16*2**20};
  const samples=[{residency:'cold',total_peak_bytes:3*GiB},{residency:'warm',total_peak_bytes:2*GiB}];
  assert.equal(applyFusionCalibration(original,'mlx',{peak_bytes:3*GiB}).ram,original.ram);
  assert.ok(applyFusionCalibration(original,'mlx',{peak_bytes:9*GiB}).ram>original.ram);
  assert.equal(applyFusionCalibration(original,'mlx',{verified:{source:'worker_job',samples}}).ram,original.ram);
  const calibrated=applyFusionCalibration(original,'mlx',{verified:{source:'local_fusion_preflight',samples}});
  assert.equal(calibrated.ram,original.ram);
  const budget=unifiedBudget({available:Math.floor(3.90*GiB),reserve:2*GiB,total:16*GiB,pressure:'normal',source:'vm_stat'});
  assert.equal(budget.budget_bytes,Math.floor(1.90*GiB));
  const measured=unifiedRequirements(original,{method:MLX_MEMORY_METHOD,samples:[
    {peak_footprint_bytes:3*GiB,additional_peak_bytes:3*GiB,mlx_peak_bytes:2*GiB},
    {peak_footprint_bytes:3*GiB,additional_peak_bytes:GiB,mlx_peak_bytes:2*GiB}]});
  assert.equal(assessUnifiedMemory(measured,budget).code,'INSUFFICIENT_RAM');
  const warm=assessUnifiedMemory(measured,budget,{warm:true});
  assert.equal(warm.code,null);
  assert.equal(warm.required_bytes,GiB+Math.ceil(3*GiB*.20));
  assert.equal(assessUnifiedMemory(measured,budget,{warm:true,workerLimit:3*GiB}).code,'RESOURCE_POLICY_BLOCKED');
});

test('MLX calibration requires explicit trust, exact device/runtime/profile and matching warm digest',()=>{
  const registry=openFusion(tmp('fusion-calibration-')),GiB=2**30,MiB=2**20,digest='a'.repeat(64),id='mac';
  let at=100000;
  const runtime={os:'darwin',os_version:'24.1.0',python:'3.12.10',mlx:'0.32.5',sidecar:'0.3.0',kvalah:'p0'};
  const caps={backend:'mlx',runtime,precision:'mlx-mixed+fp32-B',preflight_ok:true,preflight_max_length:256,
    variants:[{variant_id:'mlx-4bit',files_digest:digest}]};
  const metrics={fusion_opt_in:1,fusion_duty_pct:50,fusion_transport_age_ms:0,ram_sample_age_ms:0,
    ram_available_bytes:4*GiB,fusion_cache_bytes:GiB,traffic_remaining:GiB,
    unified_memory:unifiedBudget({available:4*GiB,reserve:2*GiB,total:16*GiB,pressure:'normal',source:'vm_stat'})};
  const d={id,state:'active',online:true,heartbeat_age_ms:1,status:{eligible:true},capabilities:caps,metrics};
  const queue=createFusionQueue(registry,{now:()=>at,devices:()=>[d],readTrain:(_id,_sha,start,count)=>rows.slice(start,start+count)});
  const base={revision:'pinned',backbone_sha256:digest,architecture_sha256:digest,tokenizer_sha256:digest,layers:1,width:4,parameters:40};
  const expert=registry.create({kind:'ffa-lora',base,key:'memory',name:'Memory',domain:'test',layers:[0],rank:2,alpha:4,
    tensors:['A','B'].map(k=>({name:'layers.0.fusion.'+k,dtype:'F32',shape:k==='A'?[2,4]:[4,2]})),
    runtimes:['mlx'],license:'CC0-1.0',dataset_sha256:digest,training});
  const profile=mlxMemoryProfile({device:id,digest,precision:caps.precision,runtime,variant:'mlx-4bit',revision:base.revision,
    architecture:base.architecture_sha256,schema:expert.schema_sha256,quantization:MLX_MEMORY_QUANTIZATION,training,context:64,mask:null});
  const sample=(residency,baseline)=>({residency,pressure:'normal',baseline_footprint_bytes:baseline,model_loaded_footprint_bytes:800*MiB,
    installed_footprint_bytes:900*MiB,peak_footprint_bytes:GiB,additional_peak_bytes:GiB-baseline,mlx_baseline_active_bytes:baseline,
    mlx_active_bytes:600*MiB,mlx_cache_bytes:0,mlx_peak_bytes:800*MiB,system_available_start_bytes:4*GiB,
    system_available_min_bytes:4*GiB-(GiB-baseline)});
  const record={version:1,method:MLX_MEMORY_METHOD,profile,recorded_at:at,expires_at:at+30000,
    samples:[sample('cold',128*MiB),sample('warm',768*MiB)]};
  try{
    assert.throws(()=>queue.registerCalibration('rog',record),{code:'INVALID_SCHEMA'});
    assert.throws(()=>queue.registerCalibration(id,{...record,method:'rss-plus-mlx'}),{code:'INVALID_SCHEMA'});
    const pending=queue.registerCalibration(id,record);
    assert.equal(pending.trusted,false);
    const config={expertId:expert.id,modelDigest:digest,backend:'mlx',maxLength:64,validation:rows,dataset:'fixture@1',trainCount:2,
      quorum:1,devices:[id],schedule:{rounds:1,epochs:1,tokenBudget:5}};
    queue.start(config);
    const claim=()=>queue.claim(id,{consent:true,backend:'mlx',model_sha256:digest,available_bytes:GiB});
    assert.equal(claim().decision.code,'INSUFFICIENT_RAM');
    queue.trustMemoryCalibration(pending.id,true);
    caps.runtime={...runtime,mlx:'changed'};
    assert.equal(claim().decision.code,'INSUFFICIENT_RAM');
    caps.runtime=runtime;
    metrics.unified_memory=unifiedBudget({available:3*GiB,reserve:2*GiB,total:16*GiB,pressure:'normal',source:'vm_stat'});
    metrics.resident_model=1;metrics.resident_model_digest='b'.repeat(64);
    assert.equal(claim().decision.code,'INSUFFICIENT_RAM');
    metrics.resident_model_digest=digest;
    const signed=claim().task.manifest;
    assert.ok(signed.requirements.unified_memory.warm);
    assert.equal(assessUnifiedMemory(signed.requirements.unified_memory,metrics.unified_memory,{warm:false}).code,'INSUFFICIENT_RAM');
    assert.equal(assessUnifiedMemory(signed.requirements.unified_memory,metrics.unified_memory,{warm:true}).code,null);
    queue.release(id,signed.id,{reason:'TELEMETRY_STALE'});
    at+=30001;
    assert.equal(claim().decision.code,'INSUFFICIENT_RAM');
    assert.throws(()=>queue.trustMemoryCalibration(pending.id,true),{code:'INVALID_SCHEMA'});
  }finally{registry.close();}
});

test('the signed calibration endpoint binds the measured profile to the active Worker session',async()=>{
  const root=tmp('fusion-calibration-http-'),service=createCoordinatorService({dir:path.join(root,'coordinator')});
  const GiB=2**30,digest='d'.repeat(64),revision='official-fixture';
  const runtime={os:'darwin',os_version:'26.1',python:'3.12.12',mlx:'0.32.5',sidecar:'0.3.0',kvalah:'0.10.0-fusion.1.dev.6'};
  let client;
  try{
    await service.start({bindIp:'127.0.0.1',port:0});
    const identity=await createIdentity(path.join(root,'id'),fileSecretBox);
    const link=await pairWithCoordinator({pairing:service.createPairing().pairing,identity,alias:'Mac fixture'});
    service.coord.approveDevice(identity.device_id);
    client=createClient({endpoint:link.endpoint,fingerprint:link.fingerprint,identity});
    await client.syncTime();
    const {session_id}=await client.post('/v2/devices/session',{});
    const caps={backend:'mlx',runtime,precision:'mlx-mixed+fp32-B',preflight_ok:true,preflight_max_length:64,
      variants:[{profile_id:'ministral3b-ffa-r8-v1',variant_id:'mlx-4bit',files_digest:digest}]};
    await client.post('/v2/devices/heartbeat',{session_id,capabilities:caps});
    const profile=mlxMemoryProfile({device:identity.device_id,digest,precision:caps.precision,runtime,variant:'mlx-4bit',revision,
      architecture:'c'.repeat(64),schema:'e'.repeat(64),quantization:MLX_MEMORY_QUANTIZATION,training,context:64,mask:null});
    const sample=residency=>({residency,pressure:'normal',baseline_footprint_bytes:GiB,model_loaded_footprint_bytes:GiB,
      installed_footprint_bytes:GiB,peak_footprint_bytes:2*GiB,additional_peak_bytes:GiB,mlx_baseline_active_bytes:0,
      mlx_active_bytes:GiB,mlx_cache_bytes:0,mlx_peak_bytes:GiB,system_available_start_bytes:8*GiB,system_available_min_bytes:7*GiB});
    const at=Date.now(),record={version:1,method:MLX_MEMORY_METHOD,profile,recorded_at:at,expires_at:at+60_000,
      samples:['cold','warm'].map(sample)};
    const url='/v2/fusion/work/calibration';
    await assert.rejects(client.post(url,{session_id:'old',record}),{code:'SESSION_SUPERSEDED'});
    await assert.rejects(client.post(url,{session_id,record:{...record,profile:{...profile,device:'different-device'}}}),{code:'INVALID_SCHEMA'});
    const stored=await client.post(url,{session_id,record});
    assert.equal(stored.trusted,false);
    const signed={record,signature:signJSON(identity.private_key,record)};
    await assert.rejects(client.post(url,{session_id,record,envelope:{...signed,signature:'invalid'}}),{code:'BAD_SIGNATURE'});
    const otherRuntime={...record,profile:{...profile,runtime_fingerprint:'f'.repeat(64)}};
    await assert.rejects(client.post(url,{session_id,record:otherRuntime,
      envelope:{record:otherRuntime,signature:signJSON(identity.private_key,otherRuntime)}}),{code:'STALE'});
    assert.equal((await client.post(url,{session_id,record,envelope:signed})).id,stored.id);
    assert.equal(service.trustFusionMemoryCalibration({id:stored.id,trusted:true}).trusted,true);
    const calibration=service.fusionMemoryCalibrations()[0];
    assert.ok(calibration.trusted_at>=at);
    assert.deepEqual(calibration.signature_evidence.envelope,signed);
    assert.ok(verifyJSON(calibration.signature_evidence.worker_signing_key,signed.record,signed.signature));
  }finally{client?.close();await service.close();}
});

test('MLX pressure during lease renewal pauses export, kills the Sidecar and preserves the accepted cursor',{
  timeout:12000
},async()=>{
  const root=tmp('fusion-pressure-'),reg=openFusion(path.join(root,'fusion'));
  const GiB=2**30,digest='b'.repeat(64),device='mac';
  let at=Date.now(),killed=false,permits=0;
  const governor=createGovernor({stateDir:root,now:()=>at,policy:{only_idle:false,only_ac:false,pause_on_games:false,
    fusion_training:true,profile:'full',gpu_target_pct:100}});
  const sense=pressure=>governor.setSensors({ram_available_bytes:12*GiB,ram_total_bytes:16*GiB,ram_source:'vm_stat',memory_pressure:pressure});
  governor.setEnabled(true);sense('normal');
  const caps={backend:'mlx',preflight_ok:true,preflight_max_length:64,variants:[{variant_id:'mlx-4bit',files_digest:digest}]};
  const metrics={fusion_opt_in:1,fusion_duty_pct:100,fusion_transport_age_ms:0,ram_sample_age_ms:0,
    fusion_cache_bytes:GiB,traffic_remaining:GiB,unified_memory:unifiedBudget({available:12*GiB,reserve:2*GiB,total:16*GiB,pressure:'normal',source:'vm_stat'})};
  const queue=createFusionQueue(reg,{now:()=>at,devices:()=>[{id:device,state:'active',online:true,heartbeat_age_ms:0,
    status:{eligible:true},capabilities:caps,metrics}],readTrain:(_id,_sha,start,count)=>rows.slice(start,start+count)});
  const expert=reg.create({kind:'ffa-lora',base:{revision:'fixture',backbone_sha256:digest,architecture_sha256:digest,tokenizer_sha256:digest,layers:1,width:4,parameters:40},
    key:'pressure',name:'Pressure',domain:'test',layers:[0],rank:2,alpha:4,
    tensors:['A','B'].map(k=>({name:'layers.0.fusion.'+k,dtype:'F32',shape:k==='A'?[2,4]:[4,2]})),
    runtimes:['mlx'],license:'CC0-1.0',dataset_sha256:digest,training:{...training,local_steps:1}});
  const run=queue.start({expertId:expert.id,modelDigest:digest,backend:'mlx',maxLength:64,validation:rows,dataset:'fixture@1',trainCount:2,
    quorum:1,devices:[device],schedule:{rounds:1,epochs:1,tokenBudget:5}});
  const warning=Promise.withResolvers(),released=Promise.withResolvers(),next=Promise.withResolvers(),leases=[];
  const worker=createWorker({stateDir:path.join(root,'worker'),identity:{device_id:device},link:{endpoint:'https://127.0.0.1:1',project_id:'test',fingerprint:'test'},
    governor,now:()=>at,runtime:{backend:'mlx',files_digest:digest,model_dir:root},capabilities:()=>caps,
    makeClient:()=>({features:['fusion-work-v2'],bytes:{in:0,out:0},syncTime:async()=>{},
      post:async(route,body)=>{
        if(route.startsWith('/v2/devices/'))return {session_id:'fixture',state:'active'};
        if(route.endsWith('/claim')){
          const reply=queue.claim(device,body);
          if(reply.task){leases.push(reply.task.manifest);if(leases.length===2)next.resolve(reply.task.manifest);}
          return reply;
        }
        const id=route.split('/')[4];
        if(route.endsWith('/release')){const response=queue.release(device,id,body);released.resolve(body.reason);return response;}
        assert.ok(route.endsWith('/renew'),route);
        if(body.phase==='TRAINING'&&body.step===1&&body.loss===undefined)sense('warning');
        return queue.renew(device,id,body);
      },get:async(route)=>{const [, , , , id, , sha]=route.split('/');return {bytes:queue.chunk(device,id,sha)};}}),
    startSidecar:({onEvent})=>{
      const work=Promise.withResolvers();
      let running=true;
      return {get running(){return running;},call(){
        queueMicrotask(()=>void onEvent({type:'permit_request',id:'step',step:0}));
        return {promise:work.promise};
      },send(message){
        if(message.cmd==='permit'&&++permits===1)queueMicrotask(()=>{
          void onEvent({type:'loaded',id:'step'});
          void onEvent({type:'step',id:'step',step:1,loss:1,supervised_tokens:2,compute_ms:1});
          void onEvent({type:'permit_request',id:'step',step:2});
        });
        if(message.cmd==='release_mlx_cache')warning.resolve();
        if(message.cmd==='stop')work.reject(Object.assign(Error('test stopped'),{code:'STOPPED'}));
      },kill(){killed=true;running=false;work.reject(Object.assign(Error('test sidecar killed'),{code:'SIDECAR_EXIT'}));},
      async stop(){running=false;}};
    }});
  try{
    worker.start();
    await warning.promise;
    assert.equal(worker.state.reason,'memory_warning');
    assert.equal(permits,1,'the final export did not receive a permit');
    sense('critical');
    assert.equal(await released.promise,'RESOURCE_POLICY_BLOCKED');
    assert.ok(killed);
    assert.equal(worker.outbox.all().length,0);
    assert.equal(reg.get(expert.id).checkpoint.hash,leases[0].parent);
    assert.deepEqual(queue.list()[0].accepted_position,{epoch:0,index:0});
    assert.equal(queue.list()[0].id,run.id);
    for(let i=0;i<=10;i++){at+=1000;sense('normal');}
    const replacement=await next.promise;
    assert.equal(replacement.parent,leases[0].parent);
    assert.notEqual(replacement.id,leases[0].id);
    assert.equal(replacement.artifacts[1].sha256,leases[0].artifacts[1].sha256);
  }finally{await worker.stop();reg.close();}
});

test('expert configuration chooses an audited context and one fixed schema before creating any checkpoint',()=>{
  const digest='1'.repeat(64),other='2'.repeat(64);
  const detected={id:digest,layers:8,width:32,intermediate:64,parameters:1000,context:256,
    tokenizer_sha256:digest,architecture_sha256:digest,variant_id:'cpu-test'};
  const base={group_audited:true,tokenizer_hash:digest,license:'CC0-1.0'};
  const candidates=[{...base,id:'audited@256',max_length:256,manifest_hash:digest},{...base,id:'audited@64',max_length:64,manifest_hash:other}];
  const selected=selectExpertConfiguration({model_id:digest,kind:'ffa-lora',layers:[1,2,3,4],rank:8},detected,candidates,
    (e,d)=>d.max_length<=64&&e.layers.length<=2&&e.rank<=4?['worker']:null);
  assert.equal(selected.dataset_sha256,other);
  assert.deepEqual(selected.layers,[3,4]);
  assert.equal(selected.rank,4);
  assert.equal(selected.max_length,64);
});

test('supervised Python sidecar enforces UTF-8 even under a different locale',()=>{
  const env=sidecarEnv(1,{PYTHONIOENCODING:'cp1251',PYTHONUTF8:'0'});
  assert.equal(env.PYTHONIOENCODING,'utf-8');
  assert.equal(env.PYTHONUTF8,'1');
});

test('Fusion round progression, admission and late receipts survive reopening the production queue',()=>{
  const root=tmp('fusion-rounds-'),weights=path.join(root,'delta.safetensors');
  const digest='1'.repeat(64);
  const train=Array.from({length:13},(_,i)=>({input_ids:[1,i+2],target_mask:[0,1]}));
  let clock=100,eligible=false,unavailable=null,ram=8*2**30,registry=openFusion(root);
  const device=id=>({id,state:'active',online:true,heartbeat_age_ms:1,status:{eligible:eligible&&id!==unavailable},
    capabilities:{backend:'torch-cpu-test',preflight_ok:true,variants:[{files_digest:digest}]},
    metrics:{fusion_opt_in:1,fusion_duty_pct:20,ram_available_bytes:ram,ram_sample_age_ms:0,fusion_transport_age_ms:0,
      traffic_remaining:2**30,fusion_cache_bytes:2**30}});
  const makeQueue=()=>createFusionQueue(registry,{now:()=>clock,devices:()=>['a','b'].map(device),readTrain:(_id,_digest,start,n)=>train.slice(start,start+n)});
  let queue=makeQueue();
  const worker={consent:true,backend:'torch-cpu-test',model_sha256:digest,available_bytes:2**30};
  const base={revision:'fixture',backbone_sha256:digest,architecture_sha256:digest,tokenizer_sha256:digest,layers:1,width:4,parameters:10};
  const tensors=['A','B'].map(k=>({name:'layers.0.fusion.'+k,dtype:'F32',shape:k==='A'?[2,4]:[4,2]}));
  const expert=registry.create({kind:'ffa-lora',base,key:'code',name:'Code',domain:'code',layers:[0],rank:2,alpha:4,tensors,
    license:'CC0-1.0',dataset_sha256:'a'.repeat(64),training:{...training,local_steps:1}});
  const config={expertId:expert.id,modelDigest:digest,backend:'torch-cpu-test',maxLength:4,validation:rows,dataset:'fixture@1',trainCount:train.length,
    quorum:2,devices:['a','b'],schedule:{rounds:5,epochs:1,tokenBudget:10}};
  const validation={control:{nll_sum:6,tokens:3},candidate:{nll_sum:3,tokens:3}};
  const extract=m=>JSON.parse(registry.cas.get(m.artifacts[1].sha256)).rows[0].input_ids[1];
  fs.writeFileSync(weights,encode({[tensors[1].name]:{shape:[4,2],data:new Float32Array(8).fill(.1)}}));
  const send=(id,m)=>queue.result(id,m.id,{artifact:indexStoredFile(weights),tokens:1},weights);
  try{
    const run=queue.start(config);
    registry.db.exec('DROP TABLE fusion_decisions');
    registry.close();registry=openFusion(root);queue=makeQueue();
    const backup=fs.readdirSync(path.join(root,'backups'))[0];
    const previous=new DatabaseSync(path.join(root,'backups',backup),{readOnly:true});
    try{assert.ok(previous.prepare('SELECT id FROM runs WHERE id=?').get(run.id));}finally{previous.close();}
    assert.equal(queue.claim('a',worker).decision.code,'RESOURCE_POLICY_BLOCKED','manual placement must honor eligibility');
    eligible=true;ram=1;
    assert.equal(queue.claim('a',worker).decision.code,'INSUFFICIENT_RAM','manual placement must honor memory');
    assert.equal(queue.list()[0].phase,'WAITING_FOR_RESOURCES');
    const recorded=queue.list()[0].decisions[0];
    clock+=1000;queue.claim('a',worker);
    assert.equal(queue.list()[0].decisions[0].at,recorded.at,'do not persist repeated polling as separate events');
    ram=8*2**30;
    const seen=[];
    for(let round=1;round<=5;round++){
      const a=queue.claim('a',worker).task.manifest,b=queue.claim('b',worker).task.manifest;
      assert.equal(a.round,round);
      seen.push(extract(a),extract(b));
      clock=a.expires+1;
      assert.throws(()=>queue.renew('a',a.id),{code:'LEASE_EXPIRED'});
      assert.equal(send('a',a).status,'accepted');
      registry.close();registry=openFusion(root);queue=makeQueue();
      assert.equal(queue.resultStatus('a',a.id).status,'accepted');
      assert.equal(send('a',a).status,'accepted');
      assert.equal(send('b',b).status,'committed');
      assert.equal(queue.resultStatus('a',a.id).status,'committed');
      assert.equal(send('a',a).checkpoint,queue.nextEvaluation().checkpoint);
      assert.equal(queue.nextEvaluation().expert.version,round+1);
      const item=queue.nextEvaluation();
      assert.equal(queue.finishEvaluation(run.id,validation,item.evaluation).status,round===5?'VALIDATED':'RUNNING');
    }
    assert.deepEqual(seen,[2,3,4,5,6,7,8,9,10,11]);
    assert.equal(queue.list()[0].plan.tokens,10);
    assert.deepEqual(queue.list()[0].next_position,{epoch:0,index:10});
    const parent=registry.get(expert.id).checkpoint.hash;
    const retryConfig={...config,devices:[],quorum:1,schedule:{rounds:8,epochs:1,tokenBudget:3}};
    const history=registry.versions(expert.id),historical=history.find(item=>item.version===2);
    assert.deepEqual(historical.train_cursor,{epoch:0,index:2});
    assert.ok(registry.compareVersions(expert.id,2,6).same_frozen);
    const branch=registry.clone(expert.id,2,{key:'code_parity',name:'Code parity',training:{lr:.0001},cursor_mode:'continue'});
    assert.deepEqual(branch.branch,{source_expert:expert.id,source_version:2,parent_sha256:historical.hash,
      cursor_mode:'continue',train_cursor:{epoch:0,index:2},optimizer_state:'reset_per_job'});
    assert.equal(branch.schema_sha256,expert.schema_sha256);
    assert.equal(branch.training.lr,.0001);
    assert.equal(registry.get(expert.id).checkpoint.hash,parent);
    const isolated=queue.start({...retryConfig,expertId:branch.id});
    const isolatedTask=queue.claim('a',worker).task.manifest;
    assert.equal(isolatedTask.parent,historical.hash);
    assert.equal(extract(isolatedTask),4);
    const progress=()=>JSON.parse(registry.db.prepare('SELECT progress FROM leases WHERE id=?').get(isolatedTask.id).progress);
    queue.renew('a',isolatedTask.id,{phase:'TRAINING',step:0});
    assert.equal(progress().loss,null);
    queue.renew('a',isolatedTask.id,{phase:'TRAINING',step:1,loss:1.42});
    queue.renew('a',isolatedTask.id,{phase:'UPLOADING',step:0});
    assert.equal(progress().loss,1.42);
    assert.equal(progress().step,1);
    assert.equal(progress().loss_step,1);
    queue.control(isolated.id,'stop');
    const next=queue.start(retryConfig);
    eligible=false;
    assert.equal(queue.claim('a',worker).task,null,'automatic placement must yield no lease when there are no eligible devices');
    eligible=true;
    const old=queue.claim('a',worker).task.manifest;
    assert.equal(old.parent,parent);
    assert.equal(extract(old),12);
    clock=old.expires+1;
    const replacement=queue.claim('a',worker).task.manifest;
    assert.notEqual(replacement.id,old.id);
    assert.throws(()=>send('a',old),{code:'STALE'});
    assert.deepEqual(queue.release('a',replacement.id,{reason:'INSUFFICIENT_RAM'}),{released:true});
    unavailable='a';
    const reassigned=queue.claim('b',worker).task.manifest;
    assert.equal(reassigned.parent,replacement.parent);
    assert.equal(extract(reassigned),extract(replacement));
    assert.throws(()=>send('a',replacement),{code:'STALE'});
    fs.writeFileSync(weights,encode({[tensors[1].name]:{shape:[4,2],data:new Float32Array(8).fill(.2)}}));
    const rejected=send('b',reassigned);
    assert.equal(rejected.status,'committed');
    assert.notEqual(rejected.checkpoint,parent);
    const item=queue.nextEvaluation(),failing={...validation,candidate:{nll_sum:9,tokens:3}};
    assert.equal(queue.finishEvaluation(next.id,failing,item.evaluation).status,'REJECTED_QUALITY');
    assert.equal(queue.claim('b',worker).task,null,'rejected candidates cannot receive another round');
    assert.deepEqual(queue.list()[0].accepted_position,{epoch:0,index:10});
    registry.close();registry=openFusion(root);queue=makeQueue();
    const retry=queue.start(retryConfig),task=queue.claim('b',worker).task.manifest;
    assert.equal(task.parent,parent);
    assert.equal(extract(task),12,'the failed attempt did not advance the accepted cursor');
    const candidate=send('b',task);
    assert.equal(candidate.checkpoint,rejected.checkpoint,'identical candidate bytes can belong to distinct attempts');
    assert.equal(candidate.version,rejected.version+1);
    assert.throws(()=>queue.finishEvaluation(retry.id,failing,item.evaluation),{code:'STALE'});
    const attempt=queue.nextEvaluation();
    assert.throws(()=>queue.finishEvaluation(retry.id,{...validation,candidate:{nll_sum:3,tokens:4}},attempt.evaluation),{code:'TOKEN_MISMATCH'});
    queue.failEvaluation(retry.id,attempt.evaluation,'TOKEN_MISMATCH');
    assert.equal(queue.list()[0].status,'PAUSED_EVALUATION');
    assert.equal(registry.get(expert.id).checkpoint.assessment,null);
    queue.control(retry.id,'resume');
    const current=queue.nextEvaluation();
    assert.throws(()=>queue.finishEvaluation(retry.id,validation,attempt.evaluation),{code:'STALE'});
    assert.equal(queue.finishEvaluation(retry.id,validation,current.evaluation).status,'RUNNING');
    assert.deepEqual(queue.list()[0].accepted_position,{epoch:0,index:11});
  }finally{registry.close();}
});

test('Fusion explains the MSI deficit and fails closed on missing or stale hardware telemetry',()=>{
  const expert={base:{width:3072,layers:26,parameters:3849090048},runtimes:['cuda-nf4','mlx'],layers:[12,13,14,15],bytes:786432,rank:8,
    tensors:Array.from({length:4},(_,i)=>({name:`layers.${i+12}.fusion.B`,shape:[3072,8],trainable:true})),training:{optimizer:'adamw'}};
  const cfg={maxLength:256,modelDigest:'hash',modelLayout:{textParameters:3429006336,vocab:131072,intermediate:9216},weight:{bytes:786432}};
  const d={id:'msi',state:'active',online:true,heartbeat_age_ms:100,status:{eligible:true},
    capabilities:{backend:'cuda',preflight_ok:true,preflight_max_length:256,variants:[{files_digest:'hash'}],memory_total_bytes:8518041600},
    metrics:{fusion_opt_in:1,fusion_duty_pct:50,temperature_c:44,ram_available_bytes:7240351744,traffic_remaining:10240000000,
      fusion_cache_bytes:21474836480,vram_used_bytes:2983198720,ram_sample_age_ms:100,gpu_sample_age_ms:200,fusion_transport_age_ms:0}};
  const validate=()=>fusionEligibility(d,{expert,cfg,task:{train:{bytes:4096}},compatible:()=>true,at:1000});
  const block=validate();assert.equal(block.code,'INSUFFICIENT_VRAM');
  assert.equal(block.available.vram_bytes,5534842880);
  assert.ok(Math.abs((block.required.vram_bytes-block.available.vram_bytes)/2**20-581.58)<1);
  const reserve=1.5*2**30;
  d.metrics.fusion_vram_reserve_bytes=reserve;
  d.metrics.vram_free_bytes=6.5*2**30;
  assert.equal(block.required.vram_bytes,6144678452);
  assert.equal(validate().code,'INSUFFICIENT_VRAM');
  d.metrics.vram_free_bytes=block.required.vram_bytes+reserve;
  for(const delta of [0,1]){
    d.metrics.vram_free_bytes=block.required.vram_bytes+reserve+delta;
    assert.equal(validate().code,null);
  }
  d.metrics.vram_free_bytes=block.required.vram_bytes+reserve-1;
  assert.equal(validate().code,'INSUFFICIENT_VRAM');
  delete d.metrics.fusion_vram_reserve_bytes;
  delete d.metrics.vram_free_bytes;
  d.capabilities.preflight_peak_bytes=5*2**30;
  const legacy=validate();
  assert.equal(legacy.footprint.backbone,block.footprint.backbone);
  assert.equal(legacy.required.vram_bytes,Math.max(block.required.vram_bytes,5*2**30));
  assert.equal(legacy.required.legacy_memory_observation.kind,'whole_workload_peak');
  assert.equal(legacy.required.requirement_source,'static_estimate');
  d.capabilities.preflight_peak_bytes=9*2**30;
  d.metrics.vram_free_bytes=6.5*2**30;
  assert.equal(validate().required.vram_bytes,block.required.vram_bytes);
  assert.equal(validate().code,null);
  delete d.capabilities.preflight_peak_bytes;
  delete d.metrics.vram_free_bytes;
  d.metrics.vram_used_bytes=0;
  assert.equal(validate().available.vram_bytes,null);
  d.metrics.vram_free_bytes=5480000000;
  assert.equal(validate().available.vram_source,'nvidia-smi:memory.free');
  d.metrics.temperature_c=null;assert.equal(validate().code,'TEMPERATURE_UNAVAILABLE');
  d.metrics.temperature_c=44;d.metrics.gpu_sample_age_ms=30000;assert.equal(validate().code,'TELEMETRY_STALE');
  for(const key of ['gpu_sample_age_ms','ram_sample_age_ms']){
    d.metrics.gpu_sample_age_ms=200;
    for(const value of [undefined,null,NaN,-1,19901]){
      if(value===undefined)delete d.metrics[key];else d.metrics[key]=value;
      assert.equal(validate().code,'TELEMETRY_STALE',`${key}: ${value}`);
    }
    d.metrics[key]=19900;
    assert.notEqual(validate().code,'TELEMETRY_STALE');
    d.metrics[key]=100;
  }
  d.metrics.fusion_transport_age_ms=19900;assert.equal(validate().code,'TELEMETRY_STALE');
  d.metrics.fusion_transport_age_ms=0;
  d.metrics.fusion_telemetry_version=2;assert.equal(validate().code,'TELEMETRY_STALE');
  d.metrics.fusion_telemetry_version=1;
  d.metrics.fusion_opt_in=0;assert.equal(validate().code,'FUSION_DISABLED');
  d.metrics.fusion_opt_in=1;d.capabilities.backend='mlx';d.metrics.ram_available_bytes=4219830272;
  assert.equal(validate().code,'TELEMETRY_STALE');
  d.metrics.unified_memory=unifiedBudget({available:4219830272,reserve:2**31,total:16*2**30,pressure:'normal',source:'vm_stat'});
  assert.equal(validate().code,'INSUFFICIENT_RAM');
  assert.equal(validate().available.unified_memory.budget_bytes,4219830272-2**31);
  assert.equal(parseNvidiaLine('RTX, 2, 900, 8000, 44, 20, 7000').memory_free_bytes,7000*2**20);
  assert.equal(parseNvidiaLine('RTX, 2, , 8000, 44, 20, N/A').memory_used_bytes,null);
});

test('Fusion rejects invalid FFN modes and malformed explicit composition modules',async()=>{
  const digest='1'.repeat(64),detected={id:digest,layers:2,width:3072,intermediate:512,parameters:1000,context:256,kv_width:1024,
    tokenizer_sha256:digest,architecture_sha256:digest,variant_id:'cpu-test'};
  const dataset={group_audited:true,tokenizer_hash:digest,license:'CC0-1.0',manifest_hash:digest};
  const input={model_id:digest,kind:'ffn',layers:[0,1]};
  const count=mode=>buildExpert({...input,...mode},detected,dataset).tensors.filter(t=>t.trainable!==false)
    .reduce((n,t)=>n+t.shape[0]*t.shape[1],0);
  assert.equal(count({}),9437184);
  assert.equal(count({training_mode:'down'}),3145728);
  for(const mode of [null,'dowm',false,{}])assert.throws(()=>count({training_mode:mode}),{code:'INVALID_SCHEMA'});
  const lab=createFusionLab(tmp('fusion-estimate-'),{inputs:()=>({model:detected,datasets:[dataset]})});
  const estimate=training_mode=>lab.handle('POST','estimate',{...input,count:1,intermediate:512,training_mode});
  assert.equal((await estimate('full')).gradient_bytes-(await estimate('down')).gradient_bytes,4*(9437184-3145728));
  await assert.rejects(estimate(null),{code:'INVALID_SCHEMA'});
  const registry=openFusion(tmp('fusion-schema-'));
  try{
    const {base}=buildExpert(input,detected,dataset);
    for(const invalid of [{router:null},{loop:[]},{loop:{passes:null}},{router:{mode:null}},{router:{top_k:null}}])
      assert.throws(()=>registry.assemble({base,experts:[],...invalid}),{code:'INVALID_SCHEMA'});
    assert.equal(registry.compositions().length,0);
  }finally{registry.close();}
});

test('different slot step limits preserve exact supervised tokens and sequence position',()=>{
  const trainingRows=Array.from({length:10},(_,i)=>({input_ids:[1,i+2,1],target_mask:[0,1,i%2]}));
  const blobs=new Map(),cas={put:bytes=>{const h=sha256(bytes);blobs.set(h,JSON.parse(bytes));return h;}};
  const cap=adaptiveStepCap(5,{wallMs:150000,steps:5,leaseMs:120000});
  assert.equal(cap,2);
  const plan=planRound({plan:{tokenBudget:9,tokens:0,endEpoch:1},position:{epoch:0,index:0},trainCount:10,quorum:2,maxLength:8,
    expert:{training:{local_steps:5,grad_accum:1},dataset_sha256:'a'.repeat(64)},read:(offset,n)=>trainingRows.slice(offset,offset+n),cas,stepCaps:[cap,5]});
  assert.deepEqual(plan.tasks.map(x=>x.steps),[2,4]);
  assert.deepEqual(plan.tasks.flatMap(t=>blobs.get(t.train.sha256).rows.map(r=>r.input_ids[1])),[2,3,4,5,6,7]);
  assert.equal(plan.tokens,9);
  assert.deepEqual(plan.next,{epoch:0,index:6});
});

test('masked file FedAvg uses a per-tensor denominator and retains untouched and frozen parameters',()=>{
  const root=tmp('fusion-masked-reducer-');
  const names=['A','B','C','D'];
  const schema=names.map(name=>({name,shape:[1],dtype:'F32',trainable:name!=='A'}));
  const files=Object.fromEntries(['base','left','right','out'].map(n=>[n,path.join(root,n+'.safetensors')]));
  createTensorFile(files.base,schema,(_k,v)=>v.fill(2));
  createTensorFile(files.left,schema.filter(t=>['B','C'].includes(t.name)),(k,v)=>v.fill(k==='B'?1:8));
  createTensorFile(files.right,schema.filter(t=>t.name==='B'),(_k,v)=>v.fill(5));
  const args={base:files.base,output:files.out,schema,updates:[{id:'l',device:'l',tokens:1,file:files.left,mask:['B','C']},
    {id:'r',device:'r',tokens:3,file:files.right,mask:['B']}]};
  assert.throws(()=>aggregateTensorFiles({...args,updates:[{...args.updates[0],mask:['A']}]}),{code:'INVALID_SCHEMA'});
  assert.throws(()=>aggregateTensorFiles({...args,requiredCoverage:['B','C','D']}),{code:'INVALID_SCHEMA'});
  assert.equal(fs.existsSync(files.out),false);
  const result=aggregateTensorFiles(args),values=decode(fs.readFileSync(files.out)).tensors;
  assert.deepEqual(names.map(k=>values[k].data[0]),[2,4,8,2]);
  assert.equal(result.frozen,verifyTensorFile(files.base,schema).frozen);
});

test('Fusion memory admission counts FFN gradients, AdamW state and temporary allocations',()=>{
  const model={base:{width:3072,layers:26,parameters:3300000000},layers:[4],bytes:324*2**20,rank:null,
    tensors:['gate','up','down'].map(name=>({name:`layers.4.fusion.${name}.weight`,shape:[9216,3072],trainable:true})),training:{optimizer:'adamw'}};
  const footprint=fusionFootprint(model,{backend:'cuda',context:256,modelLayout:{vocab:131072,intermediate:9216}});
  assert.equal(footprint.weights,324*2**20);
  assert.equal(footprint.gradients,footprint.weights);
  assert.equal(footprint.optimizer,2*footprint.weights);
  assert.ok(footprint.activations>0&&footprint.temporary>footprint.weights);
  assert.equal(assessTrainingMemory(footprint,{ram:16*2**30,vram:footprint.vram-1,backend:'cuda'}).code,'INSUFFICIENT_VRAM');
  assert.equal(assessTrainingMemory(footprint,{ram:16*2**30,vram:footprint.vram-footprint.backbone,
    resident:footprint.backbone,backend:'cuda'}).code,null);
});

test('disk FedAvg keeps canonical frozen tensors and rejects duplicate, non-finite or off-schema updates',()=>{
  const root=tmp('fusion-disk-numeric-');
  const A={name:'layers.0.fusion.A',shape:[2,4],dtype:'F32',trainable:false};
  const B={name:'layers.0.fusion.B',shape:[4,2],dtype:'F32',trainable:true};
  const [base,one,two,result]=['base','one','two','result'].map(n=>path.join(root,n+'.safetensors'));
  try{
    createTensorFile(base,[A,B],(k,v)=>v.fill(k===A.name?1:0));
    createTensorFile(one,[B],(_k,v)=>v.fill(1));
    createTensorFile(two,[B],(_k,v)=>v.fill(3));
    const first={id:'one',device:'one',tokens:1,file:one},second={id:'two',device:'two',tokens:3,file:two};
    const opts={base,output:result,schema:[A,B],minDevices:2,updates:[first,second]};
    const r=aggregateTensorFiles(opts);
    assert.equal(r.frozen,verifyTensorFile(base,[A,B]).frozen);
    assert.equal(r.frozen,sha256(encode({[A.name]:{shape:A.shape,data:new Float32Array(8).fill(1)}})));
    assert.deepEqual([...decode(fs.readFileSync(result)).tensors[B.name].data],new Array(8).fill(2.5));
    assert.throws(()=>aggregateTensorFiles({...opts,updates:[first,{...second,device:'one'}]}),{code:'CONFLICT'});
    assert.throws(()=>checkUpdateFile(base,one,[A,B],1),{code:'UPDATE_NORM_LIMIT'});
    const fd=fs.openSync(one,'r+');
    try{const bad=Buffer.alloc(4);bad.writeFloatLE(Infinity);fs.writeSync(fd,bad,0,4,fs.fstatSync(fd).size-4);}finally{fs.closeSync(fd);}
    assert.throws(()=>checkUpdateFile(base,one,[A,B]),{code:'NONFINITE'});
    assert.throws(()=>checkUpdateFile(base,two,[A,{...B,shape:[8,1]}]),{code:'INVALID_TENSOR'});
  }finally{for(const file of fs.readdirSync(root))fs.unlinkSync(path.join(root,file));fs.rmdirSync(root);}
});

test('detected architecture drives the builder and the live sidecar trains, evaluates and reuses a local backbone',{
  skip:!py,timeout:120000
},async t=>{
  const model=tinyModel(),root=tmp('fusion-worker-');
  const events=[];
  const sc=startSidecar({python:py,threads:1,extraEnv:{KVALAH_COMPUTE_TEST:'1',CUDA_VISIBLE_DEVICES:''},onEvent:e=>{
    events.push(e);
    if(e.type==='permit_request')sc.send({cmd:'permit',id:e.id});
  }});
  try{
    const verified=await sc.call('verify_model',{model_dir:model}).promise;
    const detected=detectBase({model_dir:model,files_digest:verified.files_digest,architecture_ok:true,variant_id:'cpu-test'});
    assert.equal(detected.layers,2);
    assert.equal(detected.width,64);
    assert.ok(detected.parameters>0);
    const dataset={id:'verified@1',license:'CC0-1.0',group_audited:true,manifest_hash:'a'.repeat(64),tokenizer_hash:detected.tokenizer_sha256};
    const input={model_id:detected.id,dataset_id:dataset.id,key:'code',name:'Code',kind:'ffa-lora',domain:'code',layers:[0],rank:4,alpha:8,training};
    const lab=createFusionLab(path.join(root,'lab'),{inputs:()=>({model:detected,datasets:[dataset]})});
    try{
      assert.equal((await lab.handle('GET','state',{})).builder.model.vocab,detected.vocab);
      await assert.rejects(lab.handle('POST','estimate',{model_id:'not-installed'}),{code:'MODEL_REQUIRED'});
      const estimate=await lab.handle('POST','estimate',{model_id:detected.id,count:1,intermediate:32,layers:[0,1],loop:{start:0,end:1,passes:2}});
      assert.equal(estimate.logical_layers,3);
      const e=await lab.handle('POST','expert/create',input);
      assert.deepEqual(e.tensors.map(s=>[s.shape,s.trainable]),[[[4,64],false],[[64,4],true]]);
      await assert.rejects(lab.handle('POST','expert/create',{...input,dataset_id:'wrong'}),{code:'DATASET_REQUIRED'});
      assert.throws(()=>buildExpert(input,detected,{...dataset,tokenizer_hash:'b'.repeat(64)}),{code:'MODEL_UNVERIFIED'});
    }finally{lab.close();}

    const makeArtifact=(name,value)=>{
      const file=path.join(root,name),bytes=Buffer.isBuffer(value)?value:Buffer.from(JSON.stringify(value));
      fs.writeFileSync(file,bytes);
      return {file,hash:sha256(bytes)};
    };
    const train=makeArtifact('train.json',{split:'train',rows});
    const validation=makeArtifact('validation.json',{split:'validation',rows});
    for(const kind of ['ffa-lora','lora','ffn']){
      const e=buildExpert({...input,kind,intermediate:32},detected,dataset);
      const values=Object.fromEntries(e.tensors.map(s=>[s.name,{shape:s.shape,data:Float32Array.from({length:s.shape.reduce((a,b)=>a*b,1)},(_,i)=>
        s.name.endsWith('.B')||s.name.endsWith('down.weight')?0:((i%11)-5)/100)}]));
      const ck=makeArtifact(`${kind}.safetensors`,encode(values)),result=path.join(root,`${kind}.out.safetensors`);
      const spec={key:e.key,kind,layers:e.layers,rank:e.rank,alpha:e.alpha,intermediate:32};
      const args={backend:'torch-cpu-test',model_files_digest:verified.files_digest,expert:spec,checkpoint_sha256:ck.hash,max_length:32,
        rows_sha256:train.hash,training,expected_supervised_tokens:3,retain_model:true,
        paths:{model_dir:model,rows:train.file,checkpoint:ck.file,result}};
      const trained=await sc.call('fusion_train',args).promise;
      assert.equal(trained.model_cache_hit,kind!=='ffa-lora');
      assert.equal(trained.supervised_tokens,3);
      assert.equal(trained.frozen_unchanged,true);
      const data=decode(fs.readFileSync(result)).tensors;
      assert.deepEqual(Object.keys(data).sort(),e.tensors.filter(t=>t.trainable!==false).map(t=>t.name).sort());
      assert.ok(Object.entries(data).some(([k,v])=>v.data.some((x,i)=>x!==values[k].data[i])));
      const composed=makeArtifact(`${kind}.trained.safetensors`,encode({...values,...data}));
      const assessed=await sc.call('fusion_evaluate',{...args,checkpoint_sha256:composed.hash,rows_sha256:validation.hash,
        paths:{...args.paths,checkpoint:composed.file,rows:validation.file}}).promise;
      assert.equal(assessed.control.tokens,3);
      assert.equal(assessed.candidate.tokens,3);
      assert.ok(Number.isFinite(assessed.candidate.nll_sum));
      if(kind==='ffn'){
        const composed={backend:'torch-cpu-test',model_files_digest:verified.files_digest,experts:[{spec,checkpoint:ck.file,sha256:ck.hash,
          validation:validation.file,validation_sha256:validation.hash}],router:{mode:'uniform',top_k:1},loop:{start:0,end:2,passes:2},max_length:96,
          paths:{model_dir:model}};
        const comparison=await sc.call('fusion_compare',composed).promise;
        assert.equal(comparison.tokens,3);
        assert.ok(Number.isFinite(comparison.candidate_nll));
        const prompt='Сколько будет 2 + 2? ё, й и 🧪.';
        const generated=await sc.call('fusion_generate',{...composed,prompt,max_new_tokens:192}).promise;
        assert.equal(typeof generated.text,'string');
        assert.equal(generated.prompt_sha256,sha256(Buffer.from(prompt,'utf8')));
        assert.ok(generated.generated_tokens<=96-generated.prompt_tokens);
        assert.ok(generated.expert_selections[spec.key]>0);
        assert.match(generated.prompt_ids_sha256,/^[a-f0-9]{64}$/);
        await assert.rejects(sc.call('fusion_generate',{...composed,prompt:'\ud800'}).promise,{code:'INVALID_SCHEMA'});
      }
    }
    assert.equal(events.filter(e=>e.type==='step').length,6);
    assert.deepEqual(await sc.call('release_model').promise,{resident:false});
  }finally{await sc.stop(4000);}
});

for(const partition of ['full','layers'])test(`production Compute Worker recovers uploads and validates ${partition} Fusion updates`,{
  skip:!py,timeout:120000
},async()=>{
  const model=tinyModel(),root=tmp('fusion-coordinator-'),fusion=path.join(root,'fusion');
  const rt={python:py,backend:'torch-cpu-test',model_dir:model,variant_id:'cpu-test',threads:1};
  const svc=createCoordinatorService({dir:path.join(root,'coordinator'),evaluator:()=>rt,tickMs:100});
  const reg=openFusion(fusion),workers=[],failures=[],storageEvents=[];
  let lost=false,outage=false,permitInterrupted=false,peer=null;
  try{
    const verified=await svc.verifyModel({python:py,model_dir:model});
    rt.files_digest=verified.files_digest;
    const detected=detectBase({...rt,architecture_ok:true});
    const data=await svc.importDataset({fixture:true,dataset_id:'fusion-auto',revision:'1',profile_id:'tiny-test-ffa-r4',max_length:96,runtime:rt});
    const dataset=svc.coord.listDatasets().find(d=>d.id===data.id);
    const e=reg.create({...buildExpert({model_id:detected.id,key:'math',name:'Math',kind:'ffa-lora',domain:'math',
      layers:partition==='layers'?[0,1]:[0],rank:4,alpha:8,training},detected,dataset),storage:'file'});
    const {port}=await svc.start({bindIp:'127.0.0.1',port:0});
    for(const alias of ['a','b']){
      const local=path.join(root,'worker-'+alias),identity=await createIdentity(path.join(local,'id'),fileSecretBox);
      const link=await pairWithCoordinator({pairing:svc.createPairing().pairing,identity,alias});
      svc.coord.approveDevice(identity.device_id);
      const governor=createGovernor({stateDir:local,policy:{...DEFAULT_POLICY,profile:'full',gpu_target_pct:100,cpu_target_pct:10,
        only_idle:false,only_ac:false,pause_on_games:false,fusion_training:true,fusion_peer_downloads:partition==='full'}});
      governor.setEnabled(true);governor.setSensors({ram_free_bytes:8*2**30});
      const sensor=setInterval(()=>governor.setSensors({ram_free_bytes:8*2**30}),5000);sensor.unref();
      const w=createWorker({stateDir:local,identity,link,governor,runtime:{...rt,profile_id:'tiny-test-ffa-r4'},
        capabilities:()=>({backend:rt.backend,preflight_ok:true,runtime_version:'test',variants:[{profile_id:'tiny-test-ffa-r4',variant_id:'cpu-test',files_digest:rt.files_digest}]}),
        startSidecar:o=>startSidecar({...o,threads:1}),onEvent:e=>{
          if(e.code==='worker.error')failures.push(e);
          if(e.code==='fusion.storage_part')storageEvents.push(e);
        },
        makeClient:opts=>{
          const c=createClient(opts);
          return Object.create(c,{post:{value:async(route,...args)=>{
            if(partition==='layers'&&!permitInterrupted&&route.endsWith('/renew')&&args[0]?.phase==='TRAINING'&&
              args[0].step===1&&args[0].loss===undefined){
              permitInterrupted=true;throw Object.assign(Error('renewal interrupted between optimizer steps'),{code:'UNAVAILABLE'});
            }
            if(route.endsWith('/upload/begin')&&!outage){
              outage=true;
              await svc.stop();
              try{await assert.rejects(c.post(route,...args));}
              finally{await svc.start({bindIp:'127.0.0.1',port});}
              throw Object.assign(Error('coordinator stopped before upload'),{code:'UNAVAILABLE'});
            }
            const result=await c.post(route,...args);
            if(route.endsWith('/upload/complete')&&!lost){lost=true;throw Object.assign(Error('lost receipt'),{code:'UNAVAILABLE'});}
            return result;
          }}});
        }});
      workers.push({w,sensor,id:identity.device_id});
    }
    const plan=svc.startFusion({expert_id:e.id,dataset_id:data.id,model_sha256:rt.files_digest,devices:[],quorum:2,share_train:true,partition});
    assert.ok(plan.id);
    if(partition==='full'){
      const bundle=path.join(root,'replica');
      fs.mkdirSync(bundle);
      const {file,envelope}=storageManifest(reg,e.id,1);
      fs.copyFileSync(file,path.join(bundle,'weights.safetensors'));
      fs.writeFileSync(path.join(bundle,'storage-manifest.json'),JSON.stringify(envelope));
      peer=createFusionStoragePeer({root:path.join(root,'storage'),id:'replica',bindIp:'127.0.0.1',publicKey:reg.publicKey,
        artifactDirs:[bundle],maxBytesPerDay:1024**2,consent:true});
      fs.writeFileSync(path.join(fusion,'storage-peers.json'),JSON.stringify([await peer.start()]));
    }
    svc.controlFusion(plan.id,'pause');
    assert.equal(svc.fusionRuns()[0].status,'PAUSED');
    svc.controlFusion(plan.id,'resume');
    for(const {w} of workers)w.start();
    const until=Date.now()+65000;
    while(Date.now()<until&&(!['VALIDATED','REJECTED_QUALITY'].includes(svc.fusionRuns()[0].status)||workers.some(({w})=>w.state.metrics.tasks_accepted!==1)))await delay(250);
    const [run]=svc.fusionRuns(),ready=reg.get(e.id);
    assert.ok(['VALIDATED','REJECTED_QUALITY'].includes(run.status),JSON.stringify({run,failures:failures.slice(0,4),states:workers.map(x=>x.w.state.state)}));
    assert.ok(ready.checkpoint.assessment);
    assert.equal(run.accepted_rounds,Number(ready.checkpoint.assessment.passed));
    assert.equal(run.last_evaluated.supervised_tokens,run.validation.supervised_tokens);
    assert.equal(ready.version,2);
    assert.ok(reg.weightLayout(ready.checkpoint.hash));
    const exported=reg.exportExpert(ready.id,2);
    assert.equal(reg.importExpertFile(exported.envelope,exported.weight_file,reg.publicKey).checkpoint.hash,ready.checkpoint.hash);
    assert.equal(ready.checkpoint.frozen,reg.get(e.id,1).checkpoint.frozen);
    assert.equal(run.leases.filter(l=>l.state==='committed').length,2);
    assert.equal(new Set(run.leases.filter(l=>l.state==='committed').map(l=>l.device)).size,2);
    assert.ok(run.leases.every(l=>l.telemetry?.compute_ms>0&&l.telemetry?.supervised_tokens>0));
    const receipts=reg.db.prepare("SELECT result FROM leases WHERE run=? AND state='committed'").all(plan.id).map(x=>JSON.parse(x.result));
    if(partition==='layers'){
      assert.equal(ready.checkpoint.metrics.algorithm,'masked-fedavg');
      assert.deepEqual(receipts.flatMap(x=>x.parameter_mask).sort(),e.tensors.filter(t=>t.trainable).map(t=>t.name));
    }
    assert.equal(lost,true);
    assert.equal(outage,true);
    if(partition==='layers')assert.equal(permitInterrupted,true);
    if(peer){
      assert.equal(storageEvents.length,2,'both workers used the configured storage peer for the parent checkpoint');
      assert.equal(peer.traffic.bytes,2*fs.statSync(reg.weightFile(receipts[0].parent)).size);
    }
    if(partition==='full'){
      const validation=await svc.evaluateExpertVersion({id:e.id,version:1});
      assert.equal(validation.checkpoint_sha256,reg.get(e.id,1).checkpoint.hash);
      assert.equal(validation.tokens,run.validation.supervised_tokens);
      assert.equal(reg.versions(e.id).find(v=>v.version===1).measurements[0].nll,validation.nll);
      assert.equal(reg.get(e.id).checkpoint.hash,ready.checkpoint.hash);
    }
    for(const {w} of workers)assert.equal(w.state.metrics.optimizer_steps,2);
    assert.ok(workers.some(({w})=>w.outbox.all().some(entry=>entry.state==='committed')));
  }finally{
    for(const {w,sensor} of workers){clearInterval(sensor);await w.stop();}
    await peer?.stop();
    await svc.close();reg.close();
  }
});

test('scheduled Router and Loop stages restore parameters after restart, validate and export a signed composition',{
  skip:!py,timeout:150000
},async()=>{
  const model=tinyModel(),root=tmp('fusion-compose-'),dir=path.join(root,'coordinator'),reg=openFusion(path.join(root,'fusion'));
  const rt={python:py,backend:'torch-cpu-test',model_dir:model,variant_id:'cpu-test',threads:1,extraEnv:{KVALAH_COMPUTE_TEST:'1',CUDA_VISIBLE_DEVICES:''}};
  let canRun=true;
  const failures=[];
  const service=()=>createCoordinatorService({dir,evaluator:()=>rt,tickMs:200,canRunHeavy:()=>({run:canRun}),log:l=>failures.push(l)});
  let svc=service();
  const wait=async predicate=>{
    for(let tries=0;tries<600;tries++){
      const job=svc.compositionRuns()[0];
      if(predicate(job))return job;
      assert.notEqual(job?.state,'FAILED',JSON.stringify({job,failures:failures.slice(-8)}));
      await delay(150);
    }
    assert.fail(JSON.stringify({jobs:svc.compositionRuns(),failures:failures.slice(-8)}));
  };
  try{
    rt.files_digest=(await svc.verifyModel({python:py,model_dir:model})).files_digest;
    const detected=detectBase({...rt,architecture_ok:true});
    const data=await svc.importDataset({fixture:true,dataset_id:'fusion-comp',revision:'1',profile_id:'tiny-test-ffa-r4',max_length:96,runtime:rt});
    const ds=svc.coord.listDatasets().find(x=>x.id===data.id);
    const experts=['code','math'].map((key,i)=>{
      const e=reg.create(buildExpert({model_id:detected.id,key,name:key,kind:'ffa-lora',domain:key,layers:[0],rank:4,alpha:8,training},detected,ds));
      reg.change(e.id,'CREATED','PROVISIONING');
      const tensors=Object.fromEntries(e.tensors.map(t=>[t.name,{shape:t.shape,
        data:Float32Array.from({length:t.shape[0]*t.shape[1]},(_,j)=>.01*((j*(i+1)+i)%13-6))}]));
      const v=reg.checkpoint(e.id,encode(tensors));
      reg.change(e.id,'PROVISIONING','READY');reg.change(e.id,'READY','EVALUATING');
      reg.assessExpert(e.id,{version:v.version,dataset_sha256:'c'.repeat(64),control_nll:2,candidate_nll:1.5});
      return {id:e.id,version:v.version};
    });
    canRun=false;
    await svc.start({bindIp:'127.0.0.1',port:0});
    const job=await svc.evaluateComposition({experts,router_mode:'token',top_k:1,fit_loop:true,loop:{start:0,end:2,passes:2},steps:4});
    svc.controlComposition(job.id,'pause');
    assert.equal(svc.compositionRuns()[0].state,'PAUSED');
    svc.controlComposition(job.id,'resume');
    canRun=true;
    const trained=await wait(job=>job?.stages[0].state==='DONE');
    const router=trained.stages[0].result.sha256;
    assert.equal(trained.stages[0].result.steps,4);
    assert.ok(trained.stages[0].result.max_gradient_norm>0);
    canRun=false;
    await svc.close();svc=service();
    await svc.start({bindIp:'127.0.0.1',port:0});
    assert.equal(svc.compositionRuns()[0].stages[0].result.sha256,router);
    canRun=true;
    const finished=await wait(job=>job?.state==='DONE');
    const gates=finished.stages[1].result.sha256;
    assert.ok(finished.stages[1].result.max_gradient_norm>0);
    assert.equal(finished.stages[1].result.steps,4);
    const composition=reg.composition(finished.candidate);
    assert.equal(composition.envelope.manifest.router.sha256,router);
    assert.equal(composition.envelope.manifest.loop.sha256,gates);
    assert.ok(Number.isFinite(composition.assessment.candidate_nll));
    const bundle=reg.exportCompositionParameters(composition.hash);
    const imported=reg.importCompositionParameters(bundle.envelope,bundle.artifacts,reg.publicKey);
    assert.equal(imported.hash,composition.hash);
    assert.throws(()=>reg.importCompositionParameters(bundle.envelope,{...bundle.artifacts,router:Buffer.from('corrupt')},reg.publicKey),{code:'INVALID_SCHEMA'});
    const sc=startSidecar({python:py,threads:1,extraEnv:rt.extraEnv,onEvent:e=>{
      if(e.type==='permit_request')sc.send({cmd:'permit',id:e.id});
    }});
    try{
      for(const [name,bytes] of Object.entries(bundle.artifacts))fs.writeFileSync(path.join(root,name+'.safetensors'),bytes);
      const args={backend:rt.backend,paths:{model_dir:model},model_files_digest:rt.files_digest,
        experts:experts.map(ref=>{
          const e=reg.get(ref.id,ref.version);
          return {spec:{key:e.key,kind:e.kind,layers:e.layers,rank:e.rank,alpha:e.alpha},sha256:e.checkpoint.hash,checkpoint:reg.weightFile(e.checkpoint.hash)};
        }),router:composition.envelope.manifest.router,loop:composition.envelope.manifest.loop,
        router_weights:{file:path.join(root,'router.safetensors'),sha256:router},loop_weights:{file:path.join(root,'loop.safetensors'),sha256:gates},
        prompt:'What is 2 + 2?',max_new_tokens:5,max_length:96};
      const cached=await sc.call('fusion_generate',args).promise;
      const uncached=await sc.call('fusion_generate',{...args,use_cache:false}).promise;
      assert.ok(cached.elapsed_s>0&&uncached.elapsed_s>0);
      assert.deepEqual(cached,{...uncached,kv_cache:true,elapsed_s:cached.elapsed_s});
      assert.ok(cached.generated_tokens>0);
      await assert.rejects(sc.call('fusion_generate',{...args,loop_weights:{...args.loop_weights,sha256:'a'.repeat(64)}}).promise,{code:'HASH_MISMATCH'});
      const ten=Array.from({length:10},(_,i)=>({...args.experts[i%2],spec:{...args.experts[i%2].spec,key:`expert_${i}`}}));
      const scaled=await sc.call('fusion_generate',{...args,experts:ten,router:{mode:'uniform',top_k:1},loop:{start:0,end:0,passes:1},
        router_weights:null,loop_weights:null,max_new_tokens:1}).promise;
      assert.equal(scaled.generated_tokens,1);
    }finally{await sc.stop(4000);}
  }finally{await svc.close();reg.close();}
});
