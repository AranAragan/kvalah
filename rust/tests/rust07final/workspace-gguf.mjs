import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { Readable } from 'node:stream';
import { setTimeout as sleep } from 'node:timers/promises';

const [binary, publicRoot, fixture, engineArchive, output] = process.argv.slice(2).map(item=>path.resolve(item));
assert.ok(output, 'Provide native Desktop, public root, stories260K.gguf, pinned CPU archive and output');
const fixtureSha = '270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d';
const digest = data=>createHash('sha256').update(data).digest('hex');
assert.equal(digest(await fs.readFile(fixture)),fixtureSha);
const profile=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-gguf-'));
const root='/api/workspace/gguf';
const result={source:process.env.KVALAH_CANDIDATE_SHA??null,platform:process.platform,
  desktop_sha256:digest(await fs.readFile(binary)),fixture_sha256:fixtureSha,
  archive_sha256:digest(await fs.readFile(engineArchive)),status:'FAIL',checks:{}};
let child,exit,origin,headers,session;

async function start() {
  child=spawn(binary,['--local-workspace',profile],{
    env:{...process.env,KVALAH_DESKTOP_PUBLIC:publicRoot,KVALAH_RUST07_CPU_ENGINE_ARCHIVE:engineArchive},
    windowsHide:true,stdio:['pipe','pipe','inherit'],
  });
  const launched=child;
  exit=once(launched,'exit');
  const wire=createInterface({input:launched.stdout})[Symbol.asyncIterator]();
  const frame=await Promise.race([wire.next(),sleep(10_000,null,{ref:false})]);
  assert.ok(frame && !frame.done,'Native Desktop startup failed');
  const ready=JSON.parse(frame.value);
  origin=ready.origin;
  headers={'X-Local-Token':ready.token,Origin:origin,'Content-Type':'application/json'};
  assert.equal(ready.backend,'rust');
  session=await ok('/api/workspace/session');
}
async function stop() {
  if(!child)return;
  child.stdin.end();
  let stopped;
  try {
    stopped=await Promise.race([exit,sleep(15_000,null,{ref:false})]);
    assert.deepEqual(stopped,[0,null],'Desktop did not shut down cleanly');
  } finally {
    if(!stopped)child.kill();
    child=null;
  }
}
async function call(route, data) {
  const request = data===undefined ? {} : {method:'POST',body:JSON.stringify(data)};
  const reply=await fetch(origin+route,{...request,headers,signal:AbortSignal.timeout(90_000)});
  return {status:reply.status,body:await reply.json()};
}
async function ok(route,data) {
  const reply=await call(route,data);
  assert.equal(reply.status,200,route+' '+JSON.stringify(reply.body).slice(0,320));
  return reply.body;
}
const command=(action,args={})=>ok(root+'/'+action,{epoch:session.epoch,...args});
async function turn(chatId) {
  const chat=await ok('/api/chats/get?id='+chatId);
  const reply=await fetch(origin+'/api/chat',{headers,method:'POST',body:JSON.stringify({
    chatId,epoch:session.epoch,requestId:'managed-gguf-turn',expectedRevision:chat._history.revision,
    model:'gguf:'+fixtureSha,agent:false,text:'Once upon a time there was a',
  }),signal:AbortSignal.timeout(75_000)});
  assert.equal(reply.status,200,reply.ok?'':(await reply.text()).slice(0,320));
  const stream=createInterface({input:Readable.fromWeb(reply.body)});
  let actual='',terminal;
  for await (const line of stream){
    const frame=JSON.parse(line);
    if(frame.type==='delta')actual+=frame.data?.text??frame.delta??'';
    if(frame.persistence)terminal=frame;
  }
  assert.ok(terminal,'Missing terminal event');
  const final=await ok('/api/chats/get?id='+chatId);
  const assistant=final.messages.find(x=>x.role==='assistant');
  const answer=assistant?.content??assistant?.text??actual;
  const problem=final.messages.find(x=>x.error)?.content;
  assert.ok(typeof answer==='string' && answer.trim().length>0,problem??'Missing real llama.cpp output');
  assert.equal(problem,undefined);
  assert.notEqual(terminal.persistence.terminal_reason,'error');
  assert.equal(terminal.persistence.durability,'durable');
  return {answer_chars:answer.length,answer_sha256:digest(answer),terminal:terminal.persistence};
}

try {
  await start();
  const originalSettings=(await ok('/api/state')).settings;
  assert.deepEqual((await ok(root)).models,[]);
  const stale=await call(root+'/import',{epoch:'preceding-session',path:fixture});
  assert.equal(stale.body.code,'WORKSPACE_COMMAND_SCOPE');
  const mismatch=await call(root+'/import',{epoch:session.epoch,path:fixture,sha256:'0'.repeat(64)});
  assert.notEqual(mismatch.status,200);
  assert.deepEqual((await ok(root)).models,[]);
  result.checks.rejected_wrong_epoch_and_hash=true;

  const imported=await command('import',{path:fixture,sha256:fixtureSha});
  assert.equal(imported.id,fixtureSha);
  assert.equal((await command('verify',{id:fixtureSha})).bytes,(await fs.stat(fixture)).size);
  assert.equal((await command('import',{path:fixture})).id,fixtureSha);
  assert.equal((await ok(root)).models.length,1);
  result.checks.import_verify_deduplicate=true;

  await command('install');
  const installDeadline=performance.now()+90_000;
  let runtime;
  while(performance.now()<installDeadline){
    runtime=await ok(root);
    assert.notEqual(runtime.install.state,'error',String(runtime.install.error));
    if(runtime.runtime_ready)break;
    await sleep(250);
  }
  assert.equal(runtime.runtime_ready,true);
  result.checks.pinned_cpu_engine=true;

  if(process.platform==='win32' && os.freemem() < 9*(1024**3)){
    const denial=await call(root+'/load',{epoch:session.epoch,id:fixtureSha,context:8192});
    assert.equal(denial.body.code,'GGUF_MEMORY_LIMIT');
    assert.ok(denial.body.diagnostics.available_bytes<denial.body.diagnostics.required_bytes);
    assert.equal((await ok(root)).loaded,null);
    result.checks.live_memory_rejection=denial.body.diagnostics;
  } else {
    result.checks.live_memory_rejection='NOT RUN: more than 9 GiB available';
  }

  await command('load',{id:fixtureSha,context:512});
  assert.equal((await ok(root)).loaded,fixtureSha);
  const model='gguf:'+fixtureSha;
  assert.ok((await ok('/api/models')).models.some(entry=>entry.name===model));
  const chat=(await ok('/api/chats',{})).id;
  result.checks.real_native_chat=await turn(chat);
  assert.notEqual((await call(root+'/remove',{epoch:session.epoch,id:fixtureSha})).status,200);

  await command('unload',{id:fixtureSha});
  assert.equal((await ok(root)).loaded,null);
  const catalogue=await call('/api/models');
  if(catalogue.status===200){
    assert.ok(!catalogue.body.models.some(entry=>entry.name===model));
  } else {
    assert.equal(catalogue.body.code,'MODEL_CATALOG_UNREACHABLE');
  }
  const staleChat=await fetch(origin+'/api/chat',{headers,method:'POST',body:JSON.stringify({
    chatId:chat,epoch:session.epoch,requestId:'unloaded-gguf-turn',
    expectedRevision:(await ok('/api/chats/get?id='+chat))._history.revision,
    model,agent:false,text:'Continue',
  }),signal:AbortSignal.timeout(10_000)});
  assert.equal((await staleChat.json()).code,'GGUF_MODEL_NOT_LOADED');
  result.checks.unload_clears_routing=true;
  const settings=(await ok('/api/state')).settings;
  for(const key of ['provider','model','ollamaUrl','baseUrl','context']){
    assert.deepEqual(settings[key],originalSettings[key],key+' changed during the GGUF cycle');
  }

  await stop();
  await start();
  assert.equal((await command('verify',{id:fixtureSha})).id,fixtureSha);
  assert.equal((await ok(root)).loaded,null);
  await command('remove',{id:fixtureSha});
  assert.deepEqual((await ok(root)).models,[]);
  assert.equal(digest(await fs.readFile(fixture)),fixtureSha);
  result.checks.reopen_and_remove_only_profile_copy=true;
  result.status='PASS';
} catch(error) {
  result.error=String(error);
  throw error;
} finally {
  try {
    await stop();
  } finally {
    await fs.writeFile(output,JSON.stringify(result,null,2)+'\n');
    if(result.status==='PASS'){
      const [owned,temp]=await Promise.all([fs.realpath(profile),fs.realpath(os.tmpdir())]);
      assert.equal(path.dirname(owned),temp);
      assert.match(path.basename(owned),/^kvalah-gguf-[A-Za-z0-9]+$/);
      await fs.rm(owned,{recursive:true,force:true});
    }
  }
}
