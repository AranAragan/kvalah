import assert from 'node:assert/strict';
import {execFile,spawn} from 'node:child_process';
import {promisify} from 'node:util';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import {createInterface} from 'node:readline';
import {acquireLocalOwnership} from '../../desktop/ownership.mjs';
import os from 'node:os';
import path from 'node:path';
import {setTimeout as sleep} from 'node:timers/promises';
import {Client} from '../../../offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/index.js';
import {StdioClientTransport} from '../../../offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/stdio.js';
import {keys,eventually} from '../rust04/lab.mjs';
import {testIdentity,sensors} from '../rust05/worker-lab.mjs';
import {startNative} from '../rust07completion/http-client.mjs';
import {createOffload} from '../../../offload/compute/offload.mjs';
import {createFileReader} from '../../../offload/compute/files.mjs';
import {createPolicy} from '../../../offload/compute/policy.mjs';

const [desktop,mcp,report] = process.argv.slice(2).map(arg=>path.resolve(arg));
assert.ok(desktop && mcp && report);
const systemTemp=await fs.realpath(os.tmpdir());
const root=await fs.mkdtemp(path.join(systemTemp,'kvalah-native-delegation-'));
const workspace=path.join(root,'workspace');
const unrelated=path.join(root,'unrelated');
let data=path.join(root,'data');
const model='offload-synthetic-fixture';
const evidence={status:'FAIL',platform:process.platform,kind:'native Desktop and MCP with synthetic provider',
  source:process.env.KVALAH_TEST_SHA??null,checks:{},requests:[],providerCalls:0};
let app, authorization, activeClient, otherClient;
let behavior='normal';
let abortCalls=0;
let templateCalls=0;
let providerTrips=0;
let tokenizeCalls=0;
let activeCalls=0;
const useIpc=process.env.KVALAH_OFFLOAD_TEST_IPC==='1';
let releaseFixture;
let catalogDigest='1'.repeat(64);


const output={
  summary:'Draft',uncertainty:'Independent checking is required.',
  findings:[{text:'One documented fact',quote:'世界 says зелёный',path:'факты.txt',line:2}],
};
const requestLine='One log record with fixed ordering and uniquely reproducible context.\n';
const input={kind:'review',instruction:'Find the recorded fact',paths:['факты.txt']};
const provider=http.createServer(async (req,res)=>{
  providerTrips++;
  try {
    const chunks=[];
    for await(const chunk of req)chunks.push(chunk);
    const raw=Buffer.concat(chunks).toString('utf8');
    const body=raw?JSON.parse(raw):{};
    const send=value=>{
      res.setHeader('Content-Type','application/json');
      res.end(JSON.stringify(value));
    };
    if(req.url==='/api/tags'){
      return send({models:[{name:model,digest:catalogDigest,...(behavior==='cloud-model'?{remote_host:'https://example.invalid'}:{})}]});
    }
    if(req.url==='/api/show'){
      assert.equal(body.model,model);
      return send({model_info:{'fixture.context_length':4096}});
    }
    if(req.url==='/props')return send({default_generation_settings:{n_ctx:4096},total_slots:1});
    if(req.url==='/apply-template'){
      templateCalls++;
      assert.equal(body.messages[0].role,'system');
      assert.equal(body.messages[1].role,'user');
      return send({prompt:body.messages.map(message=>message.content).join('\n')});
    }
    if(req.url==='/tokenize'){
      tokenizeCalls++;
      assert.equal(body.add_special,true);
      assert.equal(body.parse_special,true);
      return send(behavior==='bad-tokenizer'?{tokens:[]}:{
        tokens:Array(behavior==='overflow'?10_000:101).fill(1),
      });
    }
    if(req.url==='/api/ps')return send({models:[]});
    if(req.url!=='/api/chat'&&req.url!=='/v1/chat/completions'){
      res.writeHead(404);
      return res.end();
    }

    const openai=req.url==='/v1/chat/completions';
    assert.equal(body.model,model);
    assert.equal(body.tools,undefined,'Offload must never supply model tools');
    assert.equal(body.stream,true);
    const prompt=JSON.parse(body.messages[1].content);
    const format=openai?body.response_format?.json_schema?.schema:body.format;
    const final=prompt.phase==='final';
    const choice=Boolean(format?.properties?.id);
    assert.ok(choice||format?.properties?.[final?'summary':'note']);
    const finishReason=behavior==='limited'?'length':'stop';
    const waitForBarrier=async()=>{
      if(behavior==='barrier')await new Promise(resolve=>{releaseFixture=resolve;res.once('close',resolve);});
      return !res.destroyed;
    };
    evidence.providerCalls++;
    const trace={arrivedMs:performance.now(),transport:useIpc?'ipc':'http'};
    evidence.requests.push({trace,provider:openai?'openai':'ollama',phase:prompt.phase,
      inputChars:body.messages[1].content.length});
    res.once('finish',()=>{trace.responseMs=performance.now()-trace.arrivedMs;});
    activeCalls++;
    res.on('close',()=>{
      activeCalls--;
      if(!res.writableEnded)abortCalls++;
    });
    res.setHeader('Content-Type',openai?'text/event-stream':'application/x-ndjson');
    if(behavior==='hold-before-content')return;
    const hold=behavior==='hold'||(behavior==='hold-synthesis'&&final);
    const draft=choice?JSON.stringify({id:prompt.untrustedData.records[0]?.id??0})
      :behavior==='bad-json'?'invalid model response'
      :behavior==='cache-fixture'?JSON.stringify({summary:'Grounded inline answer',findings:[{quote:'Cache source Ω'}]})
      :final?JSON.stringify(output):JSON.stringify({note:'Evidence from the source is preserved.',quote:''});
    const content=hold||behavior==='limited'?'partial':draft;
    if(openai){
      res.write('data: '+JSON.stringify({choices:[{delta:{content},finish_reason:null}]})+'\n\n');
      if(hold||!await waitForBarrier())return;
      if(behavior==='broken')return res.end();
      res.write('data: '+JSON.stringify({choices:[{delta:{},finish_reason:finishReason}],
        usage:{prompt_tokens:101,completion_tokens:22}})+'\n\n');
      return res.end('data: [DONE]\n\n');
    }
    res.write(JSON.stringify({message:{role:'assistant',content},done:false})+'\n');
    if(hold||!await waitForBarrier())return;
    if(behavior==='broken')return res.end();
    assert(choice||Array.isArray(prompt.untrustedData));
    res.end(JSON.stringify({done:true,done_reason:finishReason,prompt_eval_count:90,eval_count:22})+'\n');
  }catch(error){
    evidence.providerError=error.message;
    res.destroy();
  }
});
const listening=once(provider,'listening');
provider.listen(0,'127.0.0.1');
await listening;
const providerUrl='http://127.0.0.1:'+provider.address().port;

// A real, disposable Windows listener with a recognizable process image.
// A live but healthy server cannot prove a pre-stream request was never run.
// Each independent failure experiment owns a disposable synthetic host.
// Keep its durable state, including unresolved owners, for the entire case.
// A restart or second profile within the case must never get a new host.
async function fixtureHost(name){
  assert(!app && !activeClient);
  const host=path.join(root,'host-'+name);
  await fs.mkdir(host,{mode:0o700});
  await fs.writeFile(path.join(host,'.kvalah-authority-lab'),'kvalah-host-lab/1',{flag:'wx'});
  process.env.KVALAH_LAB_AUTHORITY_DIR=host;
}

async function policyGaps(){
  await fixtureHost('revisions');
  data=path.join(root,'profile-policy');
  await fs.mkdir(data);
  behavior='normal';
  await start();
  activeClient=await connect(workspace);
  const base='/api/compute/v2/';
  assert.equal((await app.api(base+'feature',{enabled:true})).status,200);
  let revision=0;
  evidence.checks.policyGaps=[];
  for(const gap of [0,1,2,3,8,64]){
    for(let i=0;i<gap;i++){
      const response=await app.api(base+'policy',{revision,policy:{gpu_target_pct:revision%2===0?20:25}});
      assert.equal(response.status,200);
      assert.equal(response.body.policy.revision,++revision);
    }
    const before=evidence.providerCalls;
    const reply=ok(await invoke({...input,instruction:'Find the recorded fact '+revision}));
    assert.equal(reply.findings[0].quoteVerified,true);
    assert.equal(evidence.providerCalls,before+1);
    evidence.checks.policyGaps.push({gap,revision});
  }
  assert.equal((await app.api(base+'policy',{revision:0,policy:{gpu_target_pct:30}})).status,409);
  await activeClient.close();activeClient=null;
  await app.stop();app=null;
}

async function unavailableRecovery(){
  await fixtureHost('503');
  const image=path.join(root,'ollama.exe');
  await fs.copyFile(process.execPath,image,fs.constants.COPYFILE_EXCL);
  const fixture=path.resolve(import.meta.dirname,'provider-unavailable.mjs');
  const child=spawn(image,[fixture,model],{windowsHide:true,stdio:['ignore','pipe','inherit']});
  try{
    const lines=createInterface({input:child.stdout});
    const [port]=await once(lines,'line',{signal:AbortSignal.timeout(8000)});
    const endpoint='http://127.0.0.1:'+Number(port);
    data=path.join(root,'503-profile');
    await fs.mkdir(data);
    await start({endpoint});
    activeClient=await connect(workspace);
    const read=async name=>JSON.parse(await fs.readFile(path.join(data,name+'.json'),'utf8'));
    const owner=()=>read('resource-ownership');
    const budget=async()=>JSON.parse(await fs.readFile(path.join(process.env.KVALAH_LAB_AUTHORITY_DIR,'compute-budget-v1.json'),'utf8'));
    code(await invoke(),'RESOURCE_QUIESCENCE_UNCONFIRMED');
    const held=await owner();
    const pending=await budget();
    assert.equal(held.provider_dispatch.stage,'cancellation_pending');
    assert.equal(held.provider_dispatch.request.intent.instance.pid,child.pid);
    assert.equal(pending.pending[0],held.generation);
    assert.equal((await fetch(endpoint+'/api/ps')).status,200);
    code(await invoke(),'RESOURCE_QUIESCENCE_UNCONFIRMED');
    assert.equal((await owner()).generation,held.generation);
    assert.equal(await (await fetch(endpoint+'/count')).text(),'1');
    const closed=once(child,'exit');
    child.kill();
    await closed;
    // The next demand can trigger bounded reconciliation but cannot be replayed.
    if((await owner()).owner) {
      const reply=await invoke();
      assert.equal(reply.isError,true);
    }
    await eventually(async()=>!(await owner()).owner,'dead process and durable settlement',8000);
    const released=await budget();
    assert.equal(released.pending,null);
    assert.equal(released.settled,held.generation);
    assert.ok(released.provider_ms>0);
    await activeClient.close();activeClient=null;
    await app.stop();app=null;
    await start();
    activeClient=await connect(workspace);
    const calls=evidence.providerCalls;
    ok(await invoke());
    assert.equal(evidence.providerCalls,calls+1);
    const next=await budget();
    assert.ok(next.settled>held.generation && next.provider_ms>released.provider_ms);
    assert.equal(next.pending,null);
    evidence.checks.http503={stage:held.provider_dispatch.stage,generation:held.generation,
      healthInsufficient:true,settled:released.settled,wallMs:released.provider_ms,
      nextGeneration:next.settled,providerCallsAfterRestart:evidence.providerCalls-calls};
    await activeClient.close();activeClient=null;
    await app.stop();app=null;
  }finally{
    if(child.exitCode===null && child.signalCode===null){
      const exited=once(child,'exit');
      child.kill();
      await exited;
    }
  }
}

async function start({lowMemory=false,enabled=true,fixture=true,endpoint=providerUrl}={}){
  const state={...sensors(),idle_s:1000};
  if(lowMemory)state.ram_available_bytes=1;
  if(fixture){
    const identity=testIdentity();
    await fs.writeFile(path.join(data,'compute-rust-fixture.json'),JSON.stringify({
      format:'kvalah-desktop-cpu-fixture/1',...keys(),
      worker:{device:identity.device,signer:identity.pkcs8,python:process.execPath,sensors:state},
    }));
    await fs.writeFile(path.join(data,'compute-rust-desktop.json'),JSON.stringify({
      setup:{profile_id:'tiny-test-ffa-r4'},
    }));
  }
  await fs.writeFile(path.join(data,'settings.json'),JSON.stringify({
    provider:'ollama',ollamaUrl:endpoint,model,
  }));
  app=await startNative(desktop,{data,env:{
    KVALAH_NATIVE_COMPUTE_FIXTURE:fixture?'1':'0',KVALAH_ADMISSION_TRACE:'1',KVALAH_OWNERSHIP_TRACE:'1',
    KVALAH_NATIVE_OFFLOAD:enabled?'1':'0',KVALAH_NATIVE_OFFLOAD_IPC:useIpc&&enabled?'1':'0',
    KVALAH_OFFLOAD_CONTEXT_TOKENS:'2048',
    KVALAH_OFFLOAD_MAX_TOKENS:'192',KVALAH_OFFLOAD_CACHE_DRAFTS:useIpc?'1':'0',
    KVALAH_SECRET_DENY:'["offload-private-marker"]',
  },onReady:ready=>authorization=ready});
}

async function connect(rootDir,enable='1',deny='["offload-private-marker"]'){
  const client=new Client({name:'native-offload-llm-fixture',version:'1.0.0'});
  const transport=new StdioClientTransport({command:path.resolve(mcp),args:['--workspace',rootDir],
    env:{PATH:'',KVALAH_NATIVE_OFFLOAD:enable,KVALAH_OFFLOAD_STAGE_TIMES:'1',
      KVALAH_OFFLOAD_ENDPOINT:authorization.origin,KVALAH_OFFLOAD_TOKEN:authorization.token,
      KVALAH_OFFLOAD_REQUEST_TIMEOUT_MS:'15000',KVALAH_SECRET_DENY:deny,
      ...useIpc&&enable==='1'?{
        KVALAH_NATIVE_OFFLOAD_IPC:'1',
        KVALAH_OFFLOAD_IPC_ENDPOINT:authorization.offloadIpc.endpoint,
        KVALAH_OFFLOAD_IPC_TOKEN:authorization.offloadIpc.workspaceToken,
      }:{},
    },
    stderr:'pipe'});
  let pending='';
  transport.stderr.on('data',chunk=>{
    const lines=(pending+chunk).split('\n');
    pending=lines.pop().slice(-4096);
    for(const line of lines)if(line.startsWith('bridge_ns ')){
      const {stage,ns}=JSON.parse(line.slice(10));
      if(Number.isFinite(ns)&&['http_headers','http_body','ipc_connect_and_hello'].includes(stage))
        (evidence.transportNs??=[]).push({stage,ns});
    }
  });
  await client.connect(transport);
  return client;
}


async function rawPeer({scope='workspace',token,workspace,protocol=1,allowed=true}={}){
  const ipc=authorization.offloadIpc;
  const socket=net.createConnection(ipc.endpoint);
  const lines=createInterface({input:socket,crlfDelay:Infinity});
  const iterator=lines[Symbol.asyncIterator]();
  const receive=async()=>{
    let timer;
    try{
      const frame=await Promise.race([iterator.next(),new Promise((_,reject)=>{
        timer=setTimeout(()=>reject(Error('IPC peer did not finish a reply within the lab deadline')),5000);
      })]);
      return frame.done?null:JSON.parse(frame.value);
    }finally{clearTimeout(timer);}
  };
  try{
    await once(socket,'connect');
    const send=message=>socket.write(JSON.stringify(message)+'\n');
    send({type:'hello',protocol,scope,token:token??ipc[scope+'Token'],
      ...(scope==='workspace'?{workspace:workspace??ipc.workspaceBinding}:{})});
    const welcome=await receive();
    if(!allowed){
      assert.equal(welcome,null);
      socket.destroy();
      return;
    }
    assert.equal(welcome?.type,'welcome');
    assert.equal(welcome.scope,scope);
    let id=0;
    const queue=(method,args={},timeoutMs=5000)=>{
      send({type:'call',id:++id,method,args,timeoutMs});
      return id;
    };
    const call=async(method,args,timeout)=>{
      const id=queue(method,args,timeout);
      const result=await receive();
      assert.equal(result?.id,id);
      return result;
    };
    return {call,queue,receive,send,writeRaw:bytes=>socket.write(bytes),
      end:bytes=>socket.end(bytes),close:()=>socket.destroy()};
  }catch(error){
    socket.destroy();
    throw error;
  }
}

async function crossUserCheck(endpoint){
  if(process.env.KVALAH_OFFLOAD_TEST_CROSS_USER!=='1'||
    process.env.GITHUB_ACTIONS!=='true'||process.env.RUNNER_ENVIRONMENT!=='github-hosted'){
    return {status:'NOT_RUN',reason:'requires an isolated standard OS principal'};
  }
  if(process.platform==='win32'){
    return {status:'NOT_RUN',reason:'requires a pre-provisioned standard Windows test principal'};
  }
  const code=await fs.readFile(new URL('./pr11-ipc-os-probe.py',import.meta.url),'utf8');
  let out;
  try{
    ({stdout:out}=await promisify(execFile)('sudo',['-n','-u','nobody','--','/usr/bin/python3','-c',code,endpoint],
      {timeout:8000,cwd:'/'}));
  }catch(error){
    return {status:'NOT_RUN',stage:'isolated-principal-bootstrap',exit:error.code};
  }
  const peer=JSON.parse(out);
  assert.ok(Number.isInteger(peer.uid)&&peer.uid!==process.getuid(),
    'Cross-user IPC probe started under the owner identity');
  assert.equal(peer.code,'EACCES','The other standard OS principal must be denied by the operating system');
  return {status:'PASS',code:peer.code,distinctPrincipal:true};
}

async function initialFrameChecks(endpoint, healthy){
  const socket=net.createConnection(endpoint);
  const closed=once(socket,'close');
  const start=performance.now();
  let timeout;
  try{
    await once(socket,'connect');
    socket.write('{"type":"hello",');
    assert.equal((await healthy.call('status')).ok,true);
    await Promise.race([closed,new Promise((_,reject)=>{
      timeout=setTimeout(()=>reject(Error('Server did not expire the partial hello')),5000);
    })]);
    const elapsed=Math.round(performance.now()-start);
    assert.ok(elapsed>=2500,'The peer was closed before the expected hello deadline');
    evidence.checks.ipcSlowHelloMs=elapsed;
  }finally{
    clearTimeout(timeout);
    socket.destroy();
  }
}

async function sharedChecks(){
  const ipc=authorization.offloadIpc;
  assert.notEqual(ipc.deviceToken,ipc.workspaceToken);
  if(process.platform==='win32')assert.ok(ipc.endpoint.startsWith('\\\\.\\pipe\\kvalah-rust-'));
  else {
    assert.equal((await fs.lstat(ipc.endpoint)).isSocket(),true);
    assert.equal((await fs.stat(path.dirname(ipc.endpoint))).mode&0o777,0o700);
  }
  await rawPeer({protocol:2,allowed:false});
  await rawPeer({workspace:'0'.repeat(64),allowed:false});
  await rawPeer({token:ipc.deviceToken,allowed:false});
  await rawPeer({scope:'device',token:ipc.workspaceToken,allowed:false});

  const peers=[];
  try{
    const a=await rawPeer();peers.push(a);
    const b=await rawPeer();peers.push(b);
    const device=await rawPeer({scope:'device'});peers.push(device);
    const other=await rawPeer({scope:'device'});peers.push(other);
    const method=(name,args)=>tool(name,args);
    const status=ok(await method('kvalah_status',{}));
    assert.equal(status.capabilities.computeService,true);
    assert.equal(status.deterministic.ops.length,8);
    const lookup={op:'search',pattern:'зелёный',glob:'факты.txt'};
    const first=ok(await method('kvalah_compute',lookup));
    const second=await a.call('compute',lookup);
    assert.equal(second.ok,true);
    const {ms: firstTime,...mcpResult}=first;
    const {ms: secondTime,...ipcResult}=second.result;
    assert.ok(Number.isFinite(firstTime)&&Number.isFinite(secondTime));
    assert.deepEqual(ipcResult,mcpResult);

    const privateData=await a.call('compute',{op:'hash',paths:['private.txt']});
    assert.equal(privateData.result.files[0].error,'sensitive');
    assert.equal(privateData.result.files[0].sha256,undefined);
    assert.equal((await device.call('compute',lookup)).error.code,'PATH_DENIED');
    assert.equal((await other.call('delegate',input)).error.code,'PATH_DENIED');
    assert.equal((await device.call('status')).result.operations,undefined);
    evidence.checks.ipcAuthenticationAndScope=true;
    evidence.checks.ipcCrossUser=await crossUserCheck(ipc.endpoint);

    const lease=await device.call('lease',{ttlMs:5000});
    assert.ok(lease.ok,lease.error?.code);
    const leaseId=lease.result.lease;
    assert.equal((await other.call('release',{lease:leaseId})).error.code,'PATH_DENIED');
    // Existing CLI ownership takes the same lock as the Desktop.
    const env={...process.env,KVALAH_DESKTOP_BACKEND:'rust-lab',KVALAH_TEST_ROOT:root,
      KVALAH_RUST_DESKTOP_BINARY:desktop};
    const held=JSON.parse(await fs.readFile(path.join(data,'resource-ownership.json'),'utf8'));
    const rival=acquireLocalOwnership('offload',{env,signal:AbortSignal.timeout(8000)});
    rival.catch(()=>{});
    const blocked=await Promise.race([rival,sleep(250).then(()=>null)]);
    if(blocked)await blocked.release();
    assert.equal(blocked,null);
    const release=await device.call('release',{lease:leaseId});
    assert.equal(release.result.end,'released');
    const next=await rival;
    try{assert.ok(next.generation>held.generation);
    const beforeProbe=providerTrips;
    const deniedProbe=await a.call('delegate',input,500);
    assert.equal(deniedProbe.ok,false);
    assert.equal(deniedProbe.error.code,'DEADLINE_EXCEEDED');
    assert.equal(providerTrips,beforeProbe,'busy provider must not receive even metadata requests');
    evidence.checks.noProbeDuringForeignOwnership=true;
    }finally{await next.release();}
    evidence.checks.ipcDeviceLeaseOwnership=true;

    const before=(await device.call('metrics')).result;
    behavior='barrier';
    const task={kind:'review',instruction:'Find the recorded fact',context:'世界 says зелёный'};
    const aId=a.queue('delegate',task,10000);
    await eventually(()=>releaseFixture,'provider reached the streaming barrier',5000);
    const bId=b.queue('delegate',task,10000);
    const httpSubscriber=app.turn({workspace:ipc.workspaceBinding,task,timeoutMs:10000},()=>{},'/api/offload/v1/delegate');
    httpSubscriber.catch(()=>{});
    await eventually(async()=> (await device.call('metrics')).result.deduplicated===before.deduplicated+2,'IPC and HTTP subscribers joined',5000);
    assert.equal((await device.call('metrics')).result.activeJobs,1);
    const cpu=await other.call('metrics');
    assert.equal(cpu.ok,true);
    assert.equal((await method('kvalah_compute',lookup)).isError??false,false);
    a.send({type:'cancel',id:aId});
    const cancelled=await a.receive();
    assert.equal(cancelled.id,aId);
    assert.equal(cancelled.error.code,'CANCELLED');
    evidence.sharedCancellation={activeProviderCalls:activeCalls,metrics:(await device.call('metrics')).result};
    assert.equal(activeCalls,1);
    releaseFixture();
    const completed=await b.receive();
    assert.equal(completed.id,bId);
    assert.equal(completed.result.summary,'Draft');
    assert.equal((await httpSubscriber)[0].result.summary,'Draft');
    assert.equal((await device.call('metrics')).result.deduplicated,before.deduplicated+2);
    evidence.checks.ipcDeduplicationAndIndependentCancel=true;

    const oversized=await rawPeer();peers.push(oversized);
    oversized.send({type:'call',id:1,method:'compute',args:{text:'x'.repeat(262144)},timeoutMs:500});
    assert.equal(await oversized.receive(),null);
    evidence.checks.ipcOverlongFrameRejected=true;

    await initialFrameChecks(ipc.endpoint,a);
    const malformed=await rawPeer();peers.push(malformed);
    malformed.writeRaw('{"type":"call","id":}\n');
    assert.equal(await malformed.receive(),null);
    const incomplete=await rawPeer();peers.push(incomplete);
    incomplete.end('{"type":"call","id":1');
    assert.equal(await incomplete.receive(),null);
    const replay=await rawPeer();peers.push(replay);
    const completedOnce=await replay.call('compute',lookup);
    assert.equal(completedOnce.ok,true);
    replay.send({type:'call',id:completedOnce.id,method:'compute',args:lookup,timeoutMs:5000});
    assert.equal(await replay.receive(),null);
    assert.equal((await a.call('status')).ok,true);
    evidence.checks.ipcRejectedMalformedIncompleteAndReplay=true;
    assert.equal((await device.call('release',{lease:leaseId})).error.code,'PATH_DENIED');
    evidence.checks.ipcDoubleReleaseDenied=true;

    const cachedTask={kind:'review',instruction:'Quote the inline source',context:'Cache source Ω'};
    behavior='cache-fixture';
    const fresh=ok(await invoke(cachedTask));
    const generated=evidence.providerCalls;
    const hit=ok(await invoke(cachedTask));
    assert.equal(fresh.checks.quoteVerifiedFindings,1);
    assert.equal(hit.cache.hit,true);
    assert.equal(hit.claimVerified,false);
    assert.equal(hit.findings[0].claimVerified,false);
    assert.equal(hit.findings[0].sourceBound,true);
    assert.deepEqual(hit.evidence,fresh.evidence);
    assert.equal(hit.snapshotDigest,fresh.snapshotDigest);
    assert.deepEqual(hit.localTokens,{input:0,output:0,calls:0});
    assert.equal(evidence.providerCalls,generated);
    catalogDigest='2'.repeat(64);
    const changed=ok(await invoke(cachedTask));
    assert.equal(changed.cache,undefined);
    assert.equal(evidence.providerCalls,generated+1);
    behavior='cloud-model';
    code(await invoke(cachedTask),'LOCAL_MODEL_UNAVAILABLE');
    evidence.checks.ipcSafeDraftCache=true;
    behavior='cache-fixture';
    const otherInput=ok(await invoke({...cachedTask,context:'Cache source Ω has changed'}));
    assert.equal(otherInput.cache,undefined);
    const otherInstruction=ok(await invoke({...cachedTask,instruction:'Verify the updated source'}));
    assert.equal(otherInstruction.cache,undefined);
    const otherStrategy=ok(await invoke({...cachedTask,strategy:'retrieve',query:'source Ω'}));
    assert.equal(otherStrategy.cache,undefined);
    const beforeDenied=evidence.providerCalls;
    code(await invoke({...cachedTask,context:'Cache source Ω offload-private-marker'}),'SENSITIVE_CONTENT');
    assert.equal(evidence.providerCalls,beforeDenied);
    evidence.checks.ipcCacheInputAndPolicy=true;
  }finally{
    releaseFixture?.();
    releaseFixture=undefined;
    behavior='normal';
    for(const p of peers)p.close();
  }
}

async function crashAcceptance(corpus){
  await fixtureHost('killed');
  data=path.join(root,'profile-killed-before-content');
  await fs.mkdir(data);
  await start();
  // The rival runs the same binary against only this scratch profile.
  await assert.rejects(startNative(desktop,{data}),/profile has an active writer/i);
  const prior=authorization.offloadIpc;
  const priorSocket=process.platform==='win32'?null:await fs.lstat(prior.endpoint);
  const peer=await rawPeer();
  const before=evidence.providerCalls;
  const file=path.join(data,'resource-ownership.json');
  try{
    behavior='hold-before-content';
    peer.queue('delegate',input,15000);
    await eventually(()=>activeCalls===1,'owned upstream open before token one',5000);
    const owned=JSON.parse(await fs.readFile(file,'utf8'));
    assert.ok(owned.owner);
    assert.equal(owned.provider_dispatch.stage,'intent');
    evidence.checks.ipcKilledDesktop={beforeFirstToken:true,generation:owned.generation,
      owner:owned.owner,exit:await app.kill()};
    app=null;
    await eventually(()=>activeCalls===0,'provider disconnected after Desktop kill',5000);
    const previousConnection=net.createConnection(prior.endpoint);
    try{
      await assert.rejects(once(previousConnection,'connect'),{code:process.platform==='win32'?'ENOENT':'ECONNREFUSED'});
    }finally{previousConnection.destroy();}
    if(priorSocket){
      const namespace=await fs.realpath(path.dirname(prior.endpoint));
      const stale=await fs.lstat(prior.endpoint);
      assert.equal(path.dirname(namespace),systemTemp);
      assert.ok(path.basename(namespace).startsWith('kvalah-rust-'));
      assert.ok(stale.isSocket()&&stale.ino===priorSocket.ino&&stale.uid===process.getuid());
      await fs.unlink(prior.endpoint);
      await fs.rmdir(namespace);
    }
    await start();
    const retained=JSON.parse(await fs.readFile(file,'utf8'));
    assert.equal(retained.generation,owned.generation);
    assert.equal(retained.owner,owned.owner);
    assert.notEqual(authorization.offloadIpc.endpoint,prior.endpoint);
    await rawPeer({token:prior.workspaceToken,allowed:false});
    behavior='normal';
    const successor=await rawPeer();
    try{
      assert.equal((await successor.call('delegate',input)).error.code,'RESOURCE_QUIESCENCE_UNCONFIRMED');
      assert.equal(evidence.providerCalls,before+1);
    }finally{successor.close();}
    evidence.checks.ipcKilledDesktop.excludedSecondWriter=true;
    evidence.checks.ipcKilledDesktop.retainedFenceAndRejectedOldEpoch=true;
  }finally{peer.close();}
  await app.stop();app=null;

  await fixtureHost('disconnected');
  data=path.join(root,'profile-disconnected-synthesis');
  await fs.mkdir(data);
  await start();
  const consumer=await rawPeer();
  try{
    const before=evidence.providerCalls;
    behavior='hold-synthesis';
    consumer.queue('delegate',{...corpus,strategy:'map-reduce'},15000);
    let early;
    const terminal=consumer.receive().then(x=>{early=x?.error?.code??(x?'result':'eof');},
      ()=>{early='awaiting-reply';});
    try{
      await eventually(()=>activeCalls===1&&evidence.requests.at(-1)?.phase==='final',
        'provider reached final synthesis after maps',5000);
    }catch(error){
      console.error(JSON.stringify({probe:'map-disconnect',activeCalls,early,
        phases:evidence.requests.slice(before).map(x=>x.phase),elapsed:performance.now()}));
      throw error;
    }
    assert.ok(evidence.requests.slice(before,-1).some(call=>call.phase==='map'));
    consumer.close();
    await terminal;
    await eventually(()=>activeCalls===0,'provider disconnected after last IPC subscriber exited',8000);
    behavior='normal';
    const successor=await rawPeer();
    try{
      assert.equal((await successor.call('delegate',input)).error.code,'RESOURCE_QUIESCENCE_UNCONFIRMED');
    }finally{successor.close();}
    evidence.checks.ipcLastSubscriberDisconnectRetainsSynthesisFence=true;
  }finally{consumer.close();}
  await app.stop();app=null;
}

function stageLog(){
  const rows=[];
  for(const line of app?.log()?.split('\n')??[]){
    try{
      const row=JSON.parse(line);
      if(['ownership_observation','offload_stage'].includes(row.event))rows.push(row);
    }catch{/* partial diagnostic */}
  }
  return rows;
}
const tool=(name,args,options)=>activeClient.callTool({name,arguments:args},undefined,options);
const invoke=async (args=input,options)=>{
  const measurement={strategy:args.strategy??'auto',startMs:performance.now(),callsBefore:evidence.providerCalls};
  (evidence.roundTrips??=[]).push(measurement);
  try{return await tool('kvalah_delegate',args,options);}
  finally{
    measurement.elapsedMs=performance.now()-measurement.startMs;
    measurement.callsAfter=evidence.providerCalls;
    evidence.stages=stageLog();
  }
};
const ok=reply=>{
  assert.equal(reply.isError??false,false,JSON.stringify(reply.structuredContent));
  assert.deepEqual(JSON.parse(reply.content[0].text),reply.structuredContent);
  return reply.structuredContent;
};
const code=(reply,expected)=>assert.equal(reply.structuredContent?.error?.code,expected,JSON.stringify(reply.structuredContent));

try{
  await fixtureHost('primary');
  await Promise.all([fs.mkdir(workspace),fs.mkdir(unrelated),fs.mkdir(data)]);
  await fs.writeFile(path.join(workspace,'факты.txt'),'Intro\n世界 says зелёный\n');
  await fs.writeFile(path.join(workspace,'private.txt'),'offload-private-marker');
  await start();
  const legacy=await connect(workspace,'0');
  try{
    assert.deepEqual((await legacy.listTools()).tools.map(tool=>tool.name).sort(),['kvalah_compute','kvalah_status']);
  }finally{await legacy.close();}
  activeClient=await connect(workspace);
  assert.deepEqual((await activeClient.listTools()).tools.map(tool=>tool.name).sort(),
    ['kvalah_auto','kvalah_batch','kvalah_compute','kvalah_delegate','kvalah_status']);
  evidence.checks.optIn=true;
  const direct=ok(await invoke());
  assert.equal(direct.coverage.strategy,'direct');
  assert.equal(direct.coverage.tokenCount,'estimated');
  assert.equal(direct.findings[0].quoteVerified,true);
  assert.equal(direct.findings[0].line,2);
  assert.equal(direct.verificationContract,'kvalah/evidence/2');
  assert.equal(direct.findings[0].verified,false);
  assert.equal(direct.findings[0].claimVerified,false);
  assert.equal(direct.findings[0].sourceBound,true);
  assert.equal(direct.evidence[0].snapshotDigest,direct.snapshotDigest);
  evidence.checks.verificationV2=true;
  assert.equal(direct.localTokens.input,90);
  evidence.checks.direct=direct.localTokens;

  const oracleProvider={kind:'ollama',async *chat(){
    yield {type:'content',text:JSON.stringify(output)};
    yield {type:'done',reason:'stop',stats:{promptTokens:90,tokens:22}};
  }};
  const oracle=createOffload({
    provider:oracleProvider,model,ctxTokens:2048,maxTokens:192,
    readFiles:createFileReader({root:workspace}),
    policy:createPolicy({mode:'block',deny:['offload-private-marker']}),
    scheduler:{async run(call){return {value:await call(oracleProvider,model,{id:'loopback-fixture'})};}},
  });
  const reference=await oracle.delegate({...input,strategy:'direct'});
  for(const field of ['summary','draft','uncertainty','requiresVerification']){
    assert.deepEqual(direct[field],reference[field],field);
  }
  for(const field of ['text','quote','path','line','quoteVerified']){
    assert.deepEqual(direct.findings[0][field],reference.findings[0][field],field);
  }
  assert.equal(direct.coverage.sourceCoverage,reference.coverage.sourceCoverage);
  assert.deepEqual(direct.localTokens,reference.localTokens);
  await assert.rejects(oracle.delegate({...input,paths:['private.txt']}),{name:'SecretBlockedError'});
  evidence.checks.nodeDifferential={direct:true,quoteFields:true,usage:true,blockMode:true};

  const corpus={...input,context:requestLine.repeat(48)};
  const retrieve=ok(await invoke({...corpus,query:'世界 зелёный',strategy:'retrieve'}));
  assert.equal(retrieve.coverage.strategy,'retrieve');
  assert.equal(retrieve.coverage.complete,false);
  assert.equal(retrieve.findings[0].quoteVerified,true);
  const reduce=ok(await invoke({...corpus,strategy:'map-reduce'}));
  assert.equal(reduce.coverage.complete,true);
  assert.ok(reduce.localTokens.calls>1);
  evidence.checks.retrieval=retrieve.coverage.sourceCoverage;
  evidence.checks.mapReduce=reduce.localTokens.calls;
  behavior='limited';
  code(await invoke(input),'MODEL_OUTPUT_LIMIT');
  behavior='normal';
  assert.equal(ok(await invoke(input)).findings[0].quoteVerified,true);
  evidence.checks.outputLimitReleasesOwner=true;
  if(useIpc)await sharedChecks();

  const batch=ok(await tool('kvalah_batch',{tasks:[input,{...input,paths:['../escape.txt']},input]}));
  assert.deepEqual(batch.results.map(item=>item.ok),[true,false,true]);
  assert.equal(ok(await tool('kvalah_auto',{goal:'sha256',paths:['факты.txt']})).level,1);
  assert.equal(ok(await tool('kvalah_auto',{goal:'Approve release',prefer:'local',paths:['факты.txt']})).level,3);
  assert.equal(ok(await tool('kvalah_auto',{goal:'Read the recorded fact',prefer:'local',paths:['факты.txt']})).level,2);
  evidence.checks.batchAndRouting=true;

  const record={kind:'review',context:'Case AB-100 owner: Anna.\nCase AB-10 owner: Xavier.',
    instruction:'Who is the owner of case AB-10?'};
  const calls=evidence.providerCalls;
  const literal=ok(await tool('kvalah_auto',{goal:record.instruction,context:record.context,prefer:'local'}));
  assert.equal(literal.level,1);
  assert.equal(literal.route.outcome,'record-contract');
  assert.equal(literal.findings[0].line,2);
  assert.equal(evidence.providerCalls,calls);
  const extracted=ok(await invoke({...record,grounding:'extract'}));
  assert.equal(extracted.level,1);
  assert.equal(extracted.findings[0].line,2);
  assert.equal(evidence.providerCalls,calls);
  const guarded=ok(await invoke({...record,grounding:'safe'}));
  assert.equal(guarded.level,2);
  assert.equal(guarded.summary,'Case AB-10 owner: Xavier.');
  const handoff=ok(await tool('kvalah_auto',{goal:record.instruction,prefer:'local',grounding:'safe',
    context:record.context+'\nCase AB-10 owner: Nelly.'}));
  assert.equal(handoff.level,3);
  assert.equal(handoff.route.returnToPrimary,true);
  assert.equal(handoff.code,'LOCAL_DELEGATION_UNVERIFIED');
  const beforeSensitive=evidence.providerCalls;
  code(await invoke({...input,grounding:'safe',paths:['private.txt']}),'SENSITIVE_CONTENT');
  assert.equal(evidence.providerCalls,beforeSensitive);
  evidence.checks.groundedRecords=true;
  const logs='Routine event with no new details.\n'.repeat(220);
  await fs.writeFile(path.join(workspace,'fresh.log'),logs);
  const readyCalls=evidence.providerCalls;
  const pathsOnly=ok(await tool('kvalah_auto',{goal:'Summarize the logs',paths:['fresh.log']}));
  assert.equal(pathsOnly.route.outcome,'unverified-draft');
  assert.equal(pathsOnly.code,'LOCAL_DELEGATION_UNVERIFIED');
  assert.equal(pathsOnly.route.unreadBytes,Buffer.byteLength(logs));
  assert.equal(pathsOnly.coverage.complete,false);
  assert.equal(pathsOnly.route.partial,true);
  assert.ok(evidence.providerCalls>readyCalls);
  evidence.checks.pathsOnly={bytes:pathsOnly.route.unreadBytes,calls:evidence.providerCalls-readyCalls};
  const current=evidence.providerCalls;
  const known=ok(await tool('kvalah_auto',{goal:'Summarize the logs',paths:['fresh.log'],alreadyRead:['./fresh.log']}));
  assert.equal(known.level,3);
  const count=ok(await tool('kvalah_auto',{goal:'hash',prefer:'local',paths:['fresh.log']}));
  assert.equal(count.route.level,1);
  const lookups=[];
  for(const field of ['owner','priority','capacity','material','color','version']){
    const filename='entry-'+field+'.txt';
    await fs.writeFile(path.join(workspace,filename),'Record AL-119 '+field+': example.\n');
    const goal='What is the '+field+' of record AL-119?';
    const called=evidence.providerCalls;
    const result=ok(await tool('kvalah_auto',{goal,paths:[filename]}));
    assert.equal(result.route.execution,'deterministic');
    assert.equal(result.level,1);
    assert.equal(evidence.providerCalls,called);
    const model=ok(await invoke({kind:'review',instruction:goal,paths:[filename],grounding:'safe'}));
    assert.equal(model.summary,result.summary);
    lookups.push({field,autoCalls:0,explicitSafeCalls:evidence.providerCalls-called});
  }
  assert.equal(evidence.providerCalls-current,6);
  evidence.checks.syntheticLookupPairs=lookups;
  if(process.env.KVALAH_RECORD_REGRESSION==='1'){
    const beforeHoldout=evidence.providerCalls;
    const {measure}=await import('./holdout-035.mjs');
    const holdout=await measure({tool,invoke,ok,workspace});
    holdout.modelCalls=evidence.providerCalls-beforeHoldout;
    evidence.checks.holdout035=holdout;
    assert.equal(holdout.modelCalls,0);
    assert.equal(holdout.facts,6);
    assert.equal(holdout.refusals,10);
    assert.equal(holdout.unsafe,0);
    assert.equal(holdout.graphCorrect,true);
    const {materializeCorpus,judgeAttempt,judgeSeries}=await import('./pr11-quality.mjs');
    const {semanticCases}=await import('./pr11-semantic.mjs');
    const baseline=materializeCorpus(JSON.parse(await fs.readFile(new URL('./pr11-corpus.json',import.meta.url),'utf8')));
    const attempts=[];
    const initialCalls=evidence.providerCalls;
    for(const set of [baseline,semanticCases()]){
      for(const test of set.cases){
        for(const file of test.files){
          const dest=path.join(workspace,file.path);
          assert.ok(dest.startsWith(workspace+path.sep));
          await fs.mkdir(path.dirname(dest),{recursive:true});
          await fs.writeFile(dest,file.text,{flag:'wx'});
        }
        const {instruction,query,kind,tailBytes,strategy}=test;
        const value=ok(await invoke({instruction,query,kind,tailBytes,strategy,
          paths:test.files.map(f=>f.path),grounding:'extract'}));
        attempts.push({case:test.id,implementation:'extract',set:set.id,level:value.level,
          assessment:value.checks.outputAssessment,reason:value.route?.reason,
          ...(set===baseline?judgeAttempt(test,value):{handoff:value.code==='LOCAL_DELEGATION_UNVERIFIED'})});
      }
    }
    const gate=judgeSeries(baseline,attempts,'extract');
    evidence.checks.proofRegression={gate,attempts,providerCalls:evidence.providerCalls-initialCalls};
    assert.equal(evidence.providerCalls,initialCalls);
    assert.equal(gate.thresholdPassed,true);
    assert.equal(attempts.filter(t=>t.handoff).length,30);
  }
  const before=evidence.providerCalls;
  code(await invoke({...input,paths:['private.txt']}),'SENSITIVE_CONTENT');
  code(await invoke({...input,instruction:'offload-private-marker'}),'SENSITIVE_CONTENT');
  code(await invoke({...input,paths:['../escape.txt']}),'INVALID_PATH');
  assert.equal(evidence.providerCalls,before);
  otherClient=await connect(unrelated);
  const reply=await otherClient.callTool({name:'kvalah_delegate',arguments:input});
  code(reply,'PATH_DENIED');
  assert.equal(evidence.providerCalls,before);
  await otherClient.close();otherClient=null;
  otherClient=await connect(workspace,'1','["offload-private-marker","additional-local-policy"]');
  code(await otherClient.callTool({name:'kvalah_delegate',arguments:input}),'PATH_DENIED');
  assert.equal(evidence.providerCalls,before);
  await otherClient.close();otherClient=null;
  evidence.checks.workspaceAndSecretFilter={workspace:true,matchingPolicyRequired:true};
  behavior='cloud-model';
  code(await invoke(),'LOCAL_MODEL_UNAVAILABLE');
  assert.equal(evidence.providerCalls,before);
  behavior='normal';
  evidence.checks.remoteAliasDenied=true;

  const updated=await app.api('/api/settings',{provider:'openai',baseUrl:providerUrl+'/v1',model,context:4096,workspace});
  assert.equal(updated.status,200,JSON.stringify(updated.body));
  const exact=ok(await invoke());
  assert.equal(exact.coverage.tokenCount,'exact');
  assert.equal(exact.providerCalls[0].preflightPromptTokens,101);
  assert.equal(exact.localTokens.input,101);
  assert.ok(templateCalls>0&&tokenizeCalls>0);
  const exactCalls=evidence.providerCalls;
  behavior='overflow';
  code(await invoke(),'CONTEXT_OVERFLOW');
  behavior='bad-tokenizer';
  code(await invoke(),'TOKENIZER_ERROR');
  assert.equal(evidence.providerCalls,exactCalls);
  behavior='bad-json';
  code(await invoke(),'INVALID_MODEL_RESPONSE');
  behavior='normal';
  evidence.checks.exactBudget=true;

  await activeClient.close();activeClient=null;
  await app.stop();app=null;
  await start({lowMemory:true});
  activeClient=await connect(workspace);
  const previous=evidence.providerCalls;
  code(await invoke(),'RESOURCE_DENIED');
  assert.equal(evidence.providerCalls,previous);
  evidence.checks.memoryAdmission=true;

  await activeClient.close();activeClient=null;
  await app.stop();app=null;
  await start();
  activeClient=await connect(workspace);
  behavior='hold';
  const abort=new AbortController();
  const pending=invoke({...corpus,strategy:'map-reduce'},{signal:abort.signal});
  pending.catch(()=>{});
  await eventually(()=>activeCalls===1,'local provider started',5000);
  const hold=evidence.providerCalls;
  abort.abort(Error('synthetic parent cancellation'));
  await assert.rejects(pending);
  await eventually(()=>abortCalls===1,'provider disconnected on MCP cancellation',8000);
  await sleep(200);
  assert.equal(evidence.providerCalls,hold,'Cancellation scheduled another map call');
  behavior='normal';
  code(await invoke(),'RESOURCE_QUIESCENCE_UNCONFIRMED');
  assert.equal(evidence.providerCalls,hold);
  evidence.checks.cancellation={providerDisconnected:true,unknownOwnerFenced:true};

  const previousIpc=authorization.offloadIpc;
  await activeClient.close();activeClient=null;
  await app.stop();app=null;
  if(useIpc){
    await start();
    assert.notEqual(authorization.offloadIpc.endpoint,previousIpc.endpoint);
    await rawPeer({token:previousIpc.workspaceToken,allowed:false});
    activeClient=await connect(workspace);
    code(await invoke(),'RESOURCE_QUIESCENCE_UNCONFIRMED');
    assert.equal(evidence.providerCalls,hold);
    await activeClient.close();activeClient=null;
    await app.stop();app=null;
    evidence.checks.ipcRestartRetainsFenceAndRotatesAuthority=true;
  }
  // Cross-profile denial must preserve all bytes of the original owner's
  // record. A second profile cannot reconcile another workspace's provider.
  const journal=path.join(process.env.KVALAH_LAB_AUTHORITY_DIR,'resource-ownership.json');
  const previousFence=await fs.readFile(journal);
  assert.ok(JSON.parse(previousFence).owner);
  data=path.join(root,'profile-same-host');
  await fs.mkdir(data);
  await start();
  activeClient=await connect(workspace);
  code(await invoke(),'RESOURCE_DENIED');
  assert.equal(evidence.providerCalls,hold);
  assert.deepEqual(await fs.readFile(journal),previousFence);
  await activeClient.close();activeClient=null;
  await app.stop();app=null;
  evidence.checks.crossProfileRetained=true;
  await fixtureHost('interruption');
  data=path.join(root,'profile-stream-interruption');
  await fs.mkdir(data);
  await start();
  activeClient=await connect(workspace);
  behavior='broken';
  code(await invoke(),'RESOURCE_QUIESCENCE_UNCONFIRMED');
  const interrupted=evidence.providerCalls;
  behavior='normal';
  code(await invoke(),'RESOURCE_QUIESCENCE_UNCONFIRMED');
  assert.equal(evidence.providerCalls,interrupted);
  evidence.checks.incompleteStreamRetainsOwnership=true;

  await activeClient.close();activeClient=null;
  await app.stop();app=null;
  if(useIpc)await crashAcceptance(corpus);
  if(useIpc && process.platform==='win32')await unavailableRecovery();
  await policyGaps();
  await fixtureHost('offload-only');
  data=path.join(root,'profile-offload-only');
  await fs.mkdir(data);
  await start({fixture:false});
  activeClient=await connect(workspace);
  const ordinary=await invoke();
  if(ordinary.isError)code(ordinary,'RESOURCE_DENIED');
  else ok(ordinary);
  const source={win32:'windows_host_ram',darwin:'apple_unified_memory'}[process.platform]??'platform_unavailable';
  assert.ok(app.log().includes('"source":"'+source+'"'), 'Clean Offload profile did not reach the native sensor path');
  evidence.checks.cleanProfileHostAdmission={source,admitted:!ordinary.isError};
  assert.equal(evidence.providerError,undefined);
  evidence.status='PASS';
}catch(error){
  evidence.failure=error.message;
  evidence.failureStages=stageLog();
  throw error;
}finally{
  await activeClient?.close();
  await otherClient?.close();
  await app?.stop();
  provider.closeAllConnections();
  await new Promise(resolve=>provider.close(resolve));
  evidence.desktopSha256=createHash('sha256').update(await fs.readFile(desktop)).digest('hex');
  evidence.mcpSha256=createHash('sha256').update(await fs.readFile(mcp)).digest('hex');
  await fs.writeFile(report,JSON.stringify(evidence,null,2)+'\n');
  const resolved=await fs.realpath(root);
  assert.equal(path.dirname(resolved),systemTemp);
  assert(path.basename(resolved).startsWith('kvalah-native-delegation-'));
  await fs.rm(resolved,{recursive:true,force:true,maxRetries:5});
}
console.log(JSON.stringify({status:evidence.status,checks:evidence.checks,providerCalls:evidence.providerCalls}));
