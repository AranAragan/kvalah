import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import readline from 'node:readline';
import {setTimeout as delay} from 'node:timers/promises';
import {acquireLocalOwnership} from '../../desktop/ownership.mjs';

const [binary,output]=process.argv.slice(2),exe=await fs.realpath(binary);
const root=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-ownership-'));
// The last assertion deliberately leaves the whole simulated host fenced.
// All contenders, including the raw process below, must share this one host.
const authority=path.join(root,'authority');
await fs.mkdir(authority,{mode:0o700});
await fs.writeFile(path.join(authority,'.kvalah-authority-lab'),'kvalah-host-lab/1',{flag:'wx',mode:0o600});
process.env.KVALAH_LAB_AUTHORITY_DIR=authority;
const data=path.join(root,'data');await fs.mkdir(data);await fs.writeFile(path.join(data,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
const env={...process.env,KVALAH_TEST_ROOT:root,KVALAH_RUST_DESKTOP_BINARY:exe,KVALAH_DESKTOP_BACKEND:'rust-lab'};
const pairs=[['training','inference'],['evaluation','offload'],['model_loading','training'],['distributed_inference','inference'],['hybrid','training']];
const rows=[];
try{
  for(const [previous,next] of pairs){
    const first=await acquireLocalOwnership(previous,{env});let second;
    const start=performance.now();const promise=acquireLocalOwnership(next,{env}).then(p=>second=p);
    // A real local CPU child stands in for an engine draining its active operation.
    const task=spawn(process.execPath,['-e','setTimeout(()=>{},100)'],{windowsHide:true,stdio:'ignore'});
    await new Promise((resolve,reject)=>{task.once('exit',resolve);task.once('error',reject);});
    assert.equal(second,undefined);
    const durable=JSON.parse(await fs.readFile(path.join(data,'resource-ownership.json')));assert.equal(durable.owner,previous);
    await first.release();await promise;assert.ok(second.generation>first.generation);
    const wait_ms=performance.now()-start;await second.release();
    rows.push({previous,next,previous_generation:first.generation,next_generation:second.generation,wait_ms,concurrent_grants:0,observed_child_exit:true});
  }
  const first=await acquireLocalOwnership('training',{env});
  const abort=new AbortController();const waiting=acquireLocalOwnership('inference',{env,signal:abort.signal});
  await delay(20);abort.abort();await assert.rejects(waiting);await first.release();
  // Disappearance of the actual owner before its fenced release must quarantine
  // the lab. The test discards this disposable lab after observing the refusal.
  const owner=spawn(exe,[data,'--resource-owner','training'],{windowsHide:true,stdio:['pipe','pipe','ignore']});
  const lines=readline.createInterface({input:owner.stdout})[Symbol.asyncIterator]();
  const offer=JSON.parse((await lines.next()).value);assert.equal(offer.state,'offered');
  owner.stdin.write(JSON.stringify({op:'accept',generation:offer.generation})+'\n');
  assert.equal(JSON.parse((await lines.next()).value).state,'owned');
  const exited=new Promise(r=>owner.once('exit',r));
  owner.stdin.end(JSON.stringify({op:'quiesced',generation:offer.generation-1})+'\n');await exited;
  await assert.rejects(acquireLocalOwnership('inference',{env}),{code:'RESOURCE_QUIESCENCE_UNCONFIRMED'});
  const quarantined=JSON.parse(await fs.readFile(path.join(authority,'resource-ownership.json')));
  assert.equal(quarantined.owner,'training');
  assert.equal(quarantined.generation,offer.generation);
  await fs.writeFile(output,JSON.stringify({status:'PASS',scope:'independent native ownership processes, CPU fixtures, no physical GPU',rows,
    waiting_cancelled:true,stale_generation_refused:true,missing_quiescence_fenced:true},null,2)+'\n');
  console.log('PASS five conflict pairs, cancelled waiter and persistent owner quarantine');
}finally{await fs.rm(root,{recursive:true,force:true,maxRetries:3});}
