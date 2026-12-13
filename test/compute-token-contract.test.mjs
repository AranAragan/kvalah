import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import {FIXTURE,jsTokenizer} from './compute-helpers.mjs';
import {buildDataset,parseJSONL,auditSplitGroups} from '../compute/datasets/engine.mjs';
import {hashJSON,sha256,canonicalJSON} from '../compute/protocol/hash.mjs';

const input={rows:parseJSONL(fs.readFileSync(FIXTURE,'utf8')).rows,
  datasetId:'sealed',revision:'1',profileId:'synthetic',maxLength:256};
function prepare(mutate){
  let part=0;
  return buildDataset({...input,tokenizer:async(rows,max)=>{
    const t=await jsTokenizer(rows,max);
    t.tokenizer_options={backend:'test'};
    const c=t.tokenizer_contract={version:'kvalah-tokenization/1',tokenizer_hash:t.tokenizer_hash,
      chat_template_hash:t.chat_template_hash,options:t.tokenizer_options,max_length:max};
    t.tokenizer_contract_sha256=hashJSON(c);
    mutate?.(t,part++);
    return t;
  }});
}
test('every split binds the same encoding and rejects a rehashed foreign shard',async()=>{
  const {manifest,shards}=await prepare();
  const h=hashJSON(manifest.tokenizer_contract);
  assert.equal(h,manifest.tokenizer_contract_sha256);
  assert.equal(Object.keys(shards).length,3);
  for(const b of Object.values(shards)) assert.equal(JSON.parse(b).tokenizer_contract_sha256,h);
  const part=manifest.shards.validation[0],record=JSON.parse(shards[part.sha256]);
  record.tokenizer_contract_sha256='3'.repeat(64);
  const bytes=Buffer.from(canonicalJSON(record));
  part.sha256=sha256(bytes);shards[part.sha256]=bytes;
  assert.throws(()=>auditSplitGroups(manifest,key=>shards[key]));
});
test('reject unsigned drift, self-consistent drift and contract stripping across splits',async()=>{
  await assert.rejects(prepare(t=>{t.tokenizer_contract.max_length=32;}));
  await assert.rejects(prepare((t,i)=>{if(i){
    t.tokenizer_contract.options.backend='other';
    t.tokenizer_contract_sha256=hashJSON(t.tokenizer_contract);
  }}));
  await assert.rejects(prepare((t,i)=>{if(i){delete t.tokenizer_contract;delete t.tokenizer_contract_sha256;}}));
});
