import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {randomUUID} from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import {DatabaseSync} from 'node:sqlite';
import {createTrainingEvidence,measuredTrainingMetrics} from '../../../compute/fusion/training-evidence.mjs';
import {canonicalJSON,hashJSON,sha256} from '../../../compute/protocol/hash.mjs';
import {newKeyPair,signJSON,verifyJSON} from '../../../compute/protocol/sign.mjs';
import {encode} from '../../../compute/protocol/safetensors.mjs';

const [binary,output]=process.argv.slice(2);
const call=message=>JSON.parse(execFileSync(path.resolve(binary),[],{input:JSON.stringify(message)+'\n',encoding:'utf8',timeout:10000,windowsHide:true}));
const signer=newKeyPair(), worker=newKeyPair(), outside=newKeyPair();
const device='dev-'+randomUUID().replaceAll('-',''), other='dev-'+randomUUID().replaceAll('-','');
const at=1_000_000, payload=encode({'layers.12.fusion.B':{shape:[2], data:new Float32Array([.125,-.25])}});
const train=Buffer.from(canonicalJSON({split:'train',rows:[{input_ids:[5,7,9,3],target_mask:[0,1,1,1]}]}));
const runtime={protocol:1,backend:'cuda',fingerprint:sha256('fixture fingerprint'),runtime:{
  os:'win32',os_version:'test',sidecar:'0.4.0',python:'3.12.10',torch:'synthetic-fixture',mlx:null,kvalah:'0.10.0-fusion.1.dev.8'}};
const manifest={format:'kvalah-expert-fusion/v1',kind:'worker-task',id:randomUUID(),round:1,device,
  parent:sha256('isolated parent'),runtime_evidence:runtime,expires:at+60000,
  artifacts:[{kind:'train',sha256:sha256(train)}],training:{local_steps:1},expected_tokens:3,round_contract_sha256:sha256('sealed training contract')};
const job={op:'sign_training',assignment:JSON.stringify({manifest,signature:signJSON(signer.privateKey,manifest)}),
  authority:signer.publicKey,device,fixture_signer:worker.privateKey,at,output:sha256(payload)};
const record={format:'kvalah-fusion-training-receipt/1',assignment_id:manifest.id,device_id:device,round_contract_sha256:manifest.round_contract_sha256,
  parent_sha256:manifest.parent,train_sha256:sha256(train),runtime,steps:1,supervised_tokens:3,update_sha256:sha256(payload),
  metrics:measuredTrainingMetrics({compute_ms:1,wall_ms:7}),governor_events:[{kind:'paused',reason:'пауза',at_ms:2}],frozen_unchanged:true,status:'UPDATE_READY'};
const nodeSign=r=>({record:r,signature:signJSON(worker.privateKey,r)});
const verify=(r,options={})=>call({op:'verify_training',manifest,receipt:JSON.stringify(r,null,2),worker_key:worker.publicKey,
  output:sha256(payload),tokens:3,...options});
function nodeAccept(receipt,key=worker.publicKey){
  const db=new DatabaseSync(':memory:');
  try{
    const evidence=createTrainingEvidence(db);
    const digest=evidence.accept(manifest,receipt,sha256(payload),3,key);
    assert.equal(db.prepare('SELECT envelope FROM fusion_training_receipts_v1').get().envelope,canonicalJSON(receipt));
    assert.deepEqual(evidence.export(manifest.id).receipt,receipt);
    return digest;
  }finally{db.close();}
}
const original=nodeSign(record);
assert.deepEqual(verify(original),{status:'PASS',sha256:hashJSON(original)});
const native=call({...job,record});
assert.equal(native.status,'PASS',native.message);
assert.deepEqual(native.receipt,original);
assert.ok(verifyJSON(worker.publicKey,native.receipt.record,native.receipt.signature));
assert.equal(nodeAccept(native.receipt),hashJSON(original));
const cases=[];
for(const [field,value,code] of [
  ['assignment_id',randomUUID(),'INVALID_SCHEMA'],['device_id',other,'INVALID_SCHEMA'],['parent_sha256',sha256('other parent'),'INVALID_SCHEMA'],
  ['train_sha256',sha256('other shard'),'INVALID_SCHEMA'],['round_contract_sha256',sha256('other contract'),'INVALID_SCHEMA'],
  ['runtime',{...runtime,fingerprint:sha256('other runtime')},'RUNTIME_MISMATCH'],['update_sha256',sha256('other update'),'INVALID_SCHEMA'],
  ['supervised_tokens',2,'INVALID_SCHEMA'],['steps',2,'INVALID_SCHEMA'],['frozen_unchanged',false,'INVALID_SCHEMA'],
  ['metrics',{extra:1},'INVALID_SCHEMA'],['governor_events',[{kind:'ignored',reason:'',at_ms:0}],'INVALID_SCHEMA']]){
  const wrong=nodeSign({...record,[field]:value});
  assert.throws(()=>nodeAccept(wrong),{code});
  assert.equal(verify(wrong).code,code,field);
  assert.equal(call({...job,record:wrong.record}).status,'REJECTED',field);
  cases.push({field,error:code});
}
const changed={...original,record:{...record,steps:2}};
assert.throws(()=>nodeAccept(changed),{code:'BAD_SIGNATURE'});
assert.equal(verify(changed).code,'BAD_SIGNATURE');
assert.equal(verify(original,{worker_key:outside.publicKey}).code,'BAD_SIGNATURE');
assert.equal(call({...job,authority:outside.publicKey,record}).status,'REJECTED');
assert.equal(call({...job,at:manifest.expires,record}).status,'REJECTED');
fs.writeFileSync(output,JSON.stringify({status:'PASS',source:process.env.KVALAH_CANDIDATE_SHA??null,
  scope:'synthetic training receipt, generated Ed25519 identities, CPU only',format:record.format,
  node_sign_rust_verify:true,rust_sign_node_verify:true,canonical_bytes_equal:true,both_signature_bytes_equal:true,
  signed_assignment:JSON.parse(job.assignment),receipt:original,coordinator_public_key:signer.publicKey,worker_public_key:worker.publicKey,
  payload_sha256:sha256(payload),train_sha256:sha256(train),canonical_sha256:hashJSON(original),
  canonical_record_sha256:hashJSON(record),cases,corrupt_signature_rejected:true,wrong_worker_key_rejected:true,expired_assignment_rejected:true},null,2)+'\n');
