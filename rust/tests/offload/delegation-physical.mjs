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

const [desktop,mcp,engine,weights,report]=process.argv.slice(2).map(arg=>path.resolve(arg));
assert.ok(desktop&&mcp&&engine&&weights&&report);
async function sha(file){
  const hash=createHash('sha256');
  for await(const bytes of createReadStream(file))hash.update(bytes);
  return hash.digest('hex');
}
const modelSha='74a4da8c9fdbcd15bd1f6d01d621410d31c6fc00986f5eb687824e7b93d7a9db';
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
const corpusFile=new URL('./pr11-corpus.json',import.meta.url);
const preregistered=process.env.KVALAH_OFFLOAD_QA_CORPUS==='1';
const corpus=preregistered?materializeCorpus(JSON.parse(await fs.readFile(corpusFile,'utf8'))):null;
const memory=hostMemory();
const free=memory.availableBytes;
const record={
  status:'FAIL',source:process.env.KVALAH_TEST_SHA??null,platform:process.platform,arch:process.arch,
  kind:'physical CPU llama.cpp and Qwen2.5 0.5B with a synthetic information extraction corpus',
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
  record.protocol={id:corpus.id,corpusSha256:await sha(corpusFile),
    judgeSha256:await sha(new URL('./pr11-quality.mjs',import.meta.url)),
    harnessSha256:await sha(new URL(import.meta.url)),minimumOverall:corpus.minimumOverall,
    minimumPerStrategy:corpus.minimumPerStrategy,context,outputTokens:output,pairOrdering:'alternate-by-manifest-index'};
}
assert.ok(Number.isInteger(repeats)&&repeats>=1&&repeats<=5);
let child, childExit, app, client, ready, proxy, active;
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
    const upstream=request(destination,{method:incoming.method,headers:{
      ...(incoming.headers['content-type']?{'content-type':incoming.headers['content-type']} : {}),
      'content-length':size,
    }},response=>{
      const trace=active;
      const recorded=[];
      let recordedLength=0;
      const observe=trace&&incoming.url==='/v1/chat/completions';
      if(observe){
        response.on('data',block=>{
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
          trace.push({status:response.statusCode,maxTokens:sent.max_tokens,responseFormat:sent.response_format?.type??null,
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
    const result=which==='rust'
      ? await client.callTool({name:'kvalah_delegate',arguments:input},undefined,{timeout:120000})
      : await oracle.delegate(input);
    if(result.isError)throw Object.assign(Error('Native tool rejection'),{code:result.structuredContent?.error?.code});
    const value=which==='rust'?result.structuredContent:result;
    assert.ok(value?.summary);
    const onWire=JSON.stringify(which==='rust'?result:value);
    const resultChecks=corpus?judgeAttempt(test,value):judgeOriginal(test,value);
    Object.assign(attempt,{status:'completed',...resultChecks,wallMs:Math.round((performance.now()-start)*100)/100,
      coverage:value.coverage?.sourceCoverage,tokens:value.localTokens,
      providerTimings:which==='rust'?value.providerCalls:samples,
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
    record.blocker='The CPU lab requires normal memory pressure and at least 2.5 GiB of available memory.';
  }else{
    const actualModel=await sha(weights);
    assert.equal(actualModel,modelSha,'The official model digest differs');
    record.modelSha256=actualModel;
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
    child=spawn(engine,['-m',weights,'--host','127.0.0.1','--port',new URL(endpoint).port,
      '-c',String(context),'-ngl','0','-np','1','-t','2','--alias',alias,'--jinja'],
      {env:{...process.env,CUDA_VISIBLE_DEVICES:'-1'},windowsHide:true,stdio:['ignore','pipe','pipe']});
    childExit=once(child,'exit');
    childExit.catch(()=>{});
    const retain=chunk=>{engineLog=(engineLog+chunk).slice(-12000);};
    child.stderr.on('data',retain);
    child.stdout.on('data',retain);
    const version=spawnSync(engine,['--version'],{encoding:'utf8',timeout:5000});
    assert.equal(version.status,0,'Could not identify the pinned engine');
    record.engineVersion=(version.stdout+version.stderr).trim();
    record.nodeVersion=process.version;
    const deadline=performance.now()+25000;
    let healthy=false;
    while(performance.now()<deadline&&child.exitCode===null){
      healthy=await fetch(endpoint+'/health',{signal:AbortSignal.timeout(1000)}).then(r=>r.ok,()=>false);
      if(healthy)break;
      await sleep(150);
    }
    assert.ok(healthy,'Pinned CPU server did not become healthy');
    const providerEndpoint=await observeProvider(endpoint);
    await fs.writeFile(path.join(data,'settings.json'),JSON.stringify({
      provider:'openai',baseUrl:providerEndpoint+'/v1',model:alias,context,
    }));
    app=await startNative(desktop,{data,onReady:value=>ready=value,env:{
      KVALAH_NATIVE_OFFLOAD:'1',KVALAH_NATIVE_OFFLOAD_IPC:shared?'1':'0',KVALAH_NATIVE_COMPUTE_FIXTURE:'0',KVALAH_OFFLOAD_CONTEXT_TOKENS:String(context),
      KVALAH_OFFLOAD_MAX_TOKENS:String(output),KVALAH_SECRET_DENY:'',KVALAH_ADMISSION_TRACE:'1',
    }});
    if(corpus&&shared){
      record.admissionPoll=[];
      const admitted=await waitForProductAdmission(app,ready,record.admissionPoll);
      if(!admitted){
        record.status='BLOCKED';
        throw Error('No admission under the unchanged host policy: '+ JSON.stringify(record.admissionPoll.at(-1)));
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
    const env={...process.env,KVALAH_DESKTOP_BACKEND:'rust-lab',KVALAH_TEST_ROOT:root,
      KVALAH_RUST_DESKTOP_BINARY:desktop};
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
    for(let trial=1;trial<=repeats;trial++){
      for(const [index,test] of cases.entries()){
        for(const which of (index+trial)%2===1?['rust','node']:['node','rust']){
          await invoke(which,test,oracle,perf,trial);
        }
      }
    }
    record.quality={rust:record.attempts.filter(a=>a.implementation==='rust'&&a.passed).length,
      node:record.attempts.filter(a=>a.implementation==='node'&&a.passed).length,
      expected:cases.length*repeats};
    if(corpus)record.independentQuality=Object.fromEntries(['rust','node'].map(which=>[which,judgeSeries(corpus,record.attempts,which)]));
    const passed=corpus?record.independentQuality.rust.thresholdPassed:record.quality.rust===record.quality.expected;
    record.status=passed?'PASS':record.attempts.some(a=>a.implementation==='rust'&&a.status==='completed')
      ?'PARTIAL':'BLOCKED';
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
  record.engineLog=engineLog.replaceAll(root,'[test-profile]').replaceAll(weights,'[model-file]');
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
if(record.status!=='PASS')process.exitCode=1;
