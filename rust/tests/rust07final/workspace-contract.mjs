import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import {createInterface} from 'node:readline';
import {Readable} from 'node:stream';

const [binary,publicRoot,out]=process.argv.slice(2).map(item=>path.resolve(item));
const scratch=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-v6-contract-'));
const profile=path.join(scratch,'profile');
const records=path.join(profile,'rust-storage','chats');
const report={source:process.env.KVALAH_CANDIDATE_SHA??null,platform:process.platform,
  executable_sha256:createHash('sha256').update(await fs.readFile(binary)).digest('hex'),status:'FAIL',checks:{}};
const pause=millis=>new Promise(resolve=>setTimeout(resolve,millis));
const paragraph='Незавершённый ответ α';
let mode='normal',calls=0,release;
const provider=http.createServer(async (request,response)=>{
  if (request.method==='POST') for await(const _ of request){}
  if(request.url==='/api/tags'){
    response.end(JSON.stringify({models:[{name:'v6-test:latest',model:'v6-test:latest'}]}));
    return;
  }
  if(request.url==='/api/show'){response.end(JSON.stringify({capabilities:['completion','thinking']}));return;}
  if(request.url==='/api/ps'){response.end(JSON.stringify({models:[]}));return;}
  if(request.url!=='/api/chat'){response.end('{}');return;}
  const current=mode;
  calls++;
  response.writeHead(200,{'Content-Type':'application/x-ndjson'});
  const frame=(content,thinking)=>JSON.stringify({message:{role:'assistant',content,thinking},done:false})+'\n';
  if(current==='pending'){
    response.write(frame(paragraph));
    await new Promise(resolve=>{release=resolve;response.once('close',resolve);});
  }else if(current==='large'){
    for(let i=0;i<208&&!response.destroyed;i++){
      const piece=frame(i%2===0?'x'.repeat(65536):'',i%2===1?'y'.repeat(65536):undefined);
      if(!response.write(piece))await new Promise(resolve=>{
        const wake=()=>{
          response.off('drain',wake);
          response.off('close',wake);
          resolve();
        };
        response.once('drain',wake);
        response.once('close',wake);
      });
    }
  }else{
    response.write(frame('Сохранено.\n```rs\nlet value = 1;\n```'));
  }
  if(!response.destroyed)response.end(JSON.stringify({done:true,done_reason:'stop',eval_count:11})+'\n');
});
provider.listen(0,'127.0.0.1');
await once(provider,'listening');
let child,exit,origin,headers,session,diagnostics='';
async function launch(){
  diagnostics='';
  child=spawn(binary,['--local-workspace',profile],{env:{...process.env,KVALAH_DESKTOP_PUBLIC:publicRoot},
    windowsHide:true,stdio:['pipe','pipe','pipe']});
  exit=once(child,'exit');
  child.stderr.setEncoding('utf8').on('data',line=>{diagnostics=(diagnostics+line).slice(-3000)});
  const stream=createInterface({input:child.stdout})[Symbol.asyncIterator]();
  const first=await Promise.race([stream.next(),pause(7000).then(()=>{throw Error('Local startup deadline');})]);
  assert.ok(!first.done,diagnostics);
  const frame=JSON.parse(first.value);
  origin=frame.origin;
  assert.equal(frame.backend,'rust');
  assert.equal(new URL(frame.origin).hostname,'127.0.0.1');
  headers={'X-Local-Token':frame.token,Origin:origin,'Content-Type':'application/json'};
  session=await ok('/api/workspace/session');
  assert.equal(session.mode,'local_chat');
  assert.equal(session.protocol,1);
  assert.equal(session.capabilities.enrollment,false);
  let history;
  for(let i=0;i<250;i++){
    history=await ok('/api/chats/catalog');
    if(['ready','partial'].includes(history.history.state))return history;
    await pause(50);
  }
  assert.fail('Local catalogue did not become available');
}
async function stop(){
  if(!child)return;
  child.stdin.end();
  let timer;
  try{
    const [code]=await Promise.race([exit,new Promise((_,reject)=>{timer=setTimeout(()=>reject(Error('Local shutdown deadline')),18000)})]);
    assert.equal(code,0,diagnostics);
  }finally{
    clearTimeout(timer);
    if(child.exitCode===null&&child.signalCode===null)child.kill();
    child=null;
  }
}
async function call(route, data){
  const response=await fetch(origin+route,{headers,method:data===undefined?'GET':'POST',
    body:data===undefined?undefined:JSON.stringify(data),signal:AbortSignal.timeout(16000)});
  return [response.status,await response.json()];
}
async function ok(route,data){
  const [status,result]=await call(route,data);
  assert.equal(status,200,route+' '+JSON.stringify(result).slice(0,240));
  return result;
}
function command(chatId,requestId,expectedRevision,text){
  return {epoch:session.epoch,requestId,chatId,expectedRevision,text,model:'v6-test:latest',agent:false};
}
async function turn(body,observe=async()=>{}){
  const reply=await fetch(origin+'/api/chat',{headers,method:'POST',body:JSON.stringify(body),signal:AbortSignal.timeout(60_000)});
  assert.equal(reply.status,200,reply.ok?'':(await reply.text()).slice(0,512));
  const lines=createInterface({input:Readable.fromWeb(reply.body)});
  let terminal,last=0;
  const runIds=new Set();
  for await (const line of lines){
    const event=JSON.parse(line);
    assert.equal(event.epoch,session.epoch);
    assert.equal(event.chatId,body.chatId);
    assert.equal(event.sequence,++last);
    runIds.add(event.runId);
    await observe(event);
    if(event.persistence)terminal=event;
  }
  assert.equal(runIds.size,1);
  assert.ok(terminal);
  return terminal;
}

try{
  await launch();
  const state=await ok('/api/state');
  await ok('/api/settings',{...state.settings,provider:'ollama',thinking:true,
    ollamaUrl:'http://127.0.0.1:'+provider.address().port,model:'v6-test:latest',context:4096});
  const a=(await ok('/api/chats',{})).id;
  const b=(await ok('/api/chats',{})).id;
  const initial=await ok('/api/chats/get?id='+a);
  const file=path.join(records,a+'.json'),backup=path.join(scratch,'preceding-record.json');
  mode='pending';
  const wanted=command(a,'pending-save',initial._history.revision,'Сохранить мой ответ');
  const failed=await turn(wanted,async frame=>{
    if(frame.type!=='delta')return;
    await fs.rename(file,backup);
    await fs.mkdir(file);
    release();
  });
  assert.equal(failed.code,'DESKTOP_STORE_FAILED');
  assert.equal(failed.persistence.pending,true);
  assert.notEqual(failed.persistence.revision,failed.persistence.persisted_revision);
  const disk=JSON.parse(await fs.readFile(backup,'utf8'));
  const [blocked]=await call('/api/chat',command(b,'blocked-after-a',undefined,'No second action'));
  assert.ok(blocked>=400);
  assert.equal(calls,1);
  const pending=await ok('/api/chats/get?id='+a);
  const exported=await ok('/api/export?id='+a);
  assert.equal(pending._history.revision,failed.persistence.revision);
  assert.equal(pending._history.pending,true);
  assert.equal(pending.messages.find(message=>message.role==='assistant').content,paragraph);
  assert.deepEqual(pending,exported);
  assert.equal(disk.messages.length,1);
  const [wrong]=await call('/api/workspace/save',{chatId:b,expectedRevision:failed.persistence.revision});
  assert.equal(wrong,409);
  await fs.rmdir(file);
  await fs.rename(backup,file);
  const saved=await ok('/api/workspace/save',{chatId:a,expectedRevision:failed.persistence.revision});
  assert.equal(saved.persisted_revision,pending._history.revision);
  const record=await ok('/api/chats/get?id='+a);
  assert.deepEqual(record.messages,pending.messages);
  assert.equal(record._history.revision,saved.persisted_revision);
  assert.equal(record._history.pending,false);
  const [duplicate,result]=await call('/api/chat',wanted);
  assert.equal(duplicate,409);
  assert.equal(result.code,'WORKSPACE_COMMAND_ALREADY_ACCEPTED');
  assert.equal(calls,1);
  report.checks.pending={failed:failed.persistence,persisted:record._history,duplicate_rejected:true,provider_calls:calls,
    partial_utf8_bytes:Buffer.byteLength(paragraph)};

  const firstPage=await ok('/api/chats/catalog');
  const before=await ok('/api/chats/get?id='+b);
  await ok('/api/rename',{id:b,title:'Новое название',expectedRevision:before._history.revision});
  const [stale,changed]=await call('/api/chats/catalog?revision='+firstPage.history.revision);
  assert.equal(stale,409);
  assert.equal(changed.code,'HISTORY_CHANGED');
  const [staleCommand]=await call('/api/rename',{id:b,title:'Old',expectedRevision:before._history.revision});
  assert.equal(staleCommand,409);
  report.checks.revision={invalidated_listing:true,rejected_mutation:true};

  mode='large';
  const limited=await turn(command(b,'output-envelope',undefined,'Large controlled response'));
  assert.equal(limited.code,'HISTORY_OUTPUT_LIMIT');
  assert.equal(limited.persistence.pending,false);
  const large=await ok('/api/chats/get?id='+b);
  const answer=large.messages.find(message=>message.role==='assistant');
  const length=Buffer.byteLength(JSON.stringify(large));
  assert.equal(answer.partial,true);
  assert.ok(answer.content.length>4<<20 && answer.thinking.length>4<<20);
  assert.ok(length<16<<20 && length>8<<20);
  assert.deepEqual(await ok('/api/export?id='+b),large);
  await stop();
  const legacy=path.join(profile,'rust-storage','chats.json');
  await fs.writeFile(legacy,'[{"id":"first","messages":[]},{"id":"wide","messages":[{"role":"assistant","content":"'
    +'z'.repeat(17<<20)+'"}]},{broken:true},{"id":"last","messages":[]}]');
  const reopened=await launch();
  assert.equal(reopened.history.state,'partial');
  assert.equal(reopened.history.partial.legacy.oversized,1);
  assert.equal(reopened.history.partial.legacy.invalid,1);
  for(const key of ['first','last'])assert.equal((await ok('/api/chats/get?id='+key)).id,key);
  assert.ok((await fs.stat(legacy)).size>17<<20);
  assert.deepEqual((await ok('/api/chats/get?id='+b)).messages,large.messages);
  const [denied,code]=await call('/api/chat',command(b,'over-input-limit',undefined,'Cannot continue this large record'));
  assert.ok(denied>=400);
  assert.equal(code.code,'HISTORY_RECORD_BUDGET');
  mode='normal';
  const next=(await ok('/api/chats',{})).id;
  const followup=await turn(command(next,'new-small-chat',undefined,'Следующий запрос'));
  assert.equal(followup.type,'done',JSON.stringify(followup));
  report.checks.envelope={bytes:length,content:answer.content.length,thinking:answer.thinking.length,
    readable_after_reopen:true,next_permitted_chat:true};
  report.checks.legacy=reopened.history.partial;
  report.status='PASS';
}catch(error){
  report.error=error.message;
  report.stderr=diagnostics;
  throw error;
}finally{
  release?.();
  try{await stop();}finally{
    provider.closeAllConnections();
    await new Promise(resolve=>provider.close(resolve));
    await fs.writeFile(out,JSON.stringify(report,null,2)+'\n');
  }
}
