import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import {checkEvaluationAssignment,evaluationProfile,evaluationRequirements,normalizeEvaluationReceipt} from '../../../compute/fusion/evaluation-protocol.mjs';
import {newKeyPair,signJSON} from '../../../compute/protocol/sign.mjs';
import {canonicalJSON,hashJSON,sha256} from '../../../compute/protocol/hash.mjs';
import {estimateFusionScale} from '../../../compute/fusion/scale-plan.mjs';
import {engramBucket} from '../../../compute/fusion/engram-address.mjs';

const [binary,output]=process.argv.slice(2);
const coordinator=newKeyPair(),worker=newKeyPair();
const runtime={os:'win32',os_version:'11',python:'3.12.10',mlx:null,torch:'2.9.1+cu128',sidecar:'0.4.0',kvalah:'v0.10.0-fusion.1.dev.8'};
const device='dev-'+'a'.repeat(32),at=1_000_000;
const signed=(data,key,type)=>JSON.stringify({[type]:data,signature:signJSON(key.privateKey,data)});
const artifact=kind=>{
  const bytes=Buffer.from(`synthetic artifact ${kind}`),sha=sha256(bytes);
  return {kind,sha256:sha,bytes:bytes.length,chunk_bytes:1024*1024,parts:[{sha256:sha,bytes:bytes.length}]};
};
const probe=(input,error)=>{
  const value=JSON.parse(execFileSync(path.resolve(binary),[],{input:canonicalJSON(input)+'\n',encoding:'utf8',timeout:15000,windowsHide:true}));
  if(error){assert.equal(value.status,'REJECTED');assert.equal(value.code,error);}
  else assert.equal(value.status,'PASS',value.message);
  return value;
};
const cases=[];
const model=sha256('synthetic model identity');
const rule={require_all_slots:true,exact_tokens:true,frozen_tensors:'unchanged',metric:'validation_nll',
  min_relative_improvement:.01,max_relative_perplexity_growth:.02};

function run(mode,split) {
  const rows=artifact(split),data=artifact('manifest'),checkpoint=mode==='bare'?null:artifact('checkpoint');
  const tensors=[{name:'layers.0.ffn.A',shape:[2,2],dtype:'F32',trainable:false},
    {name:'layers.0.ffn.B',shape:[2,2],dtype:'F32',trainable:true}];
  const adapter=checkpoint?{tensors,sha256:hashJSON(tensors),spec:{kind:'ffa-lora',rank:2,alpha:4}}:null;
  const f={format:'kvalah-expert-fusion/v1',kind:'evaluation-only',protocol_version:1,
    device_id:device,assignment_id:'12345678-1111-4111-8111-123456789abc',evaluation_id:'12345678-2222-4222-8222-123456789abc',
    model_sha256:model,checkpoint_sha256:checkpoint?.sha256??null,backend:'cuda',quantization:'cuda-nf4',source_revision:'a'.repeat(40),
    operation:'evaluate',evaluation_mode:mode,split,dataset_manifest_sha256:data.sha256,rows_sha256:rows.sha256,
    validation_sha256:split==='validation'?rows.sha256:null,
    runtime_evidence:{protocol:1,backend:'cuda',fingerprint:sha256('fixture interpreter'),runtime},
    expected_rows:3,expected_supervised_tokens:7,context:256,lease_expires_at:at+90_000,expiration:at+7_200_000,
    artifacts:[rows,data,...(checkpoint?[checkpoint]:[])],adapter_schema:adapter,
    footprint:{model_bytes:1_000_000_000,adapter_bytes:checkpoint?64:0,width:3072,intermediate:8192,vocab:32000}};
  f.model_provenance={source_revision:f.source_revision,model_sha256:model,official_source_verified:true};
  f.memory_profile=evaluationProfile(f,runtime);
  f.memory_requirements=evaluationRequirements(f);
  checkEvaluationAssignment(f,{device,backend:'cuda',model,runtime,at});
  const fields=['assignment_id','evaluation_id','device_id','model_sha256','checkpoint_sha256','validation_sha256',
    'dataset_manifest_sha256','backend','source_revision','quantization','evaluation_mode','split','rows_sha256','runtime_evidence'];
  const modes=mode==='paired'?['candidate','bare']:[mode];
  const receipt={...Object.fromEntries(fields.map(k=>[k,f[k]])),runtime,status:'COMPLETE',wall_ms:24,model_load_ms:5,
    allocator_peak_bytes:100_000,process_peak_bytes:200_000,memory_pressure:'normal',governor_events:[],
    passes:modes.map((pass,i)=>({mode:pass,rows:3,supervised_tokens:7,sum_nll:9+i,correct_tokens:4,elapsed_ms:5,compute_ms:3,
      finite_loss:true,finite_logits:true}))};
  const request={op:'evaluate',job:{envelope:signed(f,coordinator,'manifest'),coordinator_key:coordinator.publicKey,worker_key:worker.publicKey,
    device,assignment:f.assignment_id,evaluation_id:f.evaluation_id,operation:'evaluate',backend:f.backend,model,runtime,at,
    receipt:signed(receipt,worker,'record')}};
  const got=probe(request);
  const expected=normalizeEvaluationReceipt(f,receipt);
  assert.deepEqual(got.requirements,f.memory_requirements);
  for(const row of expected.passes) {
    const index=expected.passes.indexOf(row);
    assert.ok(Math.abs(got.receipt.passes[index].perplexity-row.perplexity)<1e-14);
    got.receipt.passes[index].perplexity=row.perplexity;
  }
  assert.deepEqual(got.receipt,expected);
  cases.push({name:`${mode}-${split}`,status:'PASS',passes:modes});
  if(mode==='paired'){
    const invalid=structuredClone(receipt);
    invalid.passes.reverse();
    probe({...request,job:{...request.job,receipt:signed(invalid,worker,'record')}},'TOKEN_MISMATCH');
    invalid.passes.reverse();
    invalid.passes[0].finite_logits=false;
    probe({...request,job:{...request.job,receipt:signed(invalid,worker,'record')}},'NONFINITE');
    probe({...request,job:{...request.job,device:'dev-'+'b'.repeat(32)}},'MODEL_UNVERIFIED');
    cases.push(...['signed-wrong-pass-order','signed-nonfinite-logits','wrong-device'].map(name=>({name,status:'PASS'})));
  }
}

run('bare','validation');
run('candidate','validation');
run('paired','validation');
run('bare','test');
const gate={op:'quality',rule,dataset:sha256('validation'),train:sha256('train'),tokens:7,
  control:{split:'validation',tokens:7,nll_sum:16},candidate:{split:'test',tokens:7,nll_sum:12},references:[]};
probe(gate,'FORBIDDEN_SCOPE');
cases.push({name:'test-forbidden-for-selection',status:'PASS'});
gate.candidate.split='validation';
assert.equal(probe(gate).assessment.passed,true);
cases.push({name:'separate-validation-allowed',status:'PASS'});
const research={text_parameters:432_000,vision_parameters:10,router:16,loop:24,mhc:128,replicas:3,
  expert_groups:[{width:16,inner:48,layers:3,instances:12,active:2,training_mode:'down',passes:2}],
  engram_groups:[{heads:2,buckets:65536,dimension:8,width:32,trained_rows:128,passes:2}],
  runtime:{context:256,batch:1,hidden_width:16,kv_width:8,logical_layers:32,boundaries:2,activation_bytes:2}};
for(const input of [research,{...research,optimizer:'sgd'}, {...research,expert_dtype:'int4',engram_dtype:'int4'},
  {...research,trained_rows:null,backbone_dtype:'int4',int4_metadata_bytes_per_group:4,engram_groups:research.engram_groups.map(g=>({...g,trained_rows:null}))}]){
  const report=probe({op:'scale',input});
  assert.deepEqual(report.estimate,estimateFusionScale(input));
  assert.deepEqual(report.capabilities,['bounded-ffn','engram','mhc'].map(id=>({id,version:1,mode:'cpu_reference',available_for_training:false})));
}
for(const tokens of [[0,0],[7,0xffffffff],[28,35000,0x80000000]]){
  const args={order:tokens.length,buckets:100_003,seed:0xe6db0001};
  assert.equal(probe({op:'engram',tokens,...args}).bucket,engramBucket(tokens,args));
}
probe({op:'scale',input:{...research,runtime:{...research.runtime,activation_bytes:3}}},'INVALID_SCHEMA');
probe({op:'engram',tokens:[5],order:2,buckets:8,seed:0},'INVALID_SCHEMA');
cases.push({name:'cpu-reference-availability-and-scale',status:'PASS',plans:4,negative:1},
  {name:'engram-address-parity',status:'PASS',vectors:3,negative:1});
const result={status:'PASS',source:process.env.KVALAH_CANDIDATE_SHA??null,scope:'synthetic signed protocol envelopes and pinned Node oracle',cases};
fs.writeFileSync(output,JSON.stringify(result,null,2)+'\n');
console.log(JSON.stringify({status:result.status,cases:cases.length}));
