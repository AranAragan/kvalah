import assert from 'node:assert/strict';
import {execFile,spawn} from 'node:child_process';
import {createHash} from 'node:crypto';
import fs from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import {createInterface} from 'node:readline';
import {once} from 'node:events';
import {crc32} from 'node:zlib';
import {promisify} from 'node:util';
import {APP, startApp, tempDir} from '../../../test/helpers.mjs';

const [executable,output]=process.argv.slice(2);
if(!executable||!output)throw Error('Usage: native-http.mjs NATIVE_BINARY RESULT_JSON');
const binary=await fs.realpath(executable);
const root=await tempDir('kvalah-native-http-');
const data=path.join(root,'data');
const workspace=path.join(root,'workspace');
const fixture='Русский 日本語';
const counts={chat:0,openai:0,local:0,cloud:0,cancelled:0};
const openaiRequests=[];
const exec=promisify(execFile);

async function runningProcess(pid){
  assert.ok(Number.isSafeInteger(pid)&&pid>1);
  if(process.platform==='win32'){
    const query=`$items=@(Get-CimInstance Win32_Process -Filter 'ProcessId = ${pid} OR ParentProcessId = ${pid}');$items|Select-Object ProcessId,ParentProcessId,Name|ConvertTo-Json -Compress`;
    const result=await exec('powershell.exe',['-NoProfile','-NonInteractive','-Command',query],{timeout:10000,windowsHide:true});
    return [].concat(JSON.parse(result.stdout)).map(x=>({pid:x.ProcessId,parent:x.ParentProcessId,image:x.Name}));
  }
  const result=await exec('ps',['-axo','pid=,ppid=,comm='],{timeout:10000});
  return result.stdout.split(/\r?\n/).flatMap(line=>{
    const match=/^\s*(\d+)\s+(\d+)\s+(.+)$/.exec(line);
    return match&&(+match[1]===pid||+match[2]===pid)?[{pid:+match[1],parent:+match[2],image:path.basename(match[3])}]:[];
  });
}
function officeFixture(){
  const name=Buffer.from('word/document.xml');
  const xml=Buffer.from('<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>'+fixture+' &amp; DOCX</w:t></w:r></w:p></w:body></w:document>');
  const local=Buffer.alloc(30),central=Buffer.alloc(46),end=Buffer.alloc(22);
  for(const [part,magic,checksum,size,nameLength] of [[local,0x04034b50,14,18,26],[central,0x02014b50,16,20,28]]){
    part.writeUInt32LE(magic,0);part.writeUInt16LE(20,4);
    part.writeUInt32LE(crc32(xml),checksum);part.writeUInt32LE(xml.length,size);part.writeUInt32LE(xml.length,size+4);
    part.writeUInt16LE(name.length,nameLength);
  }
  central.writeUInt16LE(20,6);
  end.writeUInt32LE(0x06054b50,0);end.writeUInt16LE(1,8);end.writeUInt16LE(1,10);
  end.writeUInt32LE(central.length+name.length,12);end.writeUInt32LE(local.length+name.length+xml.length,16);
  return Buffer.concat([local,name,xml,central,name,end]);
}
function pdfFixture(){
  const text='BT /F1 12 Tf 72 700 Td (Evidence PDF) Tj ET';
  const objects=[
    '<< /Type /Catalog /Pages 2 0 R >>',
    '<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
    '<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>',
    '<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>',
    '<< /Length '+text.length+' >>\nstream\n'+text+'\nendstream'
  ];
  let source='%PDF-1.4\n';
  const offsets=objects.map((object,index)=>{
    const start=source.length;
    source+=(index+1)+' 0 obj\n'+object+'\nendobj\n';
    return start;
  });
  const xref=source.length;
  source+='xref\n0 6\n0000000000 65535 f \n'+offsets.map(offset=>String(offset).padStart(10,'0')+' 00000 n \n').join('');
  return Buffer.from(source+'trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n'+xref+'\n%%EOF\n');
}
let interrupt=false;
const provider=http.createServer(async (req,res)=>{
  if(req.url==='/api/show')return res.end('{"capabilities":["tools"]}');
  if(req.url==='/api/tags')return res.end('{"models":[{"name":"fixture:latest","size":100}]}');
  if(req.url==='/api/ps')return res.end('{"models":[]}');
  if(req.url==='/v1/models')return res.end('{"data":[{"id":"fixture-openai"}]}');
  if(req.url==='/v1/chat/completions'||req.url==='/rotated/v1/chat/completions'){
    const input=JSON.parse((await Array.fromAsync(req)).map(x=>x.toString()).join(''));
    if(input.model==='fixture-openai'){
      counts.openai++;
      openaiRequests.push([req.url,req.headers.authorization]);
    }
    else counts.cloud++;
    res.setHeader('Content-Type','text/event-stream');
    const content=input.model==='fixture-openai'?fixture:'cloud fixture';
    return res.end('data: '+JSON.stringify({choices:[{delta:{content}}]})+'\n\ndata: {"choices":[{"finish_reason":"stop"}],"usage":{"prompt_tokens":8,"completion_tokens":3}}\n\ndata: [DONE]\n\n');
  }
  if(req.url!=='/api/chat'){res.statusCode=404;return res.end('{}');}
  const input=JSON.parse((await Array.fromAsync(req)).map(x=>x.toString()).join(''));
  const prompt=input.messages.at(-1).content;
  if(prompt==='local fixture')counts.local++;
  else counts.chat++;
  const token=JSON.stringify({message:{content:fixture},done:false})+'\n';
  res.setHeader('Content-Type','application/x-ndjson');
  if(prompt.includes('cancel before fixture')){
    res.once('close',()=>counts.cancelled++);
    return;
  }
  if(prompt.includes('cancel fixture')){
    res.once('close',()=>counts.cancelled++);
    return res.write(token);
  }
  if(interrupt)return res.end(token.repeat(40));
  res.end(token+JSON.stringify({done:true,eval_count:3,prompt_eval_count:9})+'\n');
});
await fs.mkdir(data);
await fs.mkdir(workspace);
await fs.writeFile(path.join(data,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
await fs.writeFile(path.join(workspace,'fixture.txt'),fixture);
const legacy={id:'fixture-old',title:'Старый чат',messages:[],uploads:[],updated:1,extensions:{retained:true}};
await fs.writeFile(path.join(data,'chats.json'),JSON.stringify([legacy]));
provider.listen(0,'127.0.0.1');
await once(provider,'listening');
const upstream='http://127.0.0.1:'+provider.address().port;

// Each independent cancellation case deliberately quarantines its host.
// Reopens of the same case must keep both the host and its durable fence.
const authorities=new Map();
async function native(profile=data){
  if(!authorities.has(profile)){
    const host=await fs.mkdtemp(path.join(root,'authority-'));
    await fs.writeFile(path.join(host,'.kvalah-authority-lab'),'kvalah-host-lab/1',{flag:'wx',mode:0o600});
    authorities.set(profile,host);
  }
  const child=spawn(binary,[profile,'--http'],{
    env:{...process.env,KVALAH_LAB_AUTHORITY_DIR:authorities.get(profile),KVALAH_DESKTOP_PUBLIC:path.join(APP,'public'),KVALAH_DESKTOP_PARENT_PIPE:'1',
      KVALAH_LANG:'ru',OLLAMA_URL:upstream},
    windowsHide:true,stdio:['pipe','pipe','pipe']
  });
  let log='';
  child.stderr.on('data',value=>{log+=value;});
  const reader=createInterface({input:child.stdout});
  const ready=await new Promise((resolve,reject)=>{
    const timeout=setTimeout(()=>{child.kill();reject(Error('Native startup expired: '+log));},13000);
    child.once('error',error=>{clearTimeout(timeout);reject(error);});
    child.once('exit',code=>{clearTimeout(timeout);reject(Error('Native exit '+code+': '+log));});
    reader.once('line',line=>{clearTimeout(timeout);resolve(JSON.parse(line));});
  });
  reader.close();
  assert.equal(ready.type,'ready');
  assert.equal(ready.backend,'rust');
  assert.equal(ready.pid,child.pid);
  const auth={Origin:ready.origin,'X-Local-Token':ready.token,'Content-Type':'application/json'};
  const request=(route,input,override={})=>fetch(ready.origin+route,{
    method:input===undefined?'GET':'POST',headers:{...auth,...override},
    ...(input===undefined?{}:{body:JSON.stringify(input)})
  });
  const api=async(route,payload)=>{
    const res=await request(route,payload);
    const value=await res.json();
    assert.ok(res.ok,route+' '+JSON.stringify(value));
    assert.equal(res.headers.get('x-kvalah-backend'),'rust');
    return value;
  };
  async function frames(route,body,onEvent){
    const res=await request(route,body);
    assert.equal(res.status,200);
    const text=new TextDecoder();
    const records=[];
    let pending='';
    for await(const piece of res.body){
      pending+=text.decode(piece,{stream:true});
      let pos;
      while((pos=pending.indexOf('\n'))>=0){
        const event=JSON.parse(pending.slice(0,pos));
        pending=pending.slice(pos+1);
        records.push(event);
        await onEvent?.(event,api);
      }
    }
    assert.equal(pending,'');
    return records;
  }
  return {request,api,frames,pid:child.pid,stop:async()=>{
    const done=once(child,'exit');
    child.stdin.end();
    assert.equal((await done)[0],0,log);
  }};
}

async function retainedOwner(app){
  const requests=counts.chat;
  assert.deepEqual((await app.api('/api/health')).running,[]);
  const room=await app.api('/api/chats',{});
  const blocked=await app.frames('/api/chat',{chatId:room.id,text:'unconfirmed owner fixture',agent:false});
  assert.equal(blocked.at(-1).code,'RESOURCE_QUIESCENCE_UNCONFIRMED');
  assert.equal(counts.chat,requests);
  assert.deepEqual((await app.api('/api/state')).active,[]);
}

async function cancelledInOwnProfile(name,onEvent){
  const profile=path.join(root,name);
  await fs.mkdir(profile);
  await fs.writeFile(path.join(profile,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
  const runtime=await native(profile);
  try{
    await runtime.api('/api/settings',{workspace,context:16384,model:'fixture:latest',ollamaUrl:upstream});
    const room=await runtime.api('/api/chats',{});
    const events=await runtime.frames('/api/chat',{chatId:room.id,text:name,agent:false},onEvent);
    assert.equal(events.at(-1).code,'MODEL_CANCELLED');
    await retainedOwner(runtime);
    return events;
  }finally{
    await runtime.stop();
  }
}

let app,legacyApp;
const pids=[];
try{
  app=await native();pids.push(app.pid);
  const owners=await app.api('/api/runtime/ownership');
  assert.equal(owners.pid,app.pid);
  assert.equal(owners.backend,'rust');
  const processes=await runningProcess(app.pid);
  assert.ok(processes.some(row=>row.pid===app.pid&&row.parent===process.pid&&row.image.endsWith(path.basename(binary))));
  assert.ok(!processes.some(row=>row.parent===app.pid&&/^(node|node.exe|electron|electron.exe)$/i.test(row.image)));
  assert.equal((await app.request('/api/state',undefined,{'X-Local-Token':'invalid'})).status,403);
  assert.equal((await app.request('/api/chats',{}, {Origin:'http://localhost:1'})).status,403);
  assert.deepEqual(await app.api('/api/chats/get?id=fixture-old'),legacy);
  const stored=(await app.api('/api/state')).settings;
  assert.equal(stored.modelResponseTimeoutMinutes,10);
  const persisted=await app.api('/api/settings',{
    workspace,model:'fixture:latest',context:16384,modelResponseTimeoutMinutes:30,ollamaUrl:upstream,
    apiKey:'synthetic-test-value'
  });
  assert.equal(persisted.apiKeySet,true);
  assert.equal(persisted.apiKey,undefined);
  assert.equal((await app.request('/api/settings',{workspace,context:16384,modelResponseTimeoutMinutes:1441})).status,400);
  const locales=['ru','en','uk','de','fr','es','pt-BR','zh-CN','tr','ja'];
  const validation=new Set();
  for(const language of locales){
    assert.equal((await app.api('/api/language',{language,source:'user'})).language,language);
    const refused=await app.request('/api/settings',{workspace,context:16384,modelResponseTimeoutMinutes:1441});
    assert.equal(refused.status,400);
    const reason=(await refused.json()).error;
    assert.ok(reason.includes('1440'));
    validation.add(reason);
  }
  assert.equal(validation.size,locales.length);
  await app.api('/api/language',{language:'ru',source:'user'});
  assert.equal((await app.api('/api/models')).models[0].name,'fixture:latest');
  assert.equal((await app.api('/api/health')).online,true);
  const disk=await app.api('/api/system/storage');
  assert.ok(Number.isSafeInteger(disk.volume.total_bytes));
  const chat=await app.api('/api/chats',{});
  const attachment=await app.api('/api/upload',{chatId:chat.id,name:'fixture.txt',mime:'text/plain',base64:Buffer.from(fixture).toString('base64')});
  assert.equal(attachment.kind,'text');
  const office=await app.api('/api/upload',{chatId:chat.id,name:'fixture.docx',base64:officeFixture().toString('base64')});
  const pdf=await app.api('/api/upload',{chatId:chat.id,name:'fixture.pdf',base64:pdfFixture().toString('base64')});
  assert.equal(office.kind,'text');assert.equal(pdf.kind,'text');
  assert.match(await fs.readFile(path.join(data,'uploads',office.id+'.txt'),'utf8'),/Русский 日本語 & DOCX/);
  assert.match(await fs.readFile(path.join(data,'uploads',pdf.id+'.txt'),'utf8'),/Evidence PDF/);
  const first=await app.frames('/api/chat',{chatId:chat.id,text:'first',attachments:[attachment.id],agent:false});
  assert.equal(first.at(-1).type,'done',JSON.stringify(first));
  assert.equal(first.filter(e=>e.type==='delta').map(e=>e.text).join(''),fixture);
  let eventsRun;
  await cancelledInOwnProfile('cancel fixture',async(e,api)=>{
    if(e.type==='start')eventsRun=e.runId;
    if(e.type==='delta')await api('/api/cancel',{id:eventsRun});
  });
  for(let i=0;i<100&&counts.cancelled<1;i++)await new Promise(resolve=>setTimeout(resolve,10));
  assert.equal(counts.cancelled,1);
  let waitingRun;
  const requestsBeforeCancel=counts.chat;
  const noToken=await cancelledInOwnProfile('cancel before fixture',async(e,api)=>{
    if(e.type==='start')waitingRun=e.runId;
    if(e.type==='assistant'){
      for(let i=0;i<100&&counts.chat===requestsBeforeCancel;i++)await new Promise(resolve=>setTimeout(resolve,10));
      assert.equal(counts.chat,requestsBeforeCancel+1);
      await api('/api/cancel',{id:waitingRun});
    }
  });
  assert.ok(!noToken.some(e=>e.type==='delta'));
  for(let i=0;i<100&&counts.cancelled<2;i++)await new Promise(resolve=>setTimeout(resolve,10));
  assert.equal(counts.cancelled,2);
  assert.equal(new Set(authorities.values()).size,3);
  for(const [fixture,host] of authorities){
    const fence=JSON.parse(await fs.readFile(path.join(host,'resource-ownership.json')));
    if(fixture===data)assert.equal(fence.owner,null);
    else assert.ok(fence.owner);
  }
  assert.deepEqual((await app.api('/api/state')).active,[]);
  await app.api('/api/settings',{workspace,context:16384,provider:'openai',model:'fixture-openai',baseUrl:upstream+'/v1'});
  assert.equal((await app.api('/api/models')).models[0].name,'fixture-openai');
  const openai=await app.frames('/api/chat',{chatId:chat.id,text:'openai fixture',agent:false});
  assert.equal(openai.at(-1).type,'done');
  assert.equal(openai.filter(e=>e.type==='delta').map(e=>e.text).join(''),fixture);
  assert.equal(counts.cloud,0);
  assert.equal(counts.openai,1);
  assert.deepEqual(openaiRequests.at(-1),['/v1/chat/completions','Bearer synthetic-test-value']);
  await app.api('/api/settings',{workspace,context:16384,apiKey:'synthetic-rotated-value'});
  for(let i=0;i<2;i++){
    const rotated=await app.frames('/api/chat',{chatId:chat.id,text:'rotated fixture',agent:false});
    assert.equal(rotated.at(-1).type,'done');
    assert.deepEqual(openaiRequests.at(-1),['/v1/chat/completions','Bearer synthetic-rotated-value']);
  }
  await app.api('/api/settings',{workspace,context:16384,baseUrl:upstream+'/rotated/v1',clearApiKey:true});
  const changed=await app.frames('/api/chat',{chatId:chat.id,text:'changed endpoint fixture',agent:false});
  assert.equal(changed.at(-1).type,'done');
  assert.deepEqual(openaiRequests.at(-1),['/rotated/v1/chat/completions',undefined]);
  const bare=await app.api('/api/devices/add',{url:upstream+'/v1',kind:'openai',name:'Synthetic OpenAI',apiKey:'test-key'});
  const endpoint=bare.nodes.find(node=>node.name==='Synthetic OpenAI');
  assert.equal(endpoint.status.ready,true);
  assert.equal(endpoint.apiKey,undefined);
  const delegated=await app.frames('/api/chat',{chatId:chat.id,text:'bare fixture',nodeId:endpoint.id,agent:false});
  assert.equal(delegated.at(-1).type,'done');
  assert.equal(counts.openai,5);
  assert.deepEqual(openaiRequests.at(-1),['/v1/chat/completions','Bearer test-key']);
  await app.api('/api/devices/remove',{id:endpoint.id});
  await app.api('/api/settings',{workspace,context:16384,provider:'ollama',model:'fixture:latest',ollamaUrl:upstream,clearApiKey:true});
  const deterministic=await app.api('/api/hybrid',{route:'deterministic',path:'fixture.txt'});
  assert.equal(deterministic.sha256,createHash('sha256').update(fixture).digest('hex'));
  const local=await app.frames('/api/hybrid',{route:'local',prompt:'local fixture'});
  assert.equal(local.at(-1).type,'done');
  const cloud={allow:false,endpoint:upstream+'/v1',model:'fixture',maxTokens:16,maxMicrousd:100,
    inputPerMillionMicrousd:100000,outputPerMillionMicrousd:100000};
  const request={route:'simulated_cloud',prompt:'small fixture',cloud};
  assert.equal((await app.request('/api/hybrid',request)).status,409);
  cloud.allow=true;cloud.maxMicrousd=0;
  assert.equal((await app.request('/api/hybrid',request)).status,409);
  assert.equal(counts.cloud,0);
  cloud.maxMicrousd=100;
  const routed=await app.frames('/api/hybrid',request);
  assert.equal(routed.at(-1).chargedMicrousd,2);
  assert.equal(counts.cloud,1);
  const removed=await app.api('/api/chats',{});
  await app.api('/api/chats/delete',{id:removed.id});
  assert.equal((await app.api('/api/trash')).chats[0].id,removed.id);
  interrupt=true;
  const partial=await app.frames('/api/chat',{chatId:chat.id,text:'partial',agent:false});
  interrupt=false;
  assert.equal(partial.at(-1).code,'MODEL_STREAM_INTERRUPTED');
  assert.equal(partial.filter(e=>e.type==='delta').map(e=>e.text).join(''),fixture.repeat(40));
  await retainedOwner(app);
  await app.stop();app=await native();pids.push(app.pid);
  assert.equal((await app.api('/api/state')).settings.modelResponseTimeoutMinutes,30);
  await app.api('/api/chats/restore',{id:removed.id});
  const record=await app.api('/api/chats/get?id='+chat.id);
  assert.ok(record.messages.some(m=>m.role==='assistant'&&m.content===fixture.repeat(40)));
  await retainedOwner(app);
  await app.stop();app=undefined;
  legacyApp=await startApp({data,workspace,modelUrl:upstream,env:{KVALAH_DESKTOP_BACKEND:'node',KVALAH_COMPUTE_LINK:'0'}});
  assert.deepEqual((await legacyApp.api('/api/chats/get?id='+chat.id)).body,record);
  await fs.writeFile(output,JSON.stringify({status:'PASS',direct_binary:true,native_pids:pids,platform:process.platform,
    route_ownership:owners,process_observation:processes,native_storage:true,auth:true,unicode_fragments:40,native_cancellation:true,native_cancel_before_first:true,
    native_attachments:['txt','docx','pdf'],unconfirmed_owner_retained:true,
    node_fallback:true,configured_provider_rotation:true,locales,upstream_requests:counts,simulated_cloud_charged_microusd:routed.at(-1).chargedMicrousd},null,2)+'\n');
  console.log('PASS direct Rust HTTP, buffered NDJSON, guarded product Hybrid, native inventory and Node reopening');
}finally{
  await app?.stop();
  await legacyApp?.stop();
  provider.closeAllConnections();
  await new Promise(resolve=>provider.close(resolve));
  await fs.rm(root,{recursive:true,force:true,maxRetries:4});
}
