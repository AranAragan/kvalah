import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { createReadStream } from 'node:fs';
import fs from 'node:fs/promises';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { launch, until } from '../../../scripts/compute-desktop-review.mjs';

const [executable,llama,model,report]=process.argv.slice(2,6).map(value=>path.resolve(value));
const expectedModel=process.argv[6];
const chatTemplate=process.argv[7];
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
  return app.evaluate(`(async()=>{
    const headers={'X-Local-Token':await window.kvalahDesktop.getToken(),'Content-Type':'application/json'};
    const response=await fetch('/api/chat',{method:'POST',headers,body:JSON.stringify(${JSON.stringify({chatId:id,text,agent:false})})});
    if(!response.ok)throw Error(await response.text());
    const reader=response.body.getReader();
    const decoder=new TextDecoder();
    let pending='',frames=[],cancelled=false,runId;
    while(true){
      const {done,value}=await reader.read();
      if(done) break;
      pending+=decoder.decode(value,{stream:true});
      const lines=pending.split(String.fromCharCode(10));
      pending=lines.pop();
      for(const line of lines){
        if(!line.trim())continue;
        const event=JSON.parse(line);frames.push(event);
        if(event.type==='start')runId=event.runId;
        if(${cancel}&&event.type==='delta'&&!cancelled){
          cancelled=true;
          const stop=await fetch('/api/cancel',{method:'POST',headers,body:JSON.stringify({id:runId})});
          if(!stop.ok)throw Error(await stop.text());
        }
      }
    }
    if(pending.trim())frames.push(JSON.parse(pending));
    return frames;
  })()`);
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
  native=await open(['--rust-storage']);
  const owner=await api(native,'/api/runtime/ownership');
  assert.equal(owner.mode,'rust-storage');
  assert.equal(owner.legacyDelegation,false);
  assert.equal(owner.chatStore,'kvalah-agent');
  assert.equal(owner.provider,'kvalah-inference');
  evidence.owner=owner;
  await api(native,'/api/compute/v2/feature',{enabled:true});
  assert.equal((await api(native,'/api/compute/v2/state')).test_mode,false);

  const invite='kvalah-compute://pair?e=https%3A%2F%2F127.0.0.1%3A4319&fp='+('11'.repeat(32))+'&c=123456';
  const forwarded=spawn(executable,[...launchArgs,'--rust-storage',invite],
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
    '--alias',alias,'-c','4096','-t','1','--api-key',apiKey,
    ...(chatTemplate?['--chat-template',chatTemplate]:[])],
    {windowsHide:true,stdio:['ignore','ignore','pipe']});
  providerExit=once(provider,'exit');
  providerExit.catch(()=>{});
  provider.stderr.setEncoding('utf8').on('data',value=>{providerLog=(providerLog+value).slice(-65536);});
  await until(async()=>{
    if(provider.exitCode!==null)throw Error('CPU provider exited');
    try{return (await fetch(endpoint+'/health')).ok;}catch{return false;}
  },'real CPU llama.cpp server is ready',30000);
  const settings=await api(native,'/api/settings',{context:4096,provider:'openai',model:alias,temperature:0,
    baseUrl:endpoint+'/v1',workspace:path.join(scope,'rust-storage','workspace'),agent:false,apiKey});
  assert.equal(settings.apiKeySet,true);
  assert.equal(settings.apiKey,undefined);
  assert.ok((await api(native,'/api/models')).models.some(item=>item.name===alias));
  const conversation=await api(native,'/api/chats',{});
  const first=await chat(native,conversation.id,'Once upon a time, a little cat named Pip found a ball. Finish the story.');
  const deltas=first.filter(event=>event.type==='delta');
  evidence.provider={kind:'OpenAI-compatible loopback',engine:'llama.cpp CPU',model_sha256:modelSha,
    engine_sha256:await digest(llama),delta_events:deltas.length,terminal:first.at(-1)};
  assert.equal(first.at(-1)?.type,'done',JSON.stringify(first.at(-1)));
  assert.ok(deltas.length>0);
  const cancelConversation=await api(native,'/api/chats',{});
  const cancelled=await chat(native,cancelConversation.id,'Once upon a time, a new story began.',true);
  assert.equal(cancelled.at(-1)?.code,'MODEL_CANCELLED',JSON.stringify(cancelled.at(-1)));
  evidence.provider.cancelled=true;
  const stored=await api(native,'/api/chats/get?id='+conversation.id);
  await closeNative();
  evidence.stage='preview_reopen';
  native=await open(['--rust-storage']);
  assert.deepEqual(await api(native,'/api/chats/get?id='+conversation.id),stored);
  assert.equal((await api(normal,'/api/chats/get?id='+existing.id)).id,existing.id);
  assert.equal(await digest(legacyPath),legacyHash);
  evidence.provider.chat_persisted=true;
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
