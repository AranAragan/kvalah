import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import {once} from 'node:events';
import {setTimeout as delay} from 'node:timers/promises';
import {freePort,mockModel,tempDir} from '../../../test/helpers.mjs';
import {createFixtureHost,freeDiscoveryPort,startNative} from './http-client.mjs';

const [exe,output]=process.argv.slice(2);
const binary=await fs.realpath(exe);
const root=await tempDir('kvalah-native-peer-tasks-');
const discovery=await freeDiscoveryPort();
const workerModel='mock:latest';
const workerModelCalls=[];
let hold=true,requestsClosed=0;
async function modelFixture(req,res){
  if(req.url==='/api/tags')return res.end(JSON.stringify({models:[{name:workerModel}]}));
  if(req.url==='/api/show')return res.end('{"capabilities":["tools"]}');
  if(req.url==='/api/ps')return res.end('{"models":[]}');
  if(req.url!=='/api/chat'){res.writeHead(404);return res.end('{}');}
  const body=JSON.parse(Buffer.concat(await Array.fromAsync(req)).toString());
  workerModelCalls.push({bytes:Buffer.byteLength(JSON.stringify(body)),hasPrompt:JSON.stringify(body).includes('Fixture')});
  res.setHeader('Content-Type','application/x-ndjson');
  res.on('close',()=>requestsClosed++);
  res.write(JSON.stringify({message:{content:'Child observation'},done:false})+'\n');
  if(!hold)res.end('{"done":true,"eval_count":2,"prompt_eval_count":16}\n');
}
const upstream=http.createServer(modelFixture);
upstream.listen(0,'127.0.0.1');
await once(upstream,'listening');
const local=await mockModel((_route,body)=>{
  if(body.messages.at(-1).role==='tool')return {content:'Готово'};
  return {tool_calls:[{function:{name:'parallel_tasks',arguments:{tasks:[
    {title:'first',instruction:'Fixture one',files:['test.txt']},
    {title:'second',instruction:'Fixture two'}
  ]}}}]};
});
async function profile(name,ollama){
  const lab=path.join(root,name),workspace=path.join(lab,'workspace'),data=path.join(lab,'data');
  await fs.mkdir(workspace,{recursive:true});
  await fs.writeFile(path.join(workspace,'test.txt'),'Fixture contents');
  // The original worker must stay fenced when the replacement is enrolled.
  const authority=await createFixtureHost(lab);
  return {workspace,data,authority,env:{KVALAH_LAB_AUTHORITY_DIR:authority,OLLAMA_URL:ollama,KVALAH_LANG:'ru',KVALAH_PEER_BIND:'127.0.0.1',
    KVALAH_DISCOVERY_PORT:String(discovery),KVALAH_DISCOVERY_TARGET:'127.255.255.255'}};
}
async function checked(api,route,payload){
  const response=await api(route,payload);
  assert.equal(response.status,200,route+' '+JSON.stringify(response.body));
  return response.body;
}
let worker,host,readyUpstream;
try{
  const workerLab=await profile('worker','http://127.0.0.1:'+upstream.address().port);
  const hostLab=await profile('host',local.url);
  worker=await startNative(binary,workerLab);
  host=await startNative(binary,hostLab);
  const share=await freePort();
  const shared=await checked(worker.api,'/api/devices/share',{enabled:true,port:share,tasks:true,rpc:false});
  const nodes=await checked(host.api,'/api/devices/pair',{address:'127.0.0.1:'+share,code:shared.share.code,id:shared.self.id});
  assert.equal(nodes.nodes[0].status.ready,true);
  await checked(host.api,'/api/devices/node',{id:shared.self.id,maxParallel:1});
  await checked(host.api,'/api/devices/tasks',{enabled:true,localParallel:0});
  await checked(host.api,'/api/settings',{workspace:hostLab.workspace,context:16384,model:workerModel,ollamaUrl:local.url,modelResponseTimeoutMinutes:30});
  const chat=await checked(host.api,'/api/chats',{});
  await checked(host.api,'/api/project/open',{chatId:chat.id,path:hostLab.workspace});
  let runId;
  const firstEvents=[];
  const first=host.turn({chatId:chat.id,text:'Посмотри оба файла',agent:true},e=>{
    firstEvents.push({type:e.type,code:e.code});
    if(e.type==='start')runId=e.runId;
  });
  // The loopback Worker and the caller's NDJSON reader run on different sockets.
  // Wait for both events before attempting to cancel the active child.
  for(let i=0;i<250&&(!runId||workerModelCalls.length<1);i++)await delay(20);
  assert.ok(runId&&workerModelCalls.length===1,JSON.stringify({firstEvents,workerModelCalls}));
  await checked(host.api,'/api/cancel',{id:runId});
  assert.equal((await first).at(-1).code,'MODEL_CANCELLED');
  for(let i=0;i<100&&requestsClosed<1;i++)await delay(20);
  assert.equal(requestsClosed,1);
  assert.equal(workerModelCalls.length,1);
  const ownership=await fs.readFile(path.join(workerLab.data,'resource-ownership.json'),'utf8').then(JSON.parse);
  assert.equal(ownership.owner,'distributed_inference');
  const workerFence=async()=>JSON.parse(await fs.readFile(path.join(workerLab.authority,'resource-ownership.json'),'utf8'));
  const quarantined=await workerFence();
  assert.equal(quarantined.owner,'distributed_inference');
  assert.equal(quarantined.generation,ownership.generation);
  await host.stop();
  host=await startNative(binary,hostLab);
  const recovered=await checked(host.api,'/api/chats/get?id='+chat.id);
  assert.equal(recovered.taskStatus,'cancelled');
  // The fixture does not expose authenticated execution quiescence. Keep its
  // fence and test successful work with a separately enrolled Worker.
  await worker.stop();worker=undefined;
  await checked(host.api,'/api/devices/remove',{id:shared.self.id});
  readyUpstream=http.createServer(modelFixture);
  readyUpstream.listen(0,'127.0.0.1');
  await once(readyUpstream,'listening');
  const readyLab=await profile('ready-worker','http://127.0.0.1:'+readyUpstream.address().port);
  assert.notEqual(readyLab.authority,workerLab.authority);
  worker=await startNative(binary,readyLab);
  const readyPort=await freePort();
  const ready=await checked(worker.api,'/api/devices/share',{enabled:true,port:readyPort,tasks:true,rpc:false});
  await checked(host.api,'/api/devices/pair',{address:'127.0.0.1:'+readyPort,code:ready.share.code,id:ready.self.id});
  await checked(host.api,'/api/devices/node',{id:ready.self.id,maxParallel:1});
  hold=false;
  const second=await host.turn({chatId:chat.id,text:'Повтори по новому запросу',agent:true});
  assert.equal(second.at(-1).type,'done',second.at(-1).code);
  assert.deepEqual(await workerFence(),quarantined);
  const children=second.filter(e=>e.type==='tool_result').find(e=>e.result.tasks)?.result.tasks;
  assert.deepEqual(children?.map(t=>t.title),['first','second'],JSON.stringify(second));
  assert.ok(children.every(child=>child.report==='Child observation'));
  assert.equal(workerModelCalls.length,3);
  assert.ok(workerModelCalls.every(call=>call.bytes>0&&call.hasPrompt));
  assert.deepEqual(await fs.readFile(path.join(workerLab.data,'resource-ownership.json'),'utf8').then(JSON.parse),ownership);
  await fs.writeFile(output,JSON.stringify({status:'PASS',processes:[host.pid,worker.pid],backend:'Rust',
    active_child_cancelled:true,provider_socket_closed:true,queued_child_dispatched_after_cancel:false,
    unconfirmed_worker_owner_retained:true,original_host_fence_retained:true,
    restart_status:recovered.taskStatus,successful_subtask_order:children.map(child=>child.title),
    model_calls:workerModelCalls},null,2)+'\n');
  console.log('PASS native peer generation, ordered child tasks, cancellation and restart');
}finally{
  await host?.stop();
  await worker?.stop();
  upstream.closeAllConnections();
  readyUpstream?.closeAllConnections();
  if(readyUpstream)await new Promise(resolve=>readyUpstream.close(resolve));
  await Promise.all([local.close(),new Promise(resolve=>upstream.close(resolve))]);
  await fs.rm(root,{recursive:true,force:true,maxRetries:4});
}
