import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import {createInterface} from 'node:readline';
import {setTimeout as sleep} from 'node:timers/promises';
import {APP,freePort,tempDir} from '../../../test/helpers.mjs';
import {freeDiscoveryPort} from './http-client.mjs';

const [desktop,engineDirectory,publicGguf,output,cacheArgument]=process.argv.slice(2);
if(!output)throw Error('Usage: network-product.mjs NATIVE_DESKTOP ENGINE_DIRECTORY PUBLIC_GGUF RESULT_JSON [PINNED_CPU_ASSET|--metal]');
const metal=cacheArgument==='--metal';
assert.ok(!metal||(process.platform==='darwin'&&process.arch==='arm64'));
const binary=await fs.realpath(desktop),engines=await fs.realpath(engineDirectory);
const cached=!metal&&cacheArgument&&await fs.realpath(cacheArgument);
const gguf=await fs.readFile(publicGguf);
const modelSha=createHash('sha256').update(gguf).digest('hex');
assert.equal(modelSha,'270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d');
const lab=await tempDir('kvalah-native-pool-product-');
const synthetic=http.createServer((req,res)=>{
  res.setHeader('Content-Type','application/json');
  if(req.url==='/api/tags'||req.url==='/api/ps')return res.end('{"models":[]}');
  if(req.url==='/api/show')return res.end('{"capabilities":[]}');
  res.writeHead(404);
  res.end('{}');
});
synthetic.listen(0,'127.0.0.1');
await once(synthetic,'listening');
const modelUrl='http://127.0.0.1:'+synthetic.address().port;
const discovery=await freeDiscoveryPort();

async function waitFor(read,accept,wait=10000){
  const stop=performance.now()+wait;
  let seen;
  while(performance.now()<stop){
    seen=await read();
    if(accept(seen))return seen;
    await sleep(60);
  }
  throw Error('Timed out awaiting native state '+JSON.stringify(seen));
}

async function start(label){
  const root=path.join(lab,label),data=path.join(root,'data'),workspace=path.join(root,'workspace');
  // Each simulated computer has a separate trusted host. Every profile
  // on that computer must still contend on one durable resource lock.
  const authority=path.join(root,'authority');
  await fs.mkdir(authority,{recursive:true,mode:0o700});
  await fs.writeFile(path.join(authority,'.kvalah-authority-lab'),'kvalah-host-lab/1',{flag:'wx',mode:0o600});
  await fs.mkdir(data,{recursive:true});
  await fs.mkdir(workspace,{recursive:true});
  await fs.writeFile(path.join(data,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
  if(metal)await fs.cp(engines,path.join(data,'llama.cpp','b12651-metal'),{recursive:true,verbatimSymlinks:true});
  const models=path.join(data,'ollama-models');
  const blobs=path.join(models,'blobs'),manifest=path.join(models,'manifests','registry.ollama.ai','library','public-fixture');
  await fs.mkdir(blobs,{recursive:true});
  await fs.mkdir(manifest,{recursive:true});
  await fs.writeFile(path.join(blobs,'sha256-'+modelSha),gguf);
  await fs.writeFile(path.join(manifest,'latest'),JSON.stringify({layers:[
    {digest:'sha256:'+modelSha,mediaType:'application/vnd.ollama.image.model',size:gguf.length}
  ]}));
  const child=spawn(binary,[data,'--http'],{windowsHide:true,stdio:['pipe','pipe','pipe'],env:{
    ...process.env,KVALAH_LAB_AUTHORITY_DIR:authority,KVALAH_DESKTOP_PUBLIC:path.join(APP,'public'),KVALAH_DESKTOP_PARENT_PIPE:'1',
    KVALAH_RUST07_CPU_ENGINE_DIR:metal?'':engines,KVALAH_RUST07_CPU_MODEL_DIR:models,
    ...(cached?{KVALAH_RUST07_CPU_ENGINE_ARCHIVE:cached}:{}),
    KVALAH_PEER_BIND:'127.0.0.1',KVALAH_DISCOVERY_PORT:String(discovery),KVALAH_DISCOVERY_TARGET:'127.255.255.255',
    CUDA_VISIBLE_DEVICES:'-1',OLLAMA_URL:modelUrl,
  }});
  let log='';
  child.stderr.on('data',b=>{log=(log+b.toString()).slice(-32768);});
  const exit=once(child,'exit');
  const reader=createInterface({input:child.stdout});
  const ready=await Promise.race([
    once(reader,'line').then(([line])=>JSON.parse(line)),
    exit.then(([code])=>{throw Error('Native Desktop exited '+code+': '+log);}),
    sleep(12000,undefined,{ref:false}).then(()=>{throw Error('Native Desktop startup timed out: '+log);}),
  ]).catch(error=>{child.kill();throw error;});
  reader.close();
  assert.equal(ready.backend,'rust');
  assert.equal(ready.pid,child.pid);
  const headers={Origin:ready.origin,'X-Local-Token':ready.token,'Content-Type':'application/json'};
  const request=(route,input)=>fetch(ready.origin+route,{headers,method:input===undefined?'GET':'POST',
    body:input===undefined?undefined:JSON.stringify(input),signal:AbortSignal.timeout(18000)});
  async function api(route,payload){
    const result=await request(route,payload),body=await result.json();
    assert.equal(result.headers.get('x-kvalah-backend'),'rust');
    assert.ok(result.ok,route+' '+JSON.stringify(body));
    return body;
  }
  async function turn(prompt){
    const chat=await api('/api/chats',{});
    const response=await request('/api/chat',{chatId:chat.id,text:prompt,agent:false});
    assert.equal(response.status,200);
    return (await response.text()).trim().split(/\r?\n/).map(line=>JSON.parse(line));
  }
  let stopped=false;
  async function stop(){
    if(stopped)return;
    stopped=true;
    child.stdin.end();
    const [code]=await Promise.race([exit,sleep(18000,undefined,{ref:false})
      .then(()=>{throw Error('Native shutdown timed out: '+log);})])
      .catch(error=>{child.kill();throw error;});
    assert.equal(code,0,log);
  }
  return {api,turn,stop,data,authority,pid:child.pid,log:()=>log};
}

let host,left,right;
try{
  host=await start('host');
  left=await start('left');
  right=await start('right');
  assert.equal(new Set([host,left,right].map(peer=>peer.authority)).size,3);
  const before=(await host.api('/api/state')).settings;
  const inventory=await host.api('/api/devices/gguf');
  assert.deepEqual(inventory.models.map(x=>[x.name,x.size]),[['public-fixture:latest',gguf.length]]);
  const resolved=await host.api('/api/devices/gguf/resolve',{name:'public-fixture'});
  assert.equal(resolved.source,'manifest');
  let install=null;
  if(cached){
    await host.api('/api/devices/llama/install',{backend:'cpu'});
    const installed=await waitFor(()=>host.api('/api/devices'),state=>{
      assert.notEqual(state.llama.install.state,'error',state.llama.install.error);
      return state.llama.install.state==='done';
    });
    const published=JSON.parse(await fs.readFile(path.join(host.data,'llama.cpp','b12651-cpu','native-install.json'),'utf8'));
    assert.equal(published.backend,'cpu');
    assert.equal(published.build,'b12651');
    assert.equal(installed.llama.installed.build,published.build);
    const archiveSha=createHash('sha256').update(await fs.readFile(cached)).digest('hex');
    assert.equal(published.packages[0].sha256,archiveSha);
    install={backend:'cpu',source:'pinned official local archive',archive_sha256:archiveSha,verified_published_path:true};
  }
  const workers=[];
  for(const worker of [left,right]){
    const port=await freePort();
    const share=await worker.api('/api/devices/share',{enabled:true,tasks:false,rpc:true,port});
    assert.equal(share.rpc.running,true);
    assert.equal(share.rpc.build,'b12651');
    const fence=JSON.parse(await fs.readFile(path.join(worker.data,'resource-ownership.json'),'utf8'));
    assert.equal(fence.owner,'distributed_inference');
    const authoritative=JSON.parse(await fs.readFile(path.join(worker.authority,'resource-ownership.json'),'utf8'));
    assert.deepEqual(authoritative,fence);
    await host.api('/api/devices/pair',{address:'127.0.0.1:'+port,code:share.share.code,id:share.self.id});
    workers.push(share.self.id);
  }
  const started=await host.api('/api/devices/pool/start',{workers,localGpu:false,ctx:4096,ollamaModel:'public-fixture'});
  assert.ok(['loading','running'].includes(started.pool.state),JSON.stringify(started.pool.error));
  const active=await waitFor(()=>host.api('/api/devices'),state=>{
    assert.notEqual(state.pool.state,'error',state.pool.error);
    return state.pool.state==='running';
  });
  assert.ok(active.pool.placements.some(line=>line.includes('assigned to device RPC0')));
  assert.ok(active.pool.placements.some(line=>line.includes('assigned to device RPC1')));
  if(metal)assert.ok(active.pool.observedDevices.some(device=>device.name==='MTL0'),JSON.stringify(active.pool.observedDevices));
  const hostFence=async()=>JSON.parse(await fs.readFile(path.join(host.data,'resource-ownership.json'),'utf8'));
  assert.equal((await hostFence()).owner,'distributed_inference');
  assert.ok(active.pool.ctx>1024&&active.pool.ctx<=4096);
  const selected=await host.api('/api/devices/pool/use',{});
  assert.equal(selected.poolInUse,true);
  assert.equal(selected.context,active.pool.ctx);
  const response=await host.turn('Complete this phrase in a few words, then stop: Once upon a time');
  assert.equal(response.at(-1).type,'done',JSON.stringify(response.at(-1)));
  const text=response.filter(x=>x.type==='delta').map(x=>x.text).join('');
  assert.ok(text.trim());
  const observed=await host.api('/api/devices');
  const traffic=observed.pool.tunnels.map((x,i)=>({
    rpc:i,bytes_up:x.stats.bytesUp-active.pool.tunnels[i].stats.bytesUp,
    bytes_down:x.stats.bytesDown-active.pool.tunnels[i].stats.bytesDown,
  }));
  assert.ok(traffic.every(x=>x.bytes_up>0&&x.bytes_down>0),JSON.stringify(traffic));
  await right.stop();
  const failed=await host.turn('A new request after one worker shut down');
  assert.equal(failed.at(-1).type,'error');
  await host.api('/api/devices/pool/stop',{});
  const restored=(await host.api('/api/state')).settings;
  assert.equal(restored.poolInUse,false);
  assert.equal(restored.provider,before.provider);
  assert.equal(restored.model,before.model);
  assert.equal((await hostFence()).owner,null);
  const states=[];
  for(const worker of [right,left]){
    await worker.stop();
    states.push(JSON.parse(await fs.readFile(path.join(worker.data,'resource-ownership.json'),'utf8')));
  }
  assert.ok(states.every(x=>x.owner===null));
  await host.stop();
  await fs.writeFile(output,JSON.stringify({
    status:'PASS',model_sha256:modelSha,controlled_cpu:!metal,worker_backend:metal?'Metal':'CPU',physical:'NOT RUN',
    ownership:{desktop:[host.pid,left.pid,right.pid],backend:'Rust',node_in_desktop_backend:false},
    installation:install,native_pool:{layers:active.pool.placements,text_bytes:Buffer.byteLength(text),requested_context:4096,actual_context:active.pool.ctx,traffic,
      error_after_worker_loss:failed.at(-1).code,settings_restored:true,all_native_leases_quiesced:true},
  },null,2)+'\n');
  console.log(`PASS three Rust Desktop processes, paired ${metal?'Metal':'CPU'} pool through product HTTP, GGUF, peer loss and broker release`);
}catch(error){
  await fs.writeFile(output+'.diagnostics.json',JSON.stringify({status:'FAIL',reason:error.message,
    stderr:Object.fromEntries([['host',host],['left',left],['right',right]]
      .filter(([,node])=>node).map(([label,node])=>[label,node.log()]))},null,2)+'\n');
  throw error;
}finally{
  await Promise.allSettled([host?.stop(),left?.stop(),right?.stop()]);
  synthetic.closeAllConnections();
  await new Promise(resolve=>synthetic.close(resolve));
  await fs.rm(lab,{recursive:true,force:true,maxRetries:5});
}
