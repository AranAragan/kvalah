import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { createReadStream } from 'node:fs';
import fs from 'node:fs/promises';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { Readable } from 'node:stream';
import { createInterface } from 'node:readline';
import { launch, until } from '../../../scripts/compute-desktop-review.mjs';

const [executable,llama,model,report]=process.argv.slice(2,6).map(value=>path.resolve(value));
const expectedModel=process.argv[6];
const chatTemplate=process.argv[7];
const preview=process.env.KVALAH_PROVIDER_NATIVE_PREVIEW==='1';
const mode=preview?'--rust-native-preview':'--rust-storage';
assert.ok(executable&&llama&&model&&report);
assert.match(expectedModel??'',/^[0-9a-f]{64}$/);
const scope=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah packaged modes-'));
const alias='kvalah-cpu-local';
const launchArgs=['--user-data-dir='+scope];
const isolation={KVALAH_TEST_ROOT:''};
const digest=async file=>{
  const hash=createHash('sha256');
  for await(const block of createReadStream(file))hash.update(block);
  return hash.digest('hex');
};
const bind=net.createServer().listen(0,'127.0.0.1');
await once(bind,'listening');
const port=bind.address().port;
await new Promise((resolve,reject)=>bind.close(error=>error?reject(error):resolve()));
const endpoint='http://127.0.0.1:'+port;
let normal,native,provider,providerExit;
let providerLog='';
const evidence={source:process.env.KVALAH_CANDIDATE_SHA??null,platform:process.platform,isolated:true};

async function open(mode=[]){
  const app=await launch(executable,{args:[...launchArgs,...mode],env:isolation});
  try{
    await until(()=>app.evaluate('Boolean(window.kvalahDesktop&&window.kvCompute)'),
      'packaged renderer and IPC are ready',15000);
    return app;
  }catch(error){
    app.quit();
    throw error;
  }
}

async function api(app,route,body){
  const response=await app.evaluate(`(async()=>{
    const options={headers:{'X-Local-Token':await window.kvalahDesktop.getToken()}};
    const value=${JSON.stringify(body??null)};
    if(value!==null){options.method='POST';options.headers['Content-Type']='application/json';options.body=JSON.stringify(value);}
    const result=await fetch(${JSON.stringify(route)},options);
    return {status:result.status,body:await result.json()};
  })()`);
  assert.equal(response.status,200,JSON.stringify(response.body));
  return response.body;
}

async function chat(app,id,text,cancel=false){
  const {origin,token}=await app.evaluate('(async()=>({origin:location.origin,token:await window.kvalahDesktop.getToken()}))()');
  assert.equal(new URL(origin).hostname,'127.0.0.1');
  const headers={'X-Local-Token':token,'Content-Type':'application/json',Origin:origin};
  const signal=AbortSignal.timeout(120000);
  const response=await fetch(origin+'/api/chat',{method:'POST',headers,signal,
    body:JSON.stringify({chatId:id,text,agent:false})});
  if(!response.ok)assert.fail(await response.text());
  const stream=createInterface({input:Readable.fromWeb(response.body),crlfDelay:Infinity});
  const frames=[];
  let runId,cancelled=false;
  for await(const line of stream){
    if(!line.trim())continue;
    const event=JSON.parse(line);
    frames.push(event);
    if(event.type==='start')runId=event.runId;
    if(cancel&&event.type==='delta'&&!cancelled){
      const stop=await fetch(origin+'/api/cancel',{method:'POST',headers,signal,body:JSON.stringify({id:runId})});
      assert.equal(stop.status,200);
      cancelled=true;
    }
  }
  return frames;
}

function completed(frames) {
  assert.deepEqual(frames.at(-1),{type:'done',reason:'completed'});
  assert.ok(frames.some(event=>event.type==='delta'));
}

async function closeNative(){
  const {pid}=await api(native,'/api/runtime/ownership');
  await native.evaluate('window.kvalahDesktop.quit()');
  await until(()=>{
    try{process.kill(pid,0);return false;}catch(error){return error.code==='ESRCH';}
  },'native child released its writer');
  native.quit();
  native=null;
}

try{
  // Both instances use the same ordinary CLI profile root. TEST_ROOT does
  // not grant distinct ProcessSingleton keys for this scenario.
  evidence.stage='node_start';
  normal=await open();
  const existing=await api(normal,'/api/chats',{});
  const legacyPath=path.join(scope,'data','chats',existing.id+'.json');
  const legacyHash=await digest(legacyPath);
  evidence.stage='preview_start';
  native=await open([mode]);
  const owner=await api(native,'/api/runtime/ownership');
  assert.equal(owner.mode,mode.slice(2));
  assert.equal(owner.legacyDelegation,false);
  assert.equal(owner.chatStore,'kvalah-agent');
  assert.equal(owner.provider,'kvalah-inference');
  evidence.owner=owner;
  await api(native,'/api/compute/v2/feature',{enabled:true});
  assert.equal((await api(native,'/api/compute/v2/state')).test_mode,false);

  const invite='kvalah-compute://pair?e=https%3A%2F%2F127.0.0.1%3A4319&fp='+('11'.repeat(32))+'&c=123456';
  const forwarded=spawn(executable,[...launchArgs,mode,invite],
    {env:{...process.env,...isolation},windowsHide:true,stdio:'ignore'});
  const forwardedExit=once(forwarded,'exit');
  try {
    await until(()=>native.evaluate(`document.querySelector('#kcInvitation')?.value===${JSON.stringify(invite)}`),
      'preview received the second-instance invitation',15000);
    assert.equal((await forwardedExit)[0],0);
  }finally{
    if(forwarded.exitCode===null&&forwarded.signalCode===null)forwarded.kill();
  }
  assert.equal(await normal.evaluate('Boolean(document.querySelector("#kcInvitation"))'),false);
  evidence.singleton={node_and_rust_live:true,shared_profile_root:true,test_root:false,preview_received_invite:true};

  evidence.stage='local_provider';
  const modelSha=await digest(model);
  assert.equal(modelSha,expectedModel);
  const apiKey=randomUUID();
  provider=spawn(llama,['--host','127.0.0.1','--port',String(port),'-ngl','0','-m',model,
    '--alias',alias,'-c','4096','-t','1','-np','1','--slots','--api-key',apiKey,
    ...(chatTemplate?['--chat-template',chatTemplate]:[])],
    {windowsHide:true,stdio:['ignore','ignore','pipe']});
  providerExit=once(provider,'exit');
  providerExit.catch(()=>{});
  provider.stderr.setEncoding('utf8').on('data',value=>{providerLog=(providerLog+value).slice(-65536);});
  await until(async()=>{
    if(provider.exitCode!==null)throw Error('CPU provider exited');
    try{return (await fetch(endpoint+'/health')).ok;}catch{return false;}
  },'real CPU llama.cpp server is ready',30000);
  const settings=await api(native,'/api/settings',{context:4096,provider:'openai',model:alias,temperature:0.25,replyLanguage:'auto',
    baseUrl:endpoint+'/v1',workspace:path.join(scope,'rust-storage','workspace'),agent:false,apiKey});
  assert.equal(settings.apiKeySet,true);
  assert.equal(settings.apiKey,undefined);
  assert.ok((await api(native,'/api/models')).models.some(item=>item.name===alias));
  const conversation=await api(native,'/api/chats',{});
  const first=await chat(native,conversation.id,'What is 2 + 2?');
  const deltas=first.filter(event=>event.type==='delta');
  evidence.provider={kind:'OpenAI-compatible loopback',engine:'llama.cpp CPU',model_sha256:modelSha,
    engine_sha256:await digest(llama),delta_events:deltas.length,terminal:first.at(-1)};
  completed(first);
  const next=await api(native,'/api/chats',{});
  completed(await chat(native,next.id,'What is 2 + 2?'));
  evidence.provider.completion_then_next=true;
  const cancelConversation=await api(native,'/api/chats',{});
  const cancelled=await chat(native,cancelConversation.id,'Write a story about a cat in 30 sentences.',true);
  assert.equal(cancelled.at(-1)?.code,'MODEL_CANCELLED',JSON.stringify(cancelled.at(-1)));
  assert.ok(cancelled.some(event=>event.type==='delta'));
  evidence.provider.cancelled=true;
  await until(async()=>{
    const slots=await fetch(endpoint+'/slots',{headers:{Authorization:'Bearer '+apiKey}});
    if(!slots.ok)return false;
    const rows=await slots.json();
    return rows.length===1&&rows[0].is_processing===false;
  },'the actual llama.cpp slot is idle before the next request',15000);
  evidence.provider.local_slot_idle_before_next=true;
  const recovered=await api(native,'/api/chats',{});
  const followup=await chat(native,recovered.id,'What is 2 + 2?');
  evidence.provider.followup_terminal=followup.at(-1);
  completed(followup);
  evidence.provider.cancel_then_next=true;
  const stored=await api(native,'/api/chats/get?id='+conversation.id);
  const storedCancelled=await api(native,'/api/chats/get?id='+cancelConversation.id);
  assert.equal(storedCancelled.taskStatus,'cancelled');
  assert.ok(storedCancelled.messages.some(row=>row.role==='assistant' && row.content.length>0));
  await closeNative();
  evidence.stage='preview_reopen';
  native=await open([mode]);
  assert.deepEqual(await api(native,'/api/chats/get?id='+conversation.id),stored);
  assert.deepEqual(await api(native,'/api/chats/get?id='+cancelConversation.id),storedCancelled);
  assert.equal((await api(normal,'/api/chats/get?id='+existing.id)).id,existing.id);
  assert.equal(await digest(legacyPath),legacyHash);
  evidence.provider.chat_persisted=true;
  const reopened=await api(native,'/api/chats',{});
  completed(await chat(native,reopened.id,'What is 2 + 2?'));
  evidence.provider.reopen_then_next=true;
  await closeNative();
  evidence.status='PASS';
}catch(error){
  evidence.status='FAIL';
  evidence.error=error.message;
  throw error;
}finally{
  await fs.writeFile(report,JSON.stringify(evidence,null,2)+'\n');
  await fs.writeFile(report+'.provider.stderr.log',providerLog);
  native?.quit();
  normal?.quit();
  if(provider&&provider.exitCode===null&&provider.signalCode===null)provider.kill();
  await providerExit?.catch(()=>{});
  await fs.rm(scope,{recursive:true,force:true,maxRetries:10,retryDelay:100})
    .catch(error=>console.error('Profile cleanup:',error.code));
}
