import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { Readable } from 'node:stream';

const [exe, publicRoot, output] = process.argv.slice(2).map(item => path.resolve(item));
const root = await fs.mkdtemp(path.join(os.tmpdir(), 'kvalah-v7-recovery-'));
const profile = path.join(root, 'profile');
const storage = path.join(profile, 'rust-storage');
const report = { revision:process.env.KVALAH_CANDIDATE_SHA, platform:process.platform,
  binary_sha256:createHash('sha256').update(await fs.readFile(exe)).digest('hex'),
  mode:'Native HTTP in disposable profile', status:'FAIL', checks:{} };
const paragraph = 'Храните точные байты терпеливо · 日本語';
let child, exit, origin, headers, session;
let calls = 0, waitForFault = false, finishReply;
const pause = delay => new Promise(resolve => setTimeout(resolve,delay));
const server = http.createServer(async(req,res)=>{
  if(req.method==='POST') for await(const _ of req) {}
  if(req.url==='/api/tags') return res.end('{"models":[{"name":"v7-recovery:latest"}]}');
  if(req.url==='/api/show') return res.end('{"capabilities":["completion"]}');
  if(req.url!=='/api/chat') return res.end('{}');
  calls++;
  res.writeHead(200,{'Content-Type':'application/x-ndjson'});
  res.write(JSON.stringify({message:{role:'assistant',content:paragraph}})+'\n');
  if(waitForFault)await new Promise(resolve=>{finishReply=resolve;res.once('close',resolve);});
  if(!res.destroyed)res.end('{"done":true,"done_reason":"stop","eval_count":11}\n');
});

async function open() {
  child=spawn(exe,['--local-workspace',profile],{env:{...process.env,KVALAH_DESKTOP_PUBLIC:publicRoot},
    windowsHide:true,stdio:['pipe','pipe','pipe']});
  exit=once(child,'exit');
  child.stderr.resume();
  const [line]=await once(createInterface({input:child.stdout}),'line');
  const ready=JSON.parse(line);
  origin=ready.origin;
  headers={'X-Local-Token':ready.token,'Origin':origin,'Content-Type':'application/json'};
  session=await ok('/api/workspace/session');
  for(let i=0;i<200;i++){
    const catalogue=await ok('/api/chats/catalog');
    if(['ready','partial'].includes(catalogue.history.state))return catalogue;
    await pause(40);
  }
  assert.fail('history did not reach ready or partial');
}

async function stop(crash=false) {
  if(!child)return;
  if(crash)child.kill('SIGKILL');
  else child.stdin.end();
  let timeout;
  try{
    const [code,signal]=await Promise.race([exit,new Promise((_,reject)=>{
      timeout=setTimeout(()=>reject(Error('Native shutdown deadline')),18000);
    })]);
    if(crash)assert.ok(signal||code!==0);
    else assert.equal(code,0);
  }finally{
    clearTimeout(timeout);
    if(child.exitCode===null&&child.signalCode===null)child.kill();
    child=null;
  }
}

async function call(route,body) {
  const response=await fetch(origin+route,{headers,method:body===undefined?'GET':'POST',
    body:body===undefined?undefined:JSON.stringify(body),signal:AbortSignal.timeout(20000)});
  return [response.status,await response.json()];
}

async function ok(route,body) {
  const [status,value]=await call(route,body);
  assert.equal(status,200,route+' '+JSON.stringify(value).slice(0,320));
  return value;
}

async function turn(id,request,afterDelta=async()=>{}) {
  const response=await fetch(origin+'/api/chat',{headers,method:'POST',
    body:JSON.stringify({chatId:id,requestId:request,epoch:session.epoch,text:'Проверка V7',model:'v7-recovery:latest',agent:false}),
    signal:AbortSignal.timeout(20000)});
  assert.equal(response.status,200,response.ok?'':await response.text());
  const lines=createInterface({input:Readable.fromWeb(response.body)});
  let terminal;
  for await(const line of lines){
    const frame=JSON.parse(line);
    if(frame.type==='delta')await afterDelta();
    if(frame.persistence)terminal=frame;
  }
  assert.ok(terminal);
  return terminal;
}

async function publicationFault(crash) {
  const {id}=await ok('/api/chats',{});
  const record=path.join(storage,'chats',id+'.json');
  const backup=path.join(root,id+'.previous.json');
  const beforeCalls=calls;
  waitForFault=true;
  const terminal=await turn(id,'fault-'+id,async()=>{
    await fs.rename(record,backup);
    await fs.mkdir(record);
    finishReply();
  });
  waitForFault=false;
  assert.equal(terminal.code,'DESKTOP_STORE_FAILED');
  assert.equal(terminal.persistence.durability,'recovery_journal');
  assert.equal(terminal.persistence.pending,true);
  const pending=await ok('/api/chats/get?id='+id);
  const output=pending.messages.find(row=>row.role==='assistant').content;
  assert.equal(output,paragraph);
  assert.deepEqual(pending,await ok('/api/export?id='+id));
  const [status,error]=await call('/api/workspace/exit',{});
  assert.equal(status,409);
  assert.equal(error.code,'HISTORY_PENDING_SAVE');
  const epoch=session.epoch;
  await stop(crash);
  await open();
  assert.notEqual(session.epoch,epoch);
  const restored=await ok('/api/workspace/pending');
  assert.equal(restored.pending.chatId,id);
  assert.equal(restored.pending.persistence.revision,terminal.persistence.revision);
  assert.deepEqual(await ok('/api/chats/get?id='+id),pending);
  await fs.rmdir(record);
  await fs.rename(backup,record);
  const next=await ok('/api/chats',{});
  const exact=terminal.persistence.revision;
  const answer=await ok('/api/workspace/save?epoch='+session.epoch+'&chatId='+id+'&expectedRevision='+exact);
  assert.equal(answer.persisted_revision,exact);
  assert.deepEqual(await ok('/api/workspace/save',{epoch:session.epoch,chatId:id,expectedRevision:exact}),answer);
  assert.equal((await ok('/api/workspace/pending')).pending,null);
  const durable=await ok('/api/chats/get?id='+id);
  assert.deepEqual(durable.messages,pending.messages);
  assert.equal(durable._history.pending,false);
  assert.equal(calls,beforeCalls+1);
  assert.equal((await turn(next.id,'after-'+id)).type,'done');
  return {exit:crash?'forced_kill_after_journal_ack':'parent_eof',id,exact,provider_calls_before_followup:calls-beforeCalls-1,
    preserved_utf8_bytes:Buffer.byteLength(output),exit_refused_on_persistent_fault:true,autosettle:true,repeat_receipt:true};
}

async function legacyFaults() {
  const {id}=await ok('/api/chats',{});
  const legacy=path.join(storage,'chats.json');
  const target=path.join(storage,'chats','blocked-import.json');
  const finalized=path.join(storage,'chats.json.migrated');
  await stop();
  await fs.mkdir(legacy);
  let catalogue=await open();
  assert.equal(catalogue.history.state,'partial');
  assert.equal(catalogue.history.partial.legacy.failure.operation,'source_open');
  assert.equal((await ok('/api/chats/get?id='+id)).id,id);
  await stop();
  await fs.rmdir(legacy);
  const bytes=JSON.stringify([{id:'blocked-import',messages:[]},{id:'valid-import',messages:[]}]);
  await fs.writeFile(legacy,bytes);
  await fs.mkdir(target);
  catalogue=await open();
  assert.equal(catalogue.history.state,'partial');
  assert.equal(catalogue.history.partial.legacy.failure.record_id,'blocked-import');
  assert.equal((await ok('/api/chats/get?id=valid-import')).id,'valid-import');
  assert.equal(await fs.readFile(legacy,'utf8'),bytes);
  await stop();
  await fs.rmdir(target);
  await fs.mkdir(finalized);
  catalogue=await open();
  assert.equal(catalogue.history.state,'partial');
  assert.equal(catalogue.history.partial.legacy.failure.operation,'source_finalize');
  assert.equal(await fs.readFile(legacy,'utf8'),bytes);
  const valid=await ok('/api/chats/get?id=valid-import');
  await ok('/api/chats/delete',{id:valid.id,expectedRevision:valid._history.revision});
  await stop();
  await fs.rmdir(finalized);
  catalogue=await open();
  assert.equal(catalogue.history.state,'ready');
  assert.equal((await ok('/api/trash')).chats.filter(row=>row.id==='valid-import').length,1);
  assert.ok(!catalogue.chats.some(row=>row.id==='valid-import'));
  assert.equal(await fs.readFile(finalized,'utf8'),bytes);
  return {source_open_partial:true,destination_partial:true,finalize_partial:true,archived_not_resurrected:true,source_preserved:true};
}

async function composerDraft() {
  const route='/api/workspace/composer-draft';
  const empty=await ok(route);
  assert.equal(empty.draft,'');
  const draft='Несохранённый черновик Ω · 日本語\nСтрока 2';
  assert.equal((await ok(route,{epoch:empty.epoch,draft})).saved,true);
  assert.equal((await call(route,{epoch:'preceding-session',draft:'unapproved'}))[0],409);
  assert.equal((await call(route,{epoch:empty.epoch,draft:'x'.repeat((128<<10)+1)}))[0],400);
  assert.equal((await ok(route)).draft,draft);
  assert.equal((await ok('/api/workspace/exit',{})).ready,true);
  await stop();
  await open();
  const restored=await ok(route);
  assert.notEqual(restored.epoch,empty.epoch);
  assert.equal(restored.draft,draft);
  await ok(route,{epoch:restored.epoch,draft:''});
  await stop();
  await open();
  assert.equal((await ok(route)).draft,'');
  return {unicode_after_restart:true,stale_and_oversized_rejected:true,clear_persisted:true};
}

try {
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  await open();
  report.checks.composer_draft=await composerDraft();
  const settings=(await ok('/api/state')).settings;
  await ok('/api/settings',{...settings,provider:'ollama',model:'v7-recovery:latest',
    ollamaUrl:'http://127.0.0.1:'+server.address().port});
  report.checks.disconnected=await publicationFault(false);
  report.checks.killed=await publicationFault(true);
  report.checks.legacy=await legacyFaults();
  assert.equal((await ok('/api/workspace/exit',{})).ready,true);
  assert.equal((await call('/api/chats',{}))[0],409);
  report.checks.clean_exit_fences_mutation=true;
  report.status='PASS';
}catch(error){
  report.error=error.message;
  throw error;
}finally{
  finishReply?.();
  try {await stop();} finally {
    server.closeAllConnections();
    await new Promise(resolve=>server.close(resolve));
    await fs.writeFile(output,JSON.stringify(report,null,2)+'\n');
  }
}
