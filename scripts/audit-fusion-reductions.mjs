import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {DatabaseSync} from 'node:sqlite';
import {hashJSON,isHex64} from '../compute/protocol/hash.mjs';
import {verifyEnvelope} from '../compute/fusion/registry.mjs';
import {aggregateTensorFiles} from '../compute/fusion/tensor-file.mjs';
import {hashFile} from '../compute/fusion/stream.mjs';

const [directory,snapshot]=process.argv.slice(2);
if(!directory)throw Error('Usage: audit-fusion-reductions.mjs <read-only Fusion artifacts directory> [SQLite backup path]');
const root=fs.realpathSync(directory);
const db=new DatabaseSync(snapshot??path.join(root,'fusion.sqlite'),{readOnly:true});
const scratch=fs.mkdtempSync(path.join(os.tmpdir(),'kvalah-fusion-audit-'));
const resultFile=path.join(scratch,'replayed.safetensors');

function checkpointFile(sha256){
  assert.ok(isHex64(sha256),'invalid stored digest');
  const registered=db.prepare('SELECT 1 FROM weight_files WHERE hash=?').get(sha256);
  const file=registered?path.join(root,'weights',sha256):path.join(root,'artifacts',sha256.slice(0,2),sha256);
  assert.ok(fs.lstatSync(file).isFile()&&path.relative(file,fs.realpathSync(file))==='', 'expected an immutable local file');
  assert.equal(hashFile(file),sha256,'historical artifact SHA-256');
  return file;
}

try{
  db.exec('BEGIN');
  const key=db.prepare("SELECT json_extract(value, '$.publicKey') AS key FROM settings WHERE key='signing'").get()?.key;
  const candidates=db.prepare(`SELECT c.*,e.spec,v.metrics AS assessment
    FROM checkpoints c JOIN expert_validation v USING (expert,version) JOIN experts e ON e.id=c.expert
    WHERE v.passed=0 AND c.parent IS NOT NULL AND json_extract(e.spec,'$.kind')='ffn' ORDER BY c.expert,c.version`).all();
  assert.ok(key&&candidates.length,'need historical rejected FFN checkpoints and their registry public key');
  const results=[];
  for(const candidate of candidates){
    const spec=JSON.parse(candidate.spec),assessment=JSON.parse(candidate.assessment);
    const receipts=db.prepare(`SELECT l.manifest,l.result,l.device,l.id,l.round,l.run,l.slot,r.config FROM leases l
      JOIN runs r ON r.id=l.run WHERE r.expert=? AND l.state='committed' AND json_extract(l.result,'$.version')=?`).all(candidate.expert,candidate.version);
    assert.ok(receipts.length,'missing committed signed assignments');
    const updates=receipts.map(row=>{
      const envelope=verifyEnvelope(JSON.parse(row.manifest),key),receipt=JSON.parse(row.result);
      assert.equal(envelope.kind,'worker-task');
      assert.equal(envelope.parent,candidate.parent);
      assert.equal(envelope.expert,candidate.expert);
      assert.equal(envelope.schema,spec.schema_sha256);
      assert.equal(envelope.run,row.run);
      assert.equal(envelope.round,row.round);
      assert.equal(envelope.device,row.device);
      assert.equal(envelope.id,row.id);
      assert.equal(envelope.expected_tokens,receipt.tokens);
      assert.equal(hashJSON(envelope.parameter_mask??null),hashJSON(receipt.parameter_mask??null));
      return {id:row.id,device:row.device,tokens:receipt.tokens,file:checkpointFile(receipt.sha256),mask:envelope.parameter_mask};
    });
    assert.equal(new Set(receipts.map(row=>row.slot)).size,receipts.length);
    const config=JSON.parse(receipts[0].config),base=checkpointFile(candidate.parent);
    checkpointFile(candidate.hash);
    const reduced=aggregateTensorFiles({base,schema:spec.tensors,updates,output:resultFile,minDevices:config.quorum,
      requiredCoverage:config.plan?.partition==='layers'?spec.tensors.filter(t=>t.trainable).map(t=>t.name):undefined});
    assert.equal(reduced.sha256,candidate.hash,'replayed checkpoint bytes');
    assert.equal(reduced.frozen,candidate.frozen,'frozen tensor fingerprint');
    assert.equal(reduced.tokens,JSON.parse(candidate.metrics).total_tokens);
    results.push({version:candidate.version,updates:updates.length,supervised_tokens:reduced.tokens,sha256:candidate.hash,
      frozen_verified:true,control_nll:assessment.control_nll,candidate_nll:assessment.candidate_nll});
    fs.unlinkSync(resultFile);
  }
  console.log(JSON.stringify({scope:'historical FFN replay',rounds:results,verified:true},null,2));
}finally{
  db.close();
  fs.rmSync(resultFile,{force:true});
  fs.rmdirSync(scratch);
}
