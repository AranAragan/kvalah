import assert from 'node:assert/strict';
import {execFileSync,spawn} from 'node:child_process';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import {createReadStream} from 'node:fs';
import fs from 'node:fs/promises';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import {setTimeout as sleep} from 'node:timers/promises';
import {Client} from '../../../offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/index.js';
import {StdioClientTransport} from '../../../offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/stdio.js';
import {startNative} from '../rust07completion/http-client.mjs';
import {acquireLocalOwnership} from '../../desktop/ownership.mjs';
import {traceLine,waitForProductAdmission} from './pr11-physical-support.mjs';

import {checkDeviceList,inspectPlacement,placementArgs,queryFields,selectCuda} from './pr11-gpu-selection.mjs';

const [desktop,mcp,engine,weights,report]=process.argv.slice(2).map(arg=>path.resolve(arg));
assert.ok(desktop&&mcp&&engine&&weights&&report);
const platform=process.platform;
assert.ok(['darwin','win32'].includes(platform));
const result={status:'FAIL',source:process.env.KVALAH_TEST_SHA??null,platform,arch:process.arch,
  model:'Qwen2.5-0.5B-Instruct Q4_K_M',syntheticInputs:true,checks:{},timeline:[],admissionPoll:[],
  provider:platform==='darwin'?'Metal':'CUDA',startedAt:new Date().toISOString(),
  crossUser:'NOT_RUN',workerAndTrainingContenders:'NOT_RUN'};
const temp=await fs.realpath(os.tmpdir());
const root=await fs.mkdtemp(path.join(temp,'kvalah-pr11-gpu-'));
const data=path.join(root,'data');
const ws=path.join(root,'workspace');
const fencePath=path.join(data,'resource-ownership.json');
const alias='pr11-resident-qwen';
const device=platform==='darwin'?'MTL0':'CUDA0';
const providerLog=path.join(root,'provider.log');
const start=performance.now();
const events=[];
let desktopApp, authorization, client, server, serverExit, endpoint, loading;
let log='';
const since=()=>Math.round(performance.now()-start);
const record=(event,extra={})=>result.timeline.push({event,ms:since(),...extra});
const run=(exe,args)=>execFileSync(exe,args,{encoding:'utf8',timeout:3000,windowsHide:true}).trim();

async function artifactHash(file){
  const digest=createHash('sha256');
  for await(const bytes of createReadStream(file))digest.update(bytes);
  return digest.digest('hex');
}

function sensors(){
  if(platform==='win32'){
    const data=run('nvidia-smi',['--query-gpu='+queryFields,'--format=csv,noheader,nounits']);
    const gpu=selectCuda(data,process.env.KVALAH_QA_CUDA_UUID);
    return {source:'nvidia-smi',gpu,availableRamBytes:os.freemem()};
  }
  const pressure=Number(run('/usr/sbin/sysctl',['-n','kern.memorystatus_vm_pressure_level']));
  return {source:'kern.memorystatus_vm_pressure_level',pressure,availableRamBytes:os.freemem()};
}

function preflightHardware(){
  const sample=sensors();
  result.hostBefore=sample;
  if(platform==='win32'){
    return sample.gpu.freeVramMiB>=1536 && sample.availableRamBytes>=2.5*1024**3 &&
      sample.gpu.temperatureC<80 && sample.gpu.utilPct<=30;
  }
  return sample.pressure===1;
}

async function waitFor(predicate,label,ms=6000){
  const deadline=performance.now()+ms;
  do {
    const value=await predicate();
    if(value)return value;
    await sleep(15);
  }while(performance.now()<deadline);
  throw Error('Timed out waiting for '+label);
}

async function fence(){
  try{
    const state=JSON.parse(await fs.readFile(fencePath,'utf8'));
    const dispatch=state.provider_dispatch;
    const instance=dispatch?.request?.instance??dispatch?.request?.intent?.instance;
    return {owner:state.owner,generation:state.generation,stage:dispatch?.stage??null,
      providerIdentified:instance?.pid===server.pid};
  }catch(error){
    if(error.code==='ENOENT')return null;
    throw error;
  }
}

async function slots(){
  const res=await fetch(endpoint+'/slots',{signal:AbortSignal.timeout(2000)});
  assert.equal(res.status,200,'llama.cpp slot telemetry unavailable');
  const values=await res.json();
  assert.equal(values.length,1);
  assert.equal(typeof values[0].is_processing,'boolean');
  return values[0].is_processing;
}

async function startDesktop(){
  desktopApp=await startNative(desktop,{data,onReady:ready=>authorization=ready,env:{
    KVALAH_NATIVE_OFFLOAD:'1',KVALAH_NATIVE_OFFLOAD_IPC:'1',KVALAH_NATIVE_COMPUTE_FIXTURE:'0',
    KVALAH_OFFLOAD_CONTEXT_TOKENS:'4096',KVALAH_OFFLOAD_MAX_TOKENS:'192',KVALAH_ADMISSION_TRACE:'1',
    KVALAH_SECRET_DENY:'',
  }});
  client=await connectClient();
}

async function connectClient(){
  const connected=new Client({name:'physical-offload-authority',version:'1.0.0'});
  await connected.connect(new StdioClientTransport({command:mcp,args:['--workspace',ws],stderr:'pipe',env:{
    PATH:'',KVALAH_NATIVE_OFFLOAD:'1',KVALAH_NATIVE_OFFLOAD_IPC:'1',KVALAH_SECRET_DENY:'',
    KVALAH_OFFLOAD_IPC_ENDPOINT:authorization.offloadIpc.endpoint,
    KVALAH_OFFLOAD_IPC_TOKEN:authorization.offloadIpc.workspaceToken,
  }}));
  return connected;
}

async function closeDesktop(){
  await client?.close();
  client=null;
  if(desktopApp){
    events.push(...desktopApp.log().split('\n').flatMap(traceLine));
    await desktopApp.stop();
    desktopApp=null;
  }
}

async function chat(text){
  const {status,body}=await desktopApp.api('/api/chats',{});
  assert.equal(status,200);
  const observed={first:null,runId:null,terminal:null,finished:false};
  const completion=desktopApp.turn({chatId:body.id,text,agent:false},event=>{
    if(event.type==='start')observed.runId=event.runId;
    if(event.type==='delta'&&!observed.first){
      observed.first={ms:since()};
      record('chat-first-token');
    }
    if(event.type==='error'||event.type==='done')observed.terminal=event.code??event.reason;
  },'/api/chat',{timeout:40000}).catch(error=>{
    observed.terminal=error.code??error.name;
    throw error;
  }).finally(()=>{observed.finished=true;});
  completion.catch(()=>{});
  return {observed,completion};
}

const task={kind:'review',strategy:'direct',
  instruction:'What material is recorded for rack P-55? Give one exact line that supports your answer.',
  context:'Routine maintenance had no change in availability.\n'.repeat(123)+'Rack P-55 material: steel.\n'};
function offload(signal,caller=client,input=task){
  return caller.callTool({name:'kvalah_delegate',arguments:input},undefined,{signal,timeout:35000});
}

async function owned(workload){
  const state=await waitFor(async()=>{
    const value=await fence();
    return value?.owner===workload&&value.stage==='observed'&&value.providerIdentified?value:null;
  },workload+' observed dispatch');
  assert.ok(await slots(),'The verified provider slot should be processing during dispatch');
  record(workload+'-observed',state);
  return state;
}

async function idle(label){
  const state=await waitFor(async()=>{
    const value=await fence();
    return value?.owner===null&&!await slots()?value:null;
  },label+' GPU quiescence and lease release');
  record(label+'-released',state);
  return state;
}

try{
  if(!preflightHardware()){
    result.status='BLOCKED';
    throw Error('Insufficient current GPU/RAM budget or unsuitable host sensor state');
  }
  await Promise.all([fs.mkdir(ws),fs.mkdir(data)]);
  result.nodeVersion=process.version;
  result.desktopSha256=await artifactHash(desktop);
  result.mcpSha256=await artifactHash(mcp);
  result.engineSha256=await artifactHash(engine);
  result.modelSha256=await artifactHash(weights);
  assert.equal(result.modelSha256,'74a4da8c9fdbcd15bd1f6d01d621410d31c6fc00986f5eb687824e7b93d7a9db');
  const listener=net.createServer();
  listener.listen(0,'127.0.0.1');
  await once(listener,'listening');
  const port=listener.address().port;
  await new Promise(resolve=>listener.close(resolve));
  endpoint='http://127.0.0.1:'+port;
  await fs.writeFile(path.join(data,'settings.json'),JSON.stringify({
    provider:'openai',baseUrl:endpoint+'/v1',model:alias,context:4096,
  }));
  await startDesktop();
  if(!await waitForProductAdmission(desktopApp,authorization,result.admissionPoll)){
    result.status='BLOCKED';
    throw Error('The actual Governor did not admit the GPU lab');
  }
  loading=await acquireLocalOwnership('model_loading',{signal:AbortSignal.timeout(8000),env:{
    ...process.env,KVALAH_DESKTOP_BACKEND:'rust-lab',KVALAH_TEST_ROOT:root,
    KVALAH_RUST_DESKTOP_BINARY:desktop,
  }});
  record('model-loading-owned',{generation:loading.generation});
  let providerEnv=process.env;
  if(platform==='win32'){
    const selected=result.hostBefore.gpu;
    providerEnv={...process.env,CUDA_VISIBLE_DEVICES:selected.uuid};
    const listed=execFileSync(engine,['--list-devices'],{env:providerEnv,encoding:'utf8',
      windowsHide:true,timeout:8000,stdio:['ignore','pipe','pipe']});
    result.deviceMapping={visible:selected.uuid,ordinal:device,provider:checkDeviceList(listed,selected)};
    assert.equal(sensors().gpu.pci,selected.pci);
  }
  const providerStart=since();
  server=spawn(engine,['-m',weights,'--host','127.0.0.1','--port',String(port),'-c','4096',
    '-ngl','99','-np','1','-t','2','--alias',alias,'--jinja','--slots','--offline',
    ...placementArgs(device,providerLog)],
    {env:providerEnv,windowsHide:true,stdio:['ignore','pipe','pipe']});
  serverExit=once(server,'exit');
  serverExit.catch(()=>{});
  const retain=chunk=>{log=(log+chunk).slice(-128000);};
  server.stdout.on('data',retain);
  server.stderr.on('data',retain);
  result.providerPid=server.pid;
  const loaded=await waitFor(async()=>{
    if(server.exitCode!==null)throw Error('GPU provider exited while loading');
    const current=await fs.readFile(providerLog,'utf8').catch(()=> '');
    const placement=inspectPlacement(current,device);
    return placement?{current,...placement}:null;
  },'GPU layer placement and nonzero model buffer in the provider log',25000);
  result.layers={offloaded:loaded.layers,total:loaded.totalLayers};
  record('layer-placement-observed',{afterSpawnMs:since()-providerStart});
  const ownedLoader=await fence();
  assert.equal(ownedLoader.owner,'model_loading');
  assert.equal(ownedLoader.generation,loading.generation);
  const queued=offload(undefined,client,{...task,context:'Loading probe.\nRack P-55 material: steel.'});
  queued.catch(()=>{});
  record('offload-submitted-while-loading',{generation:loading.generation,gpuAllocated:true});
  await waitFor(()=>fetch(endpoint+'/health',{signal:AbortSignal.timeout(800)}).then(r=>r.ok,()=>false),
    'GPU model residency',25000);
  record('provider-ready',{afterSpawnMs:since()-providerStart});
  await sleep(100);
  assert.equal((await fence()).owner,'model_loading');
  result.deviceBufferMiB=loaded.allocations.reduce((total,value)=>total+value,0);
  result.providerPlacement=loaded.current.split('\n').filter(line=>/offload|model buffer size|KV.*buffer|using device/i.test(line))
    .map(line=>line.replaceAll(weights,'[model-file]'));
  result.hostResident=sensors();
  assert.equal(await slots(),false);
  await loading.release();
  record('model-loading-released',{generation:loading.generation});
  loading=null;
  const queuedReply=await queued;
  const loadingDenial=queuedReply.structuredContent?.error?.code;
  if(queuedReply.isError)assert.ok(['RESOURCE_BUSY','RESOURCE_DENIED','LOCAL_MODEL_BUSY'].includes(loadingDenial),loadingDenial);
  else assert.ok(queuedReply.structuredContent?.localTokens?.calls>0);
  const afterLoading=await idle('after-loading');
  result.checks.modelLoading={loadingGeneration:ownedLoader.generation,after:afterLoading.generation,
    denied:loadingDenial??null,overlap:'GPU allocated under loading permit, inference slot idle until release'};
  result.residentAdmissionPoll=[];
  if(!await waitForProductAdmission(desktopApp,authorization,result.residentAdmissionPoll,0)){
    result.status='BLOCKED';
    throw Error('The actual Governor did not admit the resident provider');
  }
  const listing='Generate a numbered list of 150 distinct laboratory objects, one object per line. Continue until you have listed all 150.';
  const first=await chat(listing);
  await waitFor(()=>{
    if(!first.observed.first&&first.observed.finished){
      throw Error('Chat ended before token one: '+first.observed.terminal);
    }
    return first.observed.first;
  },'first Chat token');
  const chatOwner=await owned('inference');
  const waiting=offload();
  waiting.catch(()=>{});
  assert.equal(first.observed.finished,false);
  record('offload-submitted-during-chat',{generation:chatOwner.generation});
  assert.ok(first.observed.runId);
  const cancel=await desktopApp.api('/api/cancel',{id:first.observed.runId});
  assert.equal(cancel.body?.ok,true);
  const stream=await first.completion;
  assert.ok(stream.some(event=>event.reason==='cancelled'||event.code==='MODEL_CANCELLED'));
  record('chat-stop-acknowledged');
  const draft=await waiting;
  assert.equal(draft.isError??false,false,JSON.stringify(draft.structuredContent));
  assert.ok(draft.structuredContent?.localTokens?.calls>0);
  const afterChat=await idle('chat-then-offload');
  assert.ok(afterChat.generation>chatOwner.generation);
  result.checks.chatThenOffload={chatGeneration:chatOwner.generation,settledGeneration:afterChat.generation,
    offloadUsage:draft.structuredContent.localTokens};

  const cancellation=new AbortController();
  const active=offload(cancellation.signal);
  active.catch(()=>{});
  const offloadOwner=await owned('agent_task');
  const next=await chat('Reply with the word ready.');
  assert.equal(next.observed.first,null);
  record('chat-submitted-during-offload',{generation:offloadOwner.generation});
  cancellation.abort(Error('Stop after observed GPU dispatch'));
  await assert.rejects(active);
  const nextStream=await next.completion;
  assert.ok(nextStream.some(event=>event.type==='delta'));
  assert.ok(nextStream.some(event=>event.type==='done'));
  const afterOffload=await idle('offload-then-chat');
  assert.ok(afterOffload.generation>offloadOwner.generation);
  result.checks.offloadThenChat={offloadGeneration:offloadOwner.generation,settledGeneration:afterOffload.generation};
  const other=await connectClient();
  try{
    const simultaneous={...task,instruction:task.instruction+' Quote only that item.'};
    const pair=await Promise.all([offload(undefined,client,simultaneous),offload(undefined,other,simultaneous)]);
    for(const answer of pair){
      assert.equal(answer.isError??false,false,JSON.stringify(answer.structuredContent));
      assert.ok(answer.structuredContent.localTokens.calls>0);
    }
    const settled=await idle('two-clients');
    result.checks.twoClients={previousGeneration:afterOffload.generation,generation:settled.generation,
      calls:pair.map(answer=>answer.structuredContent.localTokens.calls)};
  }finally{await other.close();}
  const crashStart=since();
  const abandoned=offload();
  const response=abandoned.then(value=>({ok:!value.isError,code:value.structuredContent?.error?.code}),
    error=>({ok:false,code:error.code??error.name}));
  const beforeCrash=await owned('agent_task');
  const previousEndpoint=authorization.offloadIpc.endpoint;
  const previousToken=authorization.offloadIpc.workspaceToken;
  const socketBefore=platform==='darwin'?await fs.lstat(previousEndpoint):null;
  events.push(...desktopApp.log().split('\n').flatMap(traceLine));
  const killed=await desktopApp.kill();
  desktopApp=null;
  record('desktop-killed-before-final-ack',{generation:beforeCrash.generation,exit:killed});
  const retained=await fence();
  assert.equal(retained.owner,'agent_task');
  assert.equal(retained.generation,beforeCrash.generation);
  assert.equal(retained.providerIdentified,true);
  const lost=await response;
  assert.equal(lost.ok,false,'A lost final acknowledgement must not become a success');
  await client.close();
  client=null;
  if(socketBefore){
    const directory=await fs.realpath(path.dirname(previousEndpoint));
    const stale=await fs.lstat(previousEndpoint);
    assert.equal(path.dirname(directory),temp);
    assert.ok(path.basename(directory).startsWith('kvalah-rust-'));
    assert.ok(stale.isSocket()&&stale.ino===socketBefore.ino&&stale.uid===process.getuid());
    await fs.unlink(previousEndpoint);
    await fs.rmdir(directory);
  }
  await startDesktop();
  assert.notEqual(authorization.offloadIpc.endpoint,previousEndpoint);
  assert.notEqual(authorization.offloadIpc.workspaceToken,previousToken);
  await waitFor(async()=>!await slots(),'real provider quiescence after Desktop exit');
  record('provider-slot-idle-after-crash',{generation:retained.generation});
  const restartDraft=await offload();
  assert.equal(restartDraft.isError??false,false,JSON.stringify(restartDraft.structuredContent));
  assert.ok(restartDraft.structuredContent?.localTokens.calls>0);
  const restarted=await idle('app-restart');
  assert.ok(restarted.generation>retained.generation);
  result.checks.lostAckAndProcessRestart={dispatchGeneration:beforeCrash.generation,
    retainedGeneration:retained.generation,ackCode:lost.code??null,successorGeneration:restarted.generation,
    recoveryMs:since()-crashStart,rotatedEndpoint:true,physicalProviderQuiescence:true};
  result.hostAfter=sensors();
  result.status='PASS';
}catch(error){
  result.detail=error.message.replaceAll(root,'[test-profile]').replaceAll(weights,'[model-file]');
}finally{
  try{await closeDesktop();}catch(error){result.cleanup=error.name;result.status='FAIL';}
  if(server&&server.exitCode===null){
    server.kill();
    await serverExit.catch(()=>{});
  }
  if(loading){
    try{await loading.release();}catch(error){result.cleanup=error.name;result.status='FAIL';}
  }
  log += await fs.readFile(providerLog,'utf8').catch(()=> '');
  result.admission=events;
  result.engineTail=log.split('\n').filter(line=>/offload|model buffer|slot.*(idle|release|cancel)|loaded model/i.test(line))
    .slice(-45).join('\n').replaceAll(root,'[test-profile]').replaceAll(weights,'[model-file]');
  await fs.writeFile(report,JSON.stringify(result,null,2)+'\n');
  const resolved=await fs.realpath(root);
  assert.equal(path.dirname(resolved),temp);
  assert.ok(path.basename(resolved).startsWith('kvalah-pr11-gpu-'));
  await fs.rm(resolved,{recursive:true,force:true,maxRetries:5});
}
console.log(JSON.stringify({status:result.status,provider:result.provider,detail:result.detail,checks:result.checks}));
if(result.status!=='PASS')process.exitCode=1;
