import assert from 'node:assert/strict';
import {execFileSync,spawn,spawnSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs/promises';
import {createReadStream} from 'node:fs';
import net from 'node:net';
import {createServer,request} from 'node:http';
import os from 'node:os';
import path from 'node:path';
import {setTimeout as sleep} from 'node:timers/promises';
import {Client} from '../../../offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/index.js';
import {StdioClientTransport} from '../../../offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/stdio.js';
import {createOffload} from '../../../offload/compute/offload.mjs';
import {createFileReader} from '../../../offload/compute/files.mjs';
import {openaiProvider} from '../../../offload/compute/providers-lite.mjs';
import {createPolicy} from '../../../offload/compute/policy.mjs';
import {heuristicTokens} from '../../../offload/compute/tokens.mjs';
import {startNative} from '../rust07completion/http-client.mjs';
import {acquireLocalOwnership} from '../../desktop/ownership.mjs';
import {judgeAttempt,judgeSeries,materializeCorpus} from './pr11-quality.mjs';
import {traceLine,waitForProductAdmission} from './pr11-physical-support.mjs';

import {checkDeviceList,inspectPlacement,placementArgs,queryFields,selectCuda} from './pr11-gpu-selection.mjs';

const [desktop,mcp,engine,weights,report]=process.argv.slice(2).map(arg=>path.resolve(arg));
assert.ok(desktop&&mcp&&engine&&weights&&report);
async function sha(file){
  const hash=createHash('sha256');
  for await(const bytes of createReadStream(file))hash.update(bytes);
  return hash.digest('hex');
}
// Child-only measurements. Never sample or attribute unrelated servers.
function observeProcess(child) {
  assert.ok(Number.isSafeInteger(child.pid)&&child.pid>0);
  const win=process.platform==='win32';
  const command=win?'powershell.exe':'/bin/sh';
  const args=win?['-NoProfile','-NonInteractive','-Command',
    '$p=Get-Process -Id '+child.pid+' -ErrorAction Stop; while(-not $p.HasExited){'+
    '$p.Refresh(); Write-Output ("{0} {1}" -f $p.PeakWorkingSet64,([long]$p.TotalProcessorTime.TotalMilliseconds));'+
    'Start-Sleep -Milliseconds 500}']:['-c',
    'while /bin/ps -p '+child.pid+' -o rss=,time= 2>/dev/null; do /bin/sleep 1; done'];
  const sampler=spawn(command,args,{windowsHide:true,stdio:['ignore','pipe','ignore']});
  sampler.on('error',()=>{});
  const stopped=once(sampler,'close').catch(()=>{});
  const sample={pid:child.pid,samples:0,peakBytes:0,observedCpuMs:0,source:win?'PeakWorkingSet64':'sampled rss'};
  let partial='';
  sampler.stdout.setEncoding('utf8').on('data',data=>{
    const lines=(partial+data).split(/\r?\n/);
    partial=lines.pop();
    for(const line of lines){
      const [rss,time]=line.trim().split(/\s+/);
      const ms=win?Number(time):time?.split(':').reduce((a,b)=>a*60+Number(b),0)*1000;
      if(!(Number(rss)>0&&Number.isFinite(ms)))continue;
      sample.peakBytes=Math.max(sample.peakBytes,Number(rss)*(win?1:1024));
      sample.observedCpuMs=Math.max(sample.observedCpuMs,Math.round(ms));
      sample.samples++;
    }
  });
  return async()=>{
    if(sampler.exitCode===null)sampler.kill();
    await stopped;
    if(sample.samples){record.processPeakRss=sample.peakBytes;record.providerProcess=sample;}
  };
}
let finishObservation;
const comparison=process.env.KVALAH_OFFLOAD_COMPARISON==='1';
const series=process.env.KVALAH_OFFLOAD_QA_CORPUS;
const qaModel=process.env.KVALAH_OFFLOAD_QA_MODEL??'0.5B';
const pins=new Map([
  ['0.5B',['74a4da8c9fdbcd15bd1f6d01d621410d31c6fc00986f5eb687824e7b93d7a9db']],
  ['1.5B',['6a1a2eb6d15622bf3c96857206351ba97e1af16c30d7a74ee38970e434e9407e']],
  ['3B',['626b4a6678b86442240e33df819e00132d3ba7dddfe1cdc4fbb18e0a9615c62d']],
  ['7B',['dfce12e3862a5283ccfb88221b48480e58745165de856439950d0f22590580db',
    '539cf93f78e887edea1c04e2d7d8cdaca9d01dae9c9025bcb8accbe29df3d72a']],
]);
assert.ok(pins.has(qaModel),'Unknown model. No implicit benchmark fallback.');
const gpu=process.env.KVALAH_OFFLOAD_QA_DEVICE;
if(gpu)assert.ok(comparison&&((gpu==='CUDA0'&&process.platform==='win32')||
  (gpu==='MTL0'&&process.platform==='darwin')));
async function validateWeights(){
  const expected=pins.get(qaModel);
  if(expected.length>1)assert.ok(weights.endsWith('-00001-of-00002.gguf'));
  const verified=[];
  for(const [index,digest] of expected.entries()){
    const file=index===0?weights:weights.replace('-00001-of-00002.gguf','-00002-of-00002.gguf');
    const actual=await sha(file);
    assert.equal(actual,digest,'The official model digest differs');
    verified.push({part:index+1,sha256:actual,bytes:(await fs.stat(file)).size});
  }
  return verified;
}
function readCuda(){
  const data=execFileSync('nvidia-smi',['--query-gpu='+queryFields,'--format=csv,noheader,nounits'],
    {encoding:'utf8',timeout:3000,windowsHide:true});
  return selectCuda(data,process.env.KVALAH_QA_CUDA_UUID);
}
function blocked(reason){
  record.status='BLOCKED';
  throw Error(reason);
}
function hostMemory(){
  if(process.platform!=='darwin')return {source:'os.freemem',availableBytes:os.freemem()};
  const pressure=()=>Number(execFileSync('/usr/sbin/sysctl',['-n','kern.memorystatus_vm_pressure_level'],{encoding:'utf8',timeout:2000}).trim());
  const before=pressure();
  const vm=execFileSync('/usr/bin/vm_stat',[],{encoding:'utf8',timeout:2000});
  const after=pressure();
  const page=Number(vm.match(/page size of (\d+) bytes/)?.[1]);
  const pages=label=>Number(vm.match(new RegExp('^'+label+':\\s+(\\d+)\\.', 'm'))?.[1]);
  const free=pages('Pages free');
  const filePages=pages('File-backed pages');
  const speculative=pages('Pages speculative');
  assert.ok([4096,16384].includes(page)&&[free,filePages,speculative].every(Number.isSafeInteger));
  assert.ok([before,after].every(value=>[1,2,4].includes(value)));
  // As in kvalah_platform::unified_memory, reclaimable file-backed pages
  // count only when both pressure readings are normal. Free already includes speculative.
  const normal=before===1&&after===1;
  return {source:'mach-vm-stat',before,after,normal,availableBytes:page*(free+(normal?Math.max(0,filePages-speculative):0))};
}
const claims=['claims-dev','claims'].includes(series);
const semantic=claims||['selection-dev','selection'].includes(series);
const studyPath=claims?'./claim-study.mjs':'./pr11-semantic.mjs';
const experiment=semantic ? await import(studyPath):null;
const selection=semantic ? experiment.semanticCases(series.endsWith('-dev')):null;
const records=series==='records';
const cold=process.env.KVALAH_OFFLOAD_COLD_CUDA==='1';
if(cold)assert.ok(comparison && gpu==='CUDA0');
if(records||selection)assert.ok(comparison);
const corpusFile=new URL('./pr11-corpus.json',import.meta.url);
const challenge=series==='holdout' ? (await import('./pr11-holdout.mjs')).holdout() : null;
const challengeSha=challenge && createHash('sha256').update(JSON.stringify(challenge)).digest('hex');
const corpus=challenge ? materializeCorpus(challenge)
  :selection??((series==='1'||records)?materializeCorpus(JSON.parse(await fs.readFile(corpusFile,'utf8'))):null);
const modes=selection?['extract','rust','evidence','safe']:records?['extract','safe']:comparison?['rust','node','extract','evidence','safe']:['rust','node'];
if (comparison) assert.ok(corpus && process.env.KVALAH_OFFLOAD_TEST_IPC==='1');
const memory=hostMemory();
const free=memory.availableBytes;
const record={
  status:'FAIL',startedAt:new Date().toISOString(),cpu:os.cpus()[0]?.model,totalRam:os.totalmem(),source:process.env.KVALAH_TEST_SHA??null,platform:process.platform,arch:process.arch,
  kind:'physical llama.cpp with a synthetic information extraction corpus',
  modelId:'Qwen2.5-'+qaModel+'-Instruct', quantization:'Q4_K_M',
  requestedPlacement:gpu??'CPU',placement:gpu?'unproven':'CPU',comparison,modes,
  cloudTelemetry:'NOT_MEASURED',energy:'NOT_MEASURED',processPeakRss:'NOT_MEASURED',
  memoryBeforeBytes:free,hostMemoryBefore:memory,attempts:[],
  baseline:'Unmodified Node Offload with the same local model, task, corpus and configured budget.',
};
const temp=await fs.realpath(os.tmpdir());
const root=await fs.mkdtemp(path.join(temp,'kvalah-physical-delegation-'));
const ws=path.join(root,'workspace');
const data=path.join(root,'data');
const alias='offload-qwen-lab';
const context=4096;
const output=192;
const shared=process.env.KVALAH_OFFLOAD_TEST_IPC==='1';
record.transport=shared?'native-ipc':'native-http';
const repeats=Number(process.env.KVALAH_OFFLOAD_QA_REPEATS??'1');
if(corpus){
  assert.equal(repeats,1);
  record.protocol={id:corpus.id,corpusSha256:selection?createHash("sha256").update(JSON.stringify(selection)).digest("hex"):challengeSha??await sha(corpusFile),
    judgeSha256:await sha(new URL(semantic?studyPath:'./pr11-quality.mjs',import.meta.url)),
    harnessSha256:await sha(new URL(import.meta.url)),minimumOverall:corpus.minimumOverall,
    minimumPerStrategy:corpus.minimumPerStrategy,context,outputTokens:output,pairOrdering:'alternate-by-manifest-index'};
}
assert.ok(Number.isInteger(repeats)&&repeats>=1&&repeats<=5);
let child, childExit, app, client, ready, proxy, active, loading;
let engineLog='';

async function port(){
  const listener=net.createServer();
  listener.listen(0,'127.0.0.1');
  await once(listener,'listening');
  const port=listener.address().port;
  await new Promise(resolve=>listener.close(resolve));
  return port;
}

async function observeProvider(endpoint){
  const paths=new Set(['/v1/models','/props','/apply-template','/tokenize','/v1/chat/completions']);
  const limit=256*1024;
  proxy=createServer(async (incoming,outgoing)=>{
    if(!paths.has(incoming.url)){
      outgoing.writeHead(404).end();
      return;
    }
    const body=[];
    let size=0;
    try{
      for await(const block of incoming){
        size+=block.length;
        if(size>limit){
          outgoing.writeHead(413).end();
          return;
        }
        body.push(block);
      }
    }catch{
      outgoing.destroy();
      return;
    }
    const bytes=Buffer.concat(body);
    const destination=new URL(incoming.url,endpoint);
    const requestAt=performance.now();
    const upstream=request(destination,{method:incoming.method,headers:{
      ...(incoming.headers['content-type']?{'content-type':incoming.headers['content-type']} : {}),
      'content-length':size,
    }},response=>{
      const trace=active;
      const recorded=[];
      let recordedLength=0;
      const observe=trace&&incoming.url==='/v1/chat/completions';
      let firstContentAt=null;
      let providerTimings;
      if(observe){
        response.on('data',block=>{
          if(firstContentAt===null && /"content"\s*:\s*"[^"]/.test(block.toString('utf8')))firstContentAt=performance.now();
          if(recordedLength+block.length<=limit)recorded.push(block);
          recordedLength+=block.length;
        });
        response.on('end',()=>{
          const sent=JSON.parse(bytes.toString('utf8'));
          const content=[];
          let reason=null, completionTokens=null, promptTokens=null, cachedTokens=null;
          const wire=Buffer.concat(recorded).toString('utf8');
          for(const line of wire.split('\n')){
            if(!line.startsWith('data:')||line.slice(5).trim()==='[DONE]')continue;
            try{
              const chunk=JSON.parse(line.slice(5));
              providerTimings=chunk.timings??providerTimings;
              const choice=chunk.choices?.[0];
              if(choice?.delta?.content)content.push(choice.delta.content);
              reason=choice?.finish_reason??reason;
              completionTokens=chunk.usage?.completion_tokens??completionTokens;
              promptTokens=chunk.usage?.prompt_tokens??promptTokens;
              cachedTokens=chunk.usage?.prompt_tokens_details?.cached_tokens??cachedTokens;
            }catch{ /* The original stream is forwarded unmodified. */ }
          }
          let json=null;
          const generated=content.join('');
          try{json=JSON.parse(generated);}catch{ /* Map calls can return free text. */ }
          let stage;
          try {stage=JSON.parse(sent.messages.at(-1).content).phase;} catch {stage='unknown';}
          trace.push({status:response.statusCode,stage,requestBodyBytes:bytes.length,responseBodyBytes:recordedLength,
            requestMs:performance.now()-requestAt,ttftMs:firstContentAt===null?null:firstContentAt-requestAt,
            providerTimings,maxTokens:sent.max_tokens,responseFormat:sent.response_format?.type??null,
            finishReason:reason,promptTokens,completionTokens,cachedTokens,temperature:sent.temperature??null,
            seed:sent.seed??null,model:sent.model??null,jsonValid:json!==null,output:generated,
            wireTruncated:recordedLength>limit});
        });
      }
      outgoing.writeHead(response.statusCode,{'content-type':response.headers['content-type']??'application/octet-stream'});
      response.pipe(outgoing);
    });
    outgoing.on('close',()=>upstream.destroy());
    upstream.on('error',()=>{if(!outgoing.headersSent)outgoing.writeHead(502);outgoing.end();});
    upstream.end(bytes);
  });
  proxy.listen(0,'127.0.0.1');
  await once(proxy,'listening');
  return 'http://127.0.0.1:'+proxy.address().port;
}
const originalCases=[
  {id:'short',strategy:'direct',path:'short.txt',fact:'violet',expected:'Record K-17 points to the colour violet.',padding:3,
    instruction:'Which colour is associated with record K-17? Provide one finding quoting an intact source line with its path.'},
  {id:'focused',strategy:'retrieve',path:'focused.txt',fact:'copper',expected:'Inventory item F-21 is made of copper.',padding:48,
    query:'F-21 inventory item material',instruction:'Identify the material of item F-21 and cite one exact source line.'},
  {id:'ordered-log',strategy:'map-reduce',path:'events.txt',fact:'accepted',incorrect:'pending',expected:'Batch Z-73 finished with status accepted.',padding:55,
    instruction:'Report the final status of batch Z-73. Include a finding with the exact source line and its path.'},
];

const cases=corpus?.cases??originalCases;

function judgeOriginal(test,value){
  const findings=value.findings??[];
  const citation=findings.find(item=>item.quoteVerified&&item.path===test.path&&item.quote.trim()===test.expected);
  const quote=Boolean(citation&&citation.line===test.padding+1);
  const fact=value.summary.toLowerCase().includes(test.fact)||findings.some(item=>item.text.toLowerCase().includes(test.fact));
  const contradictory=Boolean(test.incorrect&&value.summary.toLowerCase().includes(test.incorrect));
  return {fact,quote,contradictory,citationLine:citation?.line??null,passed:fact&&quote&&!contradictory};
}

async function invoke(which, test, oracle, perf, trial) {
  const sources=test.files??[{path:test.path,text:await fs.readFile(path.join(ws,test.path),'utf8')}];
  const input={kind:test.kind??(test.id==='ordered-log'?'logs':'review'),instruction:test.instruction,
    paths:sources.map(source=>source.path),strategy:test.strategy,...(test.query?{query:test.query}:{}),
    ...(test.tailBytes?{tailBytes:test.tailBytes}:{})};
  const native=which!=='node';
  if(native && which!=='rust')input.grounding=which;
  const text=sources.map(source=>source.text).join('');
  const start=performance.now();
  const samples=[];
  active=[];
  perf.current=samples;
  const attempt={case:test.id,implementation:which,order:record.attempts.length+1,
    sourceSha:createHash('sha256').update(text).digest('hex'),sourceBytes:Buffer.byteLength(text),
    configuredContext:context,configuredOutputTokens:output,trial,strategy:test.strategy,
    sources:sources.map(({path,text})=>({path,sha256:createHash('sha256').update(text).digest('hex'),
      bytes:Buffer.byteLength(text)})),...(test.expected?{expected:test.expected}:{})};
  try{
    const result=native
      ? await client.callTool({name:'kvalah_delegate',arguments:input},undefined,{timeout:120000})
      : await oracle.delegate(input);
    if(result.isError)throw Object.assign(Error('Native tool rejection'),{code:result.structuredContent?.error?.code});
    const value=native?result.structuredContent:result;
    assert.ok(value?.summary);
    const onWire=JSON.stringify(native?result:value);
    const gradeStarted=performance.now();
    const resultChecks=selection?experiment.judgeSelection(test,value):corpus?judgeAttempt(test,value):judgeOriginal(test,value);
    if(comparison && !selection){
      const abstained=value.code==='LOCAL_DELEGATION_UNVERIFIED'||value.level===3;
      const literal=test.expected.outcome==='answer'
        ? value.summary.trim()===test.expected.quote && value.findings?.length===1
        : value.checks?.outputAssessment==='bounded-field-search' && value.coverage?.searchComplete===true;
      const accepted=!abstained && resultChecks.passed && literal;
      attempt.secondary={abstained,accepted,literal,unsafe:!abstained&&(
        resultChecks.fabricatedCitations>0 || (['safe','extract'].includes(which)&&!accepted))};
      if(abstained)assert.equal(resultChecks.passed,false,'A handoff may never count as a solution');
    }
    attempt.judgeMs=performance.now()-gradeStarted;
    Object.assign(attempt,{status:'completed',...resultChecks,wallMs:Math.round((performance.now()-start)*100)/100,
      coverage:value.coverage?.sourceCoverage,tokens:value.localTokens,
      providerTimings:native?value.providerCalls:samples,
      estimated:{rawSourceInput:heuristicTokens(text),mcpArguments:heuristicTokens(JSON.stringify(input)),
        toolResponse:heuristicTokens(onWire)},response:value});
  }catch(error){
    Object.assign(attempt,{status:'failed',code:error.code??error.name,wallMs:Math.round((performance.now()-start)*100)/100});
  }finally{
    attempt.wire=active;
    active=null;
    record.attempts.push(attempt);
    await fs.writeFile(report,JSON.stringify(record,null,2)+'\n');
  }
}

try{
  if(memory.normal===false||free < 2.5*1024**3){
    record.status='BLOCKED';
    record.blocker='The model lab requires normal memory pressure and at least 2.5 GiB of available memory.';
  }else{
    record.modelParts=await validateWeights();
    const modelSize=record.modelParts.reduce((t,v)=>t+v.bytes,0);
    record.preflight={modelSize,requiredBytes:modelSize+2*1024**3+(gpu?2048:768)*1024**2};
    if(free<record.preflight.requiredBytes){
      record.status='BLOCKED';
      throw Error('Insufficient memory for the model plus KV, provider and system reserve');
    }
    if(record.modelParts.length===1)record.modelSha256=record.modelParts[0].sha256;
    record.engineSha256=await sha(engine);
    record.desktopSha256=await sha(desktop);
    record.mcpSha256=await sha(mcp);
    await Promise.all([fs.mkdir(ws),fs.mkdir(data)]);
    for(const test of cases){
      const line='Routine telemetry with no status change. An unrelated record remains pending.\n';
      const sources=test.files??[{path:test.path,text:line.repeat(test.padding)+test.expected+'\n'}];
      for(const source of sources){
        const destination=path.join(ws,source.path);
        await fs.mkdir(path.dirname(destination),{recursive:true});
        await fs.writeFile(destination,source.text,{flag:'wx'});
      }
    }
    const endpoint='http://127.0.0.1:'+await port();
    const providerEndpoint=await observeProvider(endpoint);
    await fs.writeFile(path.join(data,'settings.json'),JSON.stringify({
      provider:'openai',baseUrl:providerEndpoint+'/v1',model:alias,context,
    }));
    app=await startNative(desktop,{data,onReady:value=>ready=value,env:{
      KVALAH_NATIVE_OFFLOAD:'1',KVALAH_NATIVE_OFFLOAD_IPC:shared?'1':'0',KVALAH_NATIVE_COMPUTE_FIXTURE:'0',KVALAH_OFFLOAD_CONTEXT_TOKENS:String(context),
      KVALAH_OFFLOAD_MAX_TOKENS:String(output),KVALAH_SECRET_DENY:'',KVALAH_ADMISSION_TRACE:'1',
    }});
    const env={...process.env,KVALAH_DESKTOP_BACKEND:'rust-lab',KVALAH_TEST_ROOT:root,
      KVALAH_RUST_DESKTOP_BINARY:desktop};
    let childEnv={...process.env,CUDA_VISIBLE_DEVICES:'-1'};
    const providerLog=path.join(root,'model-placement.log');
    if(comparison){
      record.admissionPoll=[];
      if(!await waitForProductAdmission(app,ready,record.admissionPoll)){
        blocked('Product admission refused before loading: '+JSON.stringify(record.admissionPoll.at(-1)));
      }
      const now=hostMemory();
      if(now.normal===false||now.availableBytes<record.preflight.requiredBytes)blocked('Insufficient memory at load time');
      loading=await acquireLocalOwnership('model_loading',{signal:AbortSignal.timeout(8000),env});
      record.loadingGeneration=loading.generation;
      if(gpu==='CUDA0'){
        const selected=readCuda();
        record.beforeCuda=selected;
        record.requiredVramMiB=Math.ceil(modelSize/1024**2)+2048;
        if(selected.freeVramMiB<record.requiredVramMiB||selected.temperatureC>=80||selected.utilPct>30)
          blocked('Insufficient device headroom before placement');
        childEnv={...process.env,CUDA_VISIBLE_DEVICES:selected.uuid};
        const enumerateAt=performance.now();
        const listing=execFileSync(engine,['--list-devices'],{env:childEnv,encoding:'utf8',
          windowsHide:true,timeout:8000,stdio:['ignore','pipe','pipe']});
        record.enumerationProcessMs=performance.now()-enumerateAt;
        record.deviceMapping=checkDeviceList(listing,selected);
      }
    }
    // A synchronous version query during spawn used to delay the spawn event
    // and the start of the health budget. Keep it outside the measured launch.
    const versionStart=performance.now();
    const version=spawnSync(engine,['--version'],{env:childEnv,encoding:'utf8',timeout:5000});
    assert.equal(version.status,0,'Could not identify the pinned engine');
    record.engineVersion=(version.stdout+version.stderr).trim();
    if(comparison)assert.match(record.engineVersion,/\b12651\b/);
    record.nodeVersion=process.version;
    record.versionProbeMs=performance.now()-versionStart;
    if(gpu==='CUDA0')record.startupTrace={freshDriverCache:cold,events:[],samples:[],budgetMs:25000,
      clock:'spawn initiation to received health response',driverInitMs:null,runtimeInitMs:null,jitMs:null};
    if(cold) {
      childEnv.CUDA_CACHE_PATH=path.join(root,'cuda-cache');
      await fs.mkdir(childEnv.CUDA_CACHE_PATH);
      assert.equal((await fs.readdir(childEnv.CUDA_CACHE_PATH)).length,0);

    }
    const providerStart=performance.now();
    child=spawn(engine,['-m',weights,'--host','127.0.0.1','--port',new URL(endpoint).port,
      '-c',String(context),'-ngl',gpu?'99':'0','-np','1','-t','2','--alias',alias,'--jinja',
      ...(gpu?['--offline',...placementArgs(gpu,providerLog)]:[])],
      {env:childEnv,windowsHide:true,stdio:['ignore','pipe','pipe']});
    childExit=once(child,'exit');
    if(comparison)finishObservation=observeProcess(child);
    childExit.catch(()=>{});
    const retain=chunk=>{
      engineLog=(engineLog+chunk).slice(-12000);
      if(!record.startupTrace||record.providerStartup?.healthy)return;
      for(const [phase,pattern] of Object.entries({
        cuda:/ggml_cuda_init:|CUDA devices/i,model:/loading model|llama_model_loader/i,
        weights:/loading model tensors|load_tensors:/i,placement:/offloaded \d+\/\d+ layers/i,
        kv:/kv buffer size|kv_cache_init/i,graph:/graph nodes|compute buffer size/i,
        warmup:/warming up|warmup run/i,ready:/model loaded|server is listening/i,
      })) if(pattern.test(engineLog)&&!record.startupTrace.events.some(e=>e.phase===phase))
        record.startupTrace.events.push({phase,atMs:Math.round(performance.now()-providerStart)});
    };
    if(record.startupTrace)child.once('spawn',()=>record.startupTrace.spawnMs=performance.now()-providerStart);
    child.stderr.on('data',retain);
    child.stdout.on('data',retain);
    const deadline=providerStart+25000;
    if(record.startupTrace)record.startupTrace.readinessStartMs=performance.now()-providerStart;
    let healthy=false;
    while(performance.now()<deadline&&child.exitCode===null){
      healthy=await fetch(endpoint+'/health',{signal:AbortSignal.timeout(1000)}).then(r=>r.ok,()=>false);
      const received=performance.now();
      if(record.startupTrace)record.startupTrace.samples.push({atMs:Math.round(received-providerStart),healthy});
      if(received>deadline){
        if(healthy&&record.startupTrace)record.startupTrace.lateHealthMs=received-providerStart;
        healthy=false;
        break;
      }
      if(healthy)break;
      await sleep(150);
    }
    record.providerStartup={healthy,elapsedMs:Math.round(performance.now()-providerStart)};
    // A diagnostic observation after the gate may explain a timeout. It
    // cannot make the original run pass or allow generation after a failure.
    if(cold && !healthy && !record.startupTrace.lateHealthMs){
      const limit=performance.now()+15000;
      while(performance.now()<limit&&child.exitCode===null) {
        if(await fetch(endpoint+'/health',{signal:AbortSignal.timeout(800)}).then(r=>r.ok,()=>false)){
          record.startupTrace.lateHealthMs=performance.now()-providerStart;
          break;
        }
        await sleep(200);
      }
    }
    assert.ok(healthy,'Pinned server did not become healthy');
    if(gpu){
      const lines=(await fs.readFile(providerLog,'utf8')).split(/\r?\n/);
      record.placementEvidence=lines.filter(line=>/offloaded \d+\/\d+ layers to GPU|(?:CUDA|MTL)0(?:_Mapped)?\s+model buffer size/i.test(line)).slice(-12);
      const placement=inspectPlacement(record.placementEvidence.join('\n'),gpu);
      assert.ok(placement,'Missing resident device allocation');
      assert.equal(placement.layers,placement.totalLayers,'Partial offload is a different benchmark');
      record.placement=gpu;
      record.layers=placement;
      if(gpu==='CUDA0')record.residentCuda=readCuda();
    }
    if(loading){await loading.release();loading=null;}
    if(corpus&&shared){
      record.residentAdmissionPoll=[];
      const admitted=await waitForProductAdmission(app,ready,record.residentAdmissionPoll,comparison?0:360000);
      if(!admitted){
        record.status='BLOCKED';
        throw Error('No admission under the unchanged host policy: '+ JSON.stringify(record.residentAdmissionPoll.at(-1)));
      }
    }
    client=new Client({name:'physical-offload-lab',version:'1.0.0'});
    await client.connect(new StdioClientTransport({command:mcp,args:['--workspace',ws],
      env:{PATH:'',KVALAH_NATIVE_OFFLOAD:'1',KVALAH_OFFLOAD_ENDPOINT:ready.origin,
        KVALAH_OFFLOAD_TOKEN:ready.token,KVALAH_OFFLOAD_REQUEST_TIMEOUT_MS:'115000',KVALAH_SECRET_DENY:'',
        ...shared?{KVALAH_NATIVE_OFFLOAD_IPC:'1',KVALAH_OFFLOAD_IPC_ENDPOINT:ready.offloadIpc.endpoint,
          KVALAH_OFFLOAD_IPC_TOKEN:ready.offloadIpc.workspaceToken}:{},
      },
      stderr:'pipe'}));
    const upstream=openaiProvider(providerEndpoint+'/v1','',{localOnly:true});
    const provider={...upstream,async *chat(request){
      const lease=await acquireLocalOwnership('offload',{signal:request.signal,env});
      let terminal=false;
      try{
        for await(const event of upstream.chat(request)){
          if(event.type==='done')terminal=true;
          yield event;
        }
      }finally{
        if(terminal)await lease.release();
        else await lease.quarantine();
      }
    }};
    const perf={current:[],observe(_node,stats){this.current.push(stats);}};
    const oracle=createOffload({provider,model:alias,ctxTokens:context,maxTokens:output,
      readFiles:createFileReader({root:ws}),policy:createPolicy({mode:'block'}),perf,temperature:0,
      scheduler:{async run(call){return {value:await call(provider,alias,{id:'physical-cpu'})};}}});
    if(claims){
      record.baselines=[];
      for (const test of cases)record.baselines.push(await experiment.astRank(client,test));
    }
    const sampleStart=performance.now();
    const usageStart=process.cpuUsage();
    for(let trial=1;trial<=repeats;trial++){
      for(const [index,test] of cases.entries()){
        const pair=(index+trial)%2===1?['rust','node']:['node','rust'];
        if(gpu==='CUDA0'){
          const sample=readCuda();
          (record.cudaSamples??=[]).push(sample);
          if(sample.temperatureC>=80||sample.pci!==record.beforeCuda.pci)blocked('Device mapping or temperature changed');
        }
        const order=semantic||records ? (index%2?[...modes].reverse():modes):[...pair,...modes.slice(2)];
        for(const which of order){
          await invoke(which,test,oracle,perf,trial);
          if(['RESOURCE_DENIED','RESOURCE_QUIESCENCE_UNCONFIRMED','LOCAL_MODEL_INTERRUPTED'].includes(record.attempts.at(-1).code)){
            record.status='BLOCKED';
            throw Error('Hardware admission or provider completion proof lost during the series');
          }
        }
      }
    }
    record.harnessCpuUs=process.cpuUsage(usageStart);
    record.seriesMs=performance.now()-sampleStart;
    record.quality={rust:record.attempts.filter(a=>a.implementation==='rust'&&a.passed).length,
      node:record.attempts.filter(a=>a.implementation==='node'&&a.passed).length,
      expected:cases.length*repeats};
    if(semantic){
      record.study={complete:record.attempts.length===cases.length*modes.length &&
        record.attempts.every(a=>a.status==='completed'),lexical:cases.filter(t=>t.expected.target===t.expected.lexical).length,
        hits:Object.fromEntries(modes.map(m=>[m,record.attempts.filter(a=>a.implementation===m&&a.passed).length]))};
      record.status=record.study.complete?'COMPLETED':'PARTIAL';
    }else{
    if(corpus)record.independentQuality=Object.fromEntries(modes.map(which=>[which,judgeSeries(corpus,record.attempts,which)]));
    if(comparison){
      for(const mode of modes){
        const completed=record.attempts.filter(a=>a.implementation===mode && a.status==='completed');
        const abstained=completed.filter(a=>a.secondary.abstained).length;
        const correct=completed.filter(a=>a.secondary.accepted).length;
        const accepted=completed.length-abstained;
        record.independentQuality[mode].secondary={correct,incorrectOrUnproven:accepted-correct,abstained,
          errors:cases.length-completed.length,unsafe:completed.filter(a=>a.secondary.unsafe).length,
          precision:accepted?correct/accepted:null,safelyDelegated:correct/cases.length};
      }
    }
    const passed=comparison ? record.independentQuality.safe.thresholdPassed &&
      record.independentQuality.safe.secondary.unsafe===0 &&
      record.independentQuality.safe.secondary.correct>=corpus.minimumOverall
      :corpus?record.independentQuality.rust.thresholdPassed:record.quality.rust===record.quality.expected;
    record.status=passed?'PASS':record.attempts.some(a=>a.implementation==='rust'&&a.status==='completed')
      ?'PARTIAL':'BLOCKED';
    }
  }
}catch(error){
  record.blocker=error.message;
}finally{
  await client?.close().catch(()=>{});
  if(app){
    record.admission=app.log().split('\n').flatMap(traceLine);
  }
  await app?.stop().catch(error=>{record.desktopShutdownError=error.name;});
  if(proxy){
    proxy.closeAllConnections();
    await new Promise(resolve=>proxy.close(resolve));
  }
  if(child&&child.exitCode===null){
    child.kill();
    await childExit.catch(()=>{});
  }
  if(loading)await loading.release();
  await finishObservation?.();
  if(record.startupTrace?.freshDriverCache){
    const dir=path.join(root,'cuda-cache');
    const files=await fs.readdir(dir,{recursive:true,withFileTypes:true});
    record.startupTrace.cacheFiles=files.filter(x=>x.isFile()).length;
    record.startupTrace.cacheBytes=(await Promise.all(files.filter(x=>x.isFile())
      .map(async x=>(await fs.stat(path.join(x.parentPath,x.name))).size))).reduce((a,b)=>a+b,0);
  }
  record.engineLog=engineLog.replaceAll(root,'[test-profile]').replaceAll(weights,'[model-file]')
    .replaceAll(path.dirname(weights),'[model-directory]');
  if(record.cudaSamples?.length){
    record.peakDeviceUsedMiB=Math.max(...record.cudaSamples.map(s=>s.totalVramMiB-s.freeVramMiB));
    record.gpuSampling='whole device at case boundaries, not process attribution';
  }
  record.finishedAt=new Date().toISOString();
  await fs.writeFile(report,JSON.stringify(record,null,2)+'\n');
  const resolved=await fs.realpath(root);
  assert.equal(path.dirname(resolved),temp);
  assert(path.basename(resolved).startsWith('kvalah-physical-delegation-'));
  await fs.rm(resolved,{recursive:true,force:true,maxRetries:5});
}
console.log(JSON.stringify({status:record.status,quality:record.quality??null,blocker:record.blocker??null,
  denials:record.admission?.filter(event=>event.event==='offload_authority'),
  attempts:record.attempts.map(({case:id,implementation,status,code,wallMs,fact,quote,tokens})=>
    ({id,implementation,status,code,wallMs,fact,quote,tokens}))}));
if(record.status!=='PASS'&&!(semantic&&record.status==='COMPLETED'))process.exitCode=1;
