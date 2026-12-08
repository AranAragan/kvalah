import assert from 'node:assert/strict';
import {execFileSync,spawn} from 'node:child_process';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import {createReadStream} from 'node:fs';
import fs from 'node:fs/promises';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import {createInterface} from 'node:readline';
import {Readable} from 'node:stream';
import {launch,until} from '../../../scripts/compute-desktop-review.mjs';

const [executable,native,engine,model,report]=process.argv.slice(2,7).map(value=>path.resolve(value));
const [modelSha,engineSha]=process.argv.slice(7,9);
assert.match(modelSha??'',/^[0-9a-f]{64}$/);
assert.match(engineSha??'',/^[0-9a-f]{64}$/);
const scratch=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-m1-packaged-'));
const source=path.join(scratch,'node');
const dest=path.join(scratch,'native');
const evidence={revision:process.env.KVALAH_CANDIDATE_SHA??null,platform:process.platform,
  binary_sha256:{},checks:{},status:'FAIL'};
const hash=async filename=>{
  const digest=createHash('sha256');
  for await(const chunk of createReadStream(filename))digest.update(chunk);
  return digest.digest('hex');
};
const json=(name,value)=>fs.writeFile(path.join(source,name),JSON.stringify(value));
const alias='m1-local-cpu';
let app,provider,providerExit,origin,headers,providerErrors='';
const cli=(verb,...args)=>JSON.parse(execFileSync(native,
  ['profile-migration',verb,source,dest,'--offline',...args],{encoding:'utf8',timeout:45000,windowsHide:true}));
const server=net.createServer().listen(0,'127.0.0.1');
await once(server,'listening');
const port=server.address().port;
await new Promise((resolve,reject)=>server.close(error=>error?reject(error):resolve()));
const endpoint='http://127.0.0.1:'+port;
const api=async route=>{
  const response=await fetch(origin+route,{headers,signal:AbortSignal.timeout(15000)});
  assert.equal(response.status,200,route);
  return response.json();
};
const chat=id=>api('/api/chats/get?id='+id);
async function open(){
  app=await launch(executable,{args:['--rust-native-preview','--user-data-dir='+dest],env:{KVALAH_TEST_ROOT:''}});
  await until(()=>app.evaluate('Boolean(window.kvalahDesktop&&window.kvCompute)'),'packaged renderer IPC',20000);
  const local=await app.evaluate('(async()=>({origin:location.origin,token:await window.kvalahDesktop.getToken()}))()');
  origin=local.origin;
  assert.equal(new URL(origin).hostname,'127.0.0.1');
  headers={'X-Local-Token':local.token,Origin:origin,'Content-Type':'application/json'};
  const owner=await api('/api/runtime/ownership');
  assert.equal(owner.mode,'rust-native-preview');
  assert.equal(owner.chatStore,'kvalah-agent');
  assert.equal(owner.legacyDelegation,false);
  return owner;
}
async function close(){
  if(!app)return;
  try{
    const {pid}=await api('/api/runtime/ownership');
    await app.evaluate('window.kvalahDesktop.quit()');
    await until(()=>{
      try{process.kill(pid,0);return false;}catch(error){return error.code==='ESRCH';}
    },'packaged Native child exited',15000);
  }finally{app.quit();app=null;}
}
async function turn(id,text,cancel=false){
  const signal=AbortSignal.timeout(90000);
  const reply=await fetch(origin+'/api/chat',{method:'POST',headers,signal,body:JSON.stringify({chatId:id,text,agent:false})});
  if(!reply.ok) assert.fail('chat HTTP '+reply.status+': '+(await reply.text()).slice(0,200));
  const lines=createInterface({input:Readable.fromWeb(reply.body),crlfDelay:Infinity});
  let deltaCount=0,runId,terminal,cancelled=false;
  for await(const line of lines){
    if(!line.trim())continue;
    const event=JSON.parse(line);
    if(event.type==='start')runId=event.runId;
    if(event.type==='delta'){
      deltaCount++;
      if(cancel&&!cancelled){
        const stop=await fetch(origin+'/api/cancel',{method:'POST',headers,signal,body:JSON.stringify({id:runId})});
        assert.equal(stop.status,200);
        cancelled=true;
      }
    }
    if(event.type==='done'||event.type==='error')terminal=event;
  }
  assert.ok(deltaCount>0,JSON.stringify(terminal));
  return {deltaCount,terminal};
}

try{
  for(const name of ['data/trash','data/uploads','data/compute-v2/outbox','data/credentials']){
    await fs.mkdir(path.join(source,name),{recursive:true});
  }
  const unicode='Привет, мир — 작업';
  const messages=[{id:'one',role:'user',content:unicode,time:11,
    attachments:[{id:'part-a',name:'пример.txt',kind:'text',size:10}]},
  {id:'two',role:'assistant',content:'Partial: 先',time:12,partial:true}];
  await json('data/chats.json',[
    {id:'first',title:'M1 Archive Fixture',created:10,updated:12,messages,taskStatus:'running',
      project:{path:'fixture-only'},workflow:{phase:'running',terminalReportPending:true}},
    {id:'second',title:'M1 Second Fixture',created:8,updated:10,messages:[],
      uploads:[{id:'part-b',name:'binary.dat',kind:'binary',size:3}]},
  ]);
  await json('data/trash/old.json',{id:'old',title:'M1 Archived Fixture',created:5,updated:6,deletedAt:9,messages:[]});
  await fs.writeFile(path.join(source,'data/uploads/part-a'),'текст');
  await fs.writeFile(path.join(source,'data/uploads/part-a.txt'),'fixture extracted text');
  await fs.writeFile(path.join(source,'data/uploads/part-b'),Buffer.from([1,0,255]));
  await fs.writeFile(path.join(source,'data/compute-v2/outbox/observed'),'fixture lease');
  await json('data/settings.json',{provider:'openai',context:4096,model:alias,baseUrl:endpoint+'/v1',
    temperature:0,agent:false,apiKey:'synthetic-excluded-secret'});
  const members=['data/chats.json','data/settings.json','data/trash/old.json','data/uploads/part-a','data/uploads/part-a.txt',
    'data/uploads/part-b','data/compute-v2/outbox/observed'];
  const original=await Promise.all(members.map(name=>hash(path.join(source,name))));
  const plan=cli('plan');
  assert.equal(plan.status,'READY');
  await assert.rejects(fs.access(dest),{code:'ENOENT'});
  assert.equal(plan.plan.chats,2);
  assert.equal(plan.plan.archived,1);
  assert.equal(plan.plan.attachments,2);
  assert.ok(plan.plan.compatibility['Provider credential']);
  assert.ok(!JSON.stringify(plan).includes('synthetic-excluded-secret'));
  const apply=['--plan',plan.plan_id];
  assert.equal(cli('apply',...apply).status,'APPLIED');
  assert.equal(cli('apply',...apply).status,'ALREADY_APPLIED');
  for(const name of ['credentials','compute-v2']){
    await assert.rejects(fs.access(path.join(dest,'rust-storage',name)),{code:'ENOENT'});
  }
  for(const id of ['part-a','part-b']){
    assert.equal(await hash(path.join(dest,'rust-storage','uploads',id)),await hash(path.join(source,'data/uploads',id)));
  }
  evidence.checks.migration={plan_id:plan.plan_id,objects:plan.plan.objects,compatibility:plan.plan.compatibility,
    chats:plan.plan.chats,archived:plan.plan.archived,attachments:plan.plan.attachments};
  evidence.binary_sha256={electron:await hash(executable),native:await hash(native)};
  evidence.checks.packaged=await open();
  await until(()=>app.evaluate("document.body.innerText.includes('M1 Archive Fixture')"),'imported chat rendered',15000);
  const initial=await chat('first');
  assert.deepEqual(initial.messages,messages);
  assert.equal(initial.taskStatus,'interrupted');
  assert.equal(initial.workflow,undefined);
  assert.equal(initial.m1Import.workflow.terminalReportPending,true);
  const archived=await api('/api/trash');
  assert.match(JSON.stringify(archived),/M1 Archived Fixture/);
  assert.equal((await api('/api/state')).settings.apiKeySet,false);
  const compute=await api('/api/compute/v2/state');
  assert.ok(!compute.link?.device_id);
  await close();
  await open();
  assert.deepEqual(await chat('first'),initial);
  evidence.checks.initial_reopen=true;

  assert.equal(await hash(model),modelSha);
  assert.equal(await hash(engine),engineSha);
  // Keep the synthetic response finite while exercising real llama.cpp token
  // sampling, streaming, cancellation and the Native persistence path.
  const grammar=path.join(scratch,'acceptance.gbnf');
  await fs.writeFile(grammar,'root ::= [a-zA-Z] [a-zA-Z .!?]{127}\n');
  provider=spawn(engine,['--host','127.0.0.1','--port',String(port),'-ngl','0','-m',model,
    '--alias',alias,'-c','4096','-t','1','-np','1','--slots','--chat-template','chatml','--seed','1234',
    '--grammar-file',grammar],
  {windowsHide:true,stdio:['ignore','ignore','pipe']});
  providerExit=once(provider,'exit');
  providerExit.catch(()=>{});
  provider.stderr.setEncoding('utf8').on('data',data=>{providerErrors=(providerErrors+data).slice(-4096);});
  await until(async()=>{
    if(provider.exitCode!==null)throw Error('CPU provider exited');
    try{return (await fetch(endpoint+'/health')).ok;}catch{return false;}
  },'verified existing llama.cpp CPU provider',30000);
  evidence.current_stage='first_provider_turn';
  const first=await turn('second','What is 2 + 2?');
  assert.deepEqual(first.terminal,{type:'done',reason:'completed'});
  evidence.first_turn=first;
  evidence.current_stage='provider_cancel';
  const cancelled=await turn('first','Write a long story about a cat in numbered paragraphs.',true);
  assert.equal(cancelled.terminal?.code,'MODEL_CANCELLED',JSON.stringify(cancelled.terminal));
  const cancelledChat=await chat('first');
  assert.equal(cancelledChat.taskStatus,'cancelled');
  assert.ok(cancelledChat.messages.some(message=>message.role==='assistant'&&message.content?.length>0));
  await until(async()=>{
    const response=await fetch(endpoint+'/slots');
    return response.ok&&(await response.json()).every(slot=>slot.is_processing===false);
  },'cancelled llama.cpp slot is idle',15000);
  await close();
  await open();
  assert.deepEqual(await chat('first'),cancelledChat);
  evidence.current_stage='provider_followup';
  const next=await turn('second','What is 1 + 1?');
  assert.deepEqual(next.terminal,{type:'done',reason:'completed'});
  evidence.checks.provider={engine:'llama.cpp CPU',model: path.basename(model),model_sha256:modelSha,
    engine_sha256:engineSha,context:4096,chat_template:'chatml',temperature:0,output_characters:128,
    first,cancelled,next,
    cancelled_partial_reopened:true};
  assert.deepEqual(await Promise.all(members.map(name=>hash(path.join(source,name)))),original);
  evidence.checks.source_unchanged=true;
  evidence.status='PASS';
}catch(error){
  evidence.error=error.message;
  if(providerErrors)evidence.provider_errors=providerErrors;
  throw error;
}finally{
  try{await close();}catch{app?.quit();}
  if(provider?.exitCode===null&&provider.signalCode===null)provider.kill();
  await providerExit?.catch(()=>{});
  await fs.writeFile(report,JSON.stringify(evidence,null,2)+'\n');
}
