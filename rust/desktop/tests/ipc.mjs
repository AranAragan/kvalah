import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';
import bridgeModule from '../bridge.cjs';
const { Bridge, FrameDecoder, frame } = bridgeModule;

const [binary, python, output] = process.argv.slice(2);
if (!binary || !python) throw Error('usage: node ipc.mjs DAEMON PYTHON [OUTPUT]');
const packageRoot = fileURLToPath(new URL('../../../compute/python',import.meta.url));
const slow = fileURLToPath(new URL('slow',import.meta.url));
const reply = { version:1, id:1, ok:true, result:{text:'Привет'} };
const bytes = frame(reply);
for (let split = 0; split <= bytes.length; split++) {
  const actual = [], decoder = new FrameDecoder();
  decoder.push(bytes.subarray(0,split), m=>actual.push(m));
  decoder.push(Buffer.concat([bytes.subarray(split), bytes]), m=>actual.push(m));
  assert.deepEqual(actual,[reply,reply]);
}
assert.throws(()=>new FrameDecoder().push(Buffer.from([0,1,0,1]),()=>{}));
assert.throws(()=>new FrameDecoder().push(Buffer.from([0,0,0,1,255]),()=>{}));
const open = root => new Bridge({binary:resolve(binary), python:resolve(python), pythonRoot:root});
const results = {schema:1,frame_splits:bytes.length+1,status:'PASS'};
const candidate = open(slow);
try {
  await candidate.handshake;
  assert.equal((await candidate.request('ping')).pong,true);
  assert.equal((await candidate.request('build')).arch,process.arch==='x64'?'x86_64':'aarch64');
  const abort = new AbortController();
  const pending = candidate.request('probe',abort.signal);
  const eventual = assert.rejects(pending,e=>e.code==='CANCELLED');
  let busy;
  for (let i=0; i<40 && !busy; i++) {
    await sleep(10);
    busy = (await candidate.request('health')).busy;
  }
  assert.equal(busy,true);
  await assert.rejects(candidate.request('test_tokenize'),e=>e.code==='QUEUE_FULL');
  await assert.rejects(candidate.request('evaluate'),e=>e.code==='IPC_SCOPE');
  const start = performance.now();
  const state = await candidate.request('state');
  results.state_during_probe_ms = performance.now()-start;
  assert.equal(state.busy,true);
  assert.equal(state.compute_admission,'not_evaluated');
  assert.equal(state.python_ready,false);
  assert.ok(results.state_during_probe_ms < 2000);
  const cancelStart = performance.now();
  abort.abort();
  await eventual;
  results.cancellation_ms = performance.now()-cancelStart;
  results.after_cancel = await candidate.request('state');
  assert.equal(results.after_cancel.busy,false);
} finally { await candidate.close(); }
const stale = await candidate.request('state');
assert.equal(stale.stale,true);
assert.equal(stale.ipc_ready,false);
results.stale_after_disconnect = stale.stale;
// Close the launcher's command pipe while an owned interpreter is actually running.
const scratch = mkdtempSync(join(tmpdir(),'kvalah-ipc-eof-'));
const mockRoot = join(scratch,'kvalah_compute');
mkdirSync(mockRoot);
writeFileSync(join(mockRoot,'sidecar.py'), [
  'from pathlib import Path','import os, sys, time','sys.stdin.readline()',
  'Path("started.pid").write_text(str(os.getpid()),encoding="ascii")','time.sleep(45)'
].join('\n'));
const orphanCheck = open(scratch);
try {
  await orphanCheck.handshake;
  const denied = orphanCheck.request('probe').catch(e => e.code);
  let pid;
  for (let retry=0; retry<150 && !pid; retry++) {
    await sleep(20);
    try { pid = Number(readFileSync(join(scratch,'started.pid'),'ascii')); } catch (e) { if (e.code !== 'ENOENT') throw e; }
  }
  assert.ok(Number.isSafeInteger(pid) && pid>0,'slow fixture started');
  orphanCheck.child.stdin.end();
  const timeout = AbortSignal.timeout(7000);
  await Promise.race([orphanCheck.exited,new Promise((_,reject) => timeout.addEventListener('abort',()=>reject(Error('daemon failed to reap after EOF')),{once:true}))]);
  await denied;
  assert.throws(()=>process.kill(pid,0), e=>e.code==='ESRCH');
  results.reaped_after_parent_eof = true;
} finally { await orphanCheck.close(); rmSync(scratch,{recursive:true,force:true}); }
const live = open(packageRoot);
try {
  const probe = await live.request('probe');
  assert.equal(probe.sidecar,'0.4.0');
  assert.match(probe.package_sha256,/^[0-9a-f]{64}$/);
  results.sidecar = probe;
  const tokenized = await live.request('test_tokenize');
  assert.deepEqual(tokenized.input_ids,[1,3,4,2,5,6]);
  assert.deepEqual(tokenized.target_mask,[0,0,0,0,1,1]);
  results.tokenization = tokenized;
} finally { await live.close(); }
if (output) writeFileSync(output,JSON.stringify(results,null,2)+'\n');
console.log(JSON.stringify(results));

