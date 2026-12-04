import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {randomBytes} from 'node:crypto';
import fs from 'node:fs';
import https from 'node:https';
import os from 'node:os';
import path from 'node:path';
import {performance} from 'node:perf_hooks';
import {DatabaseSync} from 'node:sqlite';
import {setTimeout as sleep} from 'node:timers/promises';
import {createCoordinatorService} from '../../../compute/coordinator/service.mjs';
import {buildDataset,parseJSONL} from '../../../compute/datasets/engine.mjs';
import {canonicalJSON,hashJSON,sha256} from '../../../compute/protocol/hash.mjs';
import {newKeyPair,nonce,requestPayload,signBytes} from '../../../compute/protocol/sign.mjs';
import {decode,encode} from '../../../compute/protocol/safetensors.mjs';
import {onlyB} from '../../../compute/protocol/schema.mjs';
import {FIXTURE,jsTokenizer} from '../../../test/compute-helpers.mjs';
import {lab} from './lab.mjs';

const [binary,output,mode='both',levels='1,3,16,64,128,256,512,1000,5000',engineFilter='both']=process.argv.slice(2);
assert.ok(binary&&output&&['both','endpoints','scale'].includes(mode));
assert.ok(engineFilter==='both'||(mode==='scale'&&['node','rust'].includes(engineFilter)));
const requested=levels.split(',').map(Number);
assert.ok(requested.every(n=>[1,3,16,64,128,256,512,1000,5000].includes(n)));
const root=fs.realpathSync.native(os.tmpdir());
const study=fs.mkdtempSync(path.join(root,'kvalah-rust04-load-'));
const GIB=1024**3, PERIOD=10_000, WINDOW=35_000, FANS=16;
const profile='tiny-test-ffa-r4';
const cap={backend:'mock',runtime_version:'fixture',preflight_ok:true,
  variants:[{profile_id:profile,variant_id:'mock',files_digest:null}]};
const reply={status:'RUNNING',source:process.env.KVALAH_CANDIDATE_SHA??null,
  provenance:'paired laboratory v2 HTTPS, signed raw requests and synthetic Worker identities',
  engines:engineFilter,
  limits:{connections:64,parallel_devices:FANS,period_ms:PERIOD,window_ms:WINDOW,rss_bytes:GIB,disk_bytes:GIB,cpu_cores:4},
  endpoint_pairs:[],scalability:[]};

function resource(pid){
  if(process.platform==='win32'){
    try{
      const raw=execFileSync('powershell.exe',['-NoProfile','-NonInteractive','-Command',
        '$p=Get-Process -Id '+Number(pid)+'; "{0},{1}" -f ([int64]$p.TotalProcessorTime.TotalMilliseconds),$p.PeakWorkingSet64'],
        {encoding:'utf8',windowsHide:true,timeout:3000}).trim();
      const [cpu_ms,rss]=raw.split(',').map(Number);return {cpu_ms,rss};
    }catch{return null;}
  }
  try{
    const fields=execFileSync('ps',['-p',String(pid),'-o','rss='],{encoding:'utf8',timeout:2000}).trim();
    return {cpu_ms:null,rss:Number(fields)*1024};
  }catch{return null;}
}
function stats(samples){
  const v=[...samples].sort((a,b)=>a-b);
  const at=p=>v[Math.ceil((v.length-1)*p)]??null;
  return {count:v.length,p50_ms:at(.5),p95_ms:at(.95),p99_ms:at(.99)};
}
function identity(){
  const k=newKeyPair();
  return {device_id:'dev-'+randomBytes(16).toString('hex'),private_key:k.privateKey,public_key:k.publicKey};
}
function heartbeat(id){
  return {session_id:id.session_id,capabilities:cap,runtime_version:'fixture',
    status:{state:'READY',eligible:true},metrics:{ram_available_bytes:8*GIB,ram_sample_age_ms:1,
      fusion_ram_reserve_bytes:2*GIB,traffic_remaining:GIB,disk_free_bytes:2*GIB,fusion_duty_pct:25}};
}
function rpcOptions(id,method,target,body){
  const headers={'content-length':body.length};
  if(id){
    const ts=Date.now(),n=nonce();
    Object.assign(headers,{'x-kc-device':id.device_id,'x-kc-ts':String(ts),'x-kc-nonce':n,
      'x-kc-sig':signBytes(id.private_key,requestPayload({method,path:target,bodySha:sha256(body),ts,nonce:n,deviceId:id.device_id}))});
  }
  return headers;
}
function http(app,method,target,data,id,pauseMs=0,transfer=false){
  const body=data===undefined?Buffer.alloc(0):Buffer.isBuffer(data)?data:Buffer.from(JSON.stringify(data));
  const at=performance.now();
  return new Promise((resolve,reject)=>{
    let written;
    const req=https.request(new URL(target,app.endpoint),{
      method,agent:transfer?app.bulk:app.control,headers:rpcOptions(id,method,target,body)
    },res=>{
      const chunks=[];
      res.on('data',b=>chunks.push(b));
      res.on('aborted',()=>reject(Error('incomplete lab response')));
      res.on('error',reject);
      res.on('end',()=>{
        clearTimeout(written);
        const data=Buffer.concat(chunks);
        resolve({status:res.statusCode,value:JSON.parse(data),ms:performance.now()-at});
      });
    });
    req.on('socket',socket=>{
      app.sockets.add(socket);
      app.connections_peak=Math.max(app.connections_peak,app.sockets.size);
      if(!app.observed.has(socket)){
        app.observed.add(socket);
        socket.once('close',()=>app.sockets.delete(socket));
      }
    });
    req.setTimeout(5000,()=>req.destroy(Error('laboratory HTTPS timeout')));
    req.on('error',e=>{clearTimeout(written);reject(e);});
    if(pauseMs){
      req.write(body.subarray(0,1));
      written=setTimeout(()=>req.end(body.subarray(1)),pauseMs);
    }else req.end(body);
  });
}
async function expect(app,method,target,body,id){
  const response=await http(app,method,target,body,id);
  if(response.status!==200)throw Object.assign(Error(response.value?.error?.code??String(response.status)),{status:response.status});
  return response;
}
async function appFor(engine,name){
  const directory=path.join(study,name);
  let runtime,ctx;
  if(engine==='rust'){
    runtime=await lab(path.resolve(binary),directory);
    const {cert}=runtime.identity;
    ctx={...runtime,directory,dbPath:path.join(directory,'coordinator','db','coordinator.sqlite'),
      ca:'-----BEGIN CERTIFICATE-----\n'+cert.match(/.{1,64}/g).join('\n')+'\n-----END CERTIFICATE-----\n'};
  }else{
    runtime=createCoordinatorService({dir:directory});
    try{
      const params=await runtime.start({bindIp:'127.0.0.1',port:0});
      ctx={...params,directory,dbPath:path.join(directory,'db','coordinator.sqlite'),
        ca:JSON.parse(fs.readFileSync(path.join(directory,'tls','tls.json'),'utf8')).cert,
        command:async cmd=>{
          if(cmd.op==='pair')return runtime.coord.createPairing();
          if(cmd.op==='approve')return runtime.coord.approveDevice(cmd.device);
          assert.fail('unsupported reference operator action');
        },
        stop:async()=>runtime.close()};
    }catch(error){await runtime.close();throw error;}
  }
  ctx.control=new https.Agent({ca:ctx.ca,maxSockets:32,maxFreeSockets:16,keepAlive:true});
  ctx.bulk=new https.Agent({ca:ctx.ca,maxSockets:17,maxFreeSockets:1,keepAlive:true});
  ctx.sockets=new Set();
  ctx.observed=new WeakSet();
  ctx.connections_peak=0;
  ctx.end=async()=>{
    ctx.control.destroy();ctx.bulk.destroy();await ctx.stop();
  };
  return {...ctx,raw:runtime,engine};
}

async function register(runtime){
  const device=identity();
  const pairing=await runtime.command({op:'pair'});
  const init=(await expect(runtime,'POST','/v2/pair/start',{})).value;
  const {createHash,createHmac}=await import('node:crypto');
  const secret=createHash('sha256').update(pairing.code.replace('-','')).digest();
  const code_mac=createHmac('sha256',secret).update(init.challenge+'|'+device.public_key).digest('base64');
  const signature=signBytes(device.private_key,Buffer.from(['KC2-PAIR',init.challenge,code_mac,device.public_key,device.device_id].join('\n')));
  const result=await expect(runtime,'POST','/v2/pair/complete',{device_id:device.device_id,public_key:device.public_key,
    challenge:init.challenge,code_mac,signature,alias:'virtual-'+device.device_id.slice(4,14)});
  assert.equal(result.value.state,'pending');
  await runtime.command({op:'approve',device:device.device_id});
  device.session_id=(await expect(runtime,'POST','/v2/devices/session',{},device)).value.session_id;
  return device;
}

const synthetic=parseJSONL(fs.readFileSync(FIXTURE,'utf8')).rows;
async function seed(c,rust){
  const dataset=await buildDataset({rows:synthetic,datasetId:'rust04-bench',revision:'1',profileId:profile,maxLength:256,tokenizer:jsTokenizer});
  const id=c.raw.coord.registerDataset(dataset.manifest,dataset.shards).id;
  const e=c.raw.coord.createExperiment({preset:'smoke',name:'Coordinator benchmark',profile_id:profile,
    variants:['mock'],dataset_id:id,rounds:1,local_steps:1,eval:{initial:false,final:false,every:0},quorum:{mode:'all',min:1,target:1}});
  c.raw.coord.startExperiment(e.id);
  const row=c.raw.coord.db.prepare('SELECT * FROM assignments WHERE experiment_id=?').get(e.id);
  const parent=c.raw.coord.latestCheckpoint(e.id).hash;
  const hash=hashJSON(dataset.manifest);
  const entries=[['dataset',Buffer.from(canonicalJSON(dataset.manifest)),hash],
    ['checkpoint',c.raw.coord.cas.get(parent),parent],['assignment',c.raw.coord.cas.get(row.rows_sha),row.rows_sha]];
  for(const [kind,data,digest] of entries){
    const a=await rust.command({op:'import',kind,content:data.toString('base64')});
    assert.equal(a.sha256,digest);
  }
  const contract={id:'bench',parent,dataset_id:id,dataset_sha256:hash,context:256,cursor:{epoch:0,index:0},
    next_cursor:{epoch:0,index:1},quorum:{...e.config.quorum,min_tokens:0},slots:[{slot:0,worker:null,
      shard:row.rows_sha,mask_checksum:row.mask_checksum,row_ids:JSON.parse(row.row_ids),train_indices:[0],tokens:row.expected_tokens,steps:1}]};
  const preview=await rust.command({op:'preview',contract});
  await rust.command({op:'create',plan:{id:e.id,run_id:e.run_id,config:e.config,contract,confirmed_digest:preview.digest,
    variant:'mock',model_digest:null}});
  await rust.command({op:'start',id:e.id});
  return encode(onlyB(decode(c.raw.coord.cas.get(parent)).tensors));
}
async function integrated(runtime,payload){
  const samples={health:[],heartbeat:[],renew:[],claim:[],device_state:[],status:[]};
  const device=await register(runtime);
  const renewReq=()=>({session_id:device.session_id,lease_id:manifest.lease_id,phase:'compute'});
  const claim={session_id:device.session_id,available_payload_bytes:GIB};
  await expect(runtime,'POST','/v2/devices/heartbeat',heartbeat(device),device);
  const first=await expect(runtime,'POST','/v2/tasks/claim',claim,device);
  const manifest=first.value.task;
  assert.ok(manifest);
  const transfer=Object.fromEntries(['task_id','lease_id','experiment_id','run_id','round','base_adapter_hash',
    'schema_hash','config_hash','dataset_shard_hash','model_variant_id'].map(k=>[k,manifest[k]]));
  const declared=await expect(runtime,'POST','/v2/updates',{...transfer,session_id:device.session_id,
    payload_sha256:sha256(payload),bytes:payload.length,idempotency_key:sha256(Buffer.from(manifest.task_id)),
    update_kind:'absolute_b',steps:manifest.local_steps,supervised_tokens:manifest.expected_supervised_tokens},device);
  const update='/v2/updates/'+declared.value.update_id;
  const renew='/v2/tasks/'+manifest.task_id+'/renew';
  const run=async(name,method,route,body,id)=>{
    const r=await expect(runtime,method,route,body,id);
    samples[name].push(r.ms);
    return r.value;
  };
  for(let i=0;i<6;i++){
    await run('health','GET','/v2/health/live');
    await run('heartbeat','POST','/v2/devices/heartbeat',heartbeat(device),device);
    await run('renew','POST',renew,renewReq(),device);
    assert.equal((await run('claim','POST','/v2/tasks/claim',claim,device)).task.task_id,manifest.task_id);
    await run('device_state','GET','/v2/devices/state',undefined,device);
    assert.equal((await run('status','GET',update+'/status',undefined,device)).state,'declared');
    await sleep(90);
  }
  await sleep(1300);
  const transfers=Array.from({length:16},()=>http(runtime,'PUT',update+'/content?session_id='+device.session_id,payload,device,600,true));
  await sleep(160);
  const overload=await http(runtime,'PUT',update+'/content?session_id='+device.session_id,payload,device,0,true);
  const during=await Promise.all([
    expect(runtime,'POST','/v2/devices/heartbeat',heartbeat(device),device),
    expect(runtime,'POST',renew,renewReq(),device),
    expect(runtime,'GET','/v2/health/live'),
  ]);
  const bulk=await Promise.all(transfers);
  assert.equal(overload.status,503);
  assert.equal(bulk.filter(x=>x.status===200&&x.value.state==='uploaded').length,16);
  assert.ok(during.every(r=>r.ms<400),'control request was delayed by full transfer lanes');
  return {first_claim_ms:first.ms,control_during_bulk_ms:during.map(x=>x.ms),
    saturated_capacity:bulk.length,overflow_status:overload.status,bulk_bytes:bulk.length*payload.length,
    bulk_held_ms:600,connections_peak:runtime.connections_peak,
    endpoint:Object.fromEntries(Object.entries(samples).map(([k,v])=>[k,stats(v)]))};
}
async function limited(items,fn){
  let index=0;
  await Promise.all(Array.from({length:Math.min(items.length,FANS)},async()=>{
    while(index<items.length){const at=index++;await fn(items[at],at);}
  }));
}
async function scale(runtime,n){
  const registration=performance.now();
  const devices=[];
  for(let i=0;i<n;i++)devices.push(await register(runtime));
  const setup_ms=performance.now()-registration;
  const processAt=resource(runtime.pid??process.pid);
  const cpuAt=process.cpuUsage();
  const limits={rss:0,peak_wal_bytes:0};
  const started=performance.now();
  let offline=0,missed=0,errors=0,recovered=0;
  const renew=[],claims=[],heartbeats=[],queues=[],errorCodes={};
  for(let phase=0;phase<4;phase++){
    const due=started+phase*PERIOD;
    if(performance.now()<due)await sleep(due-performance.now());
    await limited(devices,async device=>{
      queues.push(performance.now()-due);
      try {
        const hb=await expect(runtime,'POST','/v2/devices/heartbeat',heartbeat(device),device);
        heartbeats.push(hb.ms);
        if(performance.now()-due>=PERIOD)missed++;
        const c=await expect(runtime,'POST','/v2/tasks/claim',{session_id:device.session_id},device);
        claims.push(c.ms);
        assert.equal(c.value.reason,'no_running_experiment');
      }catch(e){
        errors++;
        missed++;
        errorCodes[e.message]=(errorCodes[e.message]??0)+1;
      }
    });
    const observed=resource(runtime.pid??process.pid);
    limits.rss=Math.max(limits.rss,(observed?.rss??0)+(runtime.engine==='rust'?process.memoryUsage().rss:0));
    const wal=runtime.dbPath+'-wal';
    limits.peak_wal_bytes=Math.max(limits.peak_wal_bytes,fs.existsSync(wal)?fs.statSync(wal).size:0);
    if(limits.rss>GIB||limits.peak_wal_bytes>GIB)throw Error('laboratory resource ceiling reached');
  }
  const end=started+WINDOW;
  if(performance.now()<end)await sleep(end-performance.now());
  const actual_ms=performance.now()-started;
  const burst=performance.now();
  await limited(devices.slice(0,Math.min(n,128)),async device=>{
    device.session_id=(await expect(runtime,'POST','/v2/devices/session',{},device)).value.session_id;
    await expect(runtime,'POST','/v2/devices/heartbeat',heartbeat(device),device);
    recovered++;
  });
  const processEnd=resource(runtime.pid??process.pid);
  const cpu=process.cpuUsage(cpuAt);
  const statsResult={worker_count:n,setup_ms,actual_ms,heartbeat:stats(heartbeats),claim:stats(claims),
    renew:stats(renew),queue_wait:stats(queues),heartbeat_per_second:heartbeats.length*1000/actual_ms,
    claim_per_second:claims.length*1000/actual_ms,errors,error_codes:errorCodes,missed_heartbeats:missed,
    reconnect_recovered:recovered,reconnect_ms:performance.now()-burst,connections_peak:runtime.connections_peak,
    max_rss_bytes:limits.rss,peak_wal_bytes:limits.peak_wal_bytes,
    cpu_parent_us:cpu,cpu_backend_ms:processAt?.cpu_ms!=null&&processEnd?.cpu_ms!=null?processEnd.cpu_ms-processAt.cpu_ms:null};
  await runtime.end();
  const read=new DatabaseSync(runtime.dbPath,{readOnly:true});
  const dbAt=performance.now();
  const snapshot=read.prepare('SELECT COUNT(*) AS sessions,SUM(CASE WHEN last_heartbeat<? THEN 1 ELSE 0 END) AS offline FROM devices WHERE session_id IS NOT NULL').get(Date.now()-30_000);
  offline=snapshot.offline;
  const sqlite_ms=performance.now()-dbAt;read.close();
  return {...statsResult,active_sessions:snapshot.sessions,offline_at_final_snapshot:offline,sqlite_read_snapshot_ms:sqlite_ms};
}

try{
  if(mode!=='scale'){
    for(let i=0;i<3;i++){
      const node=await appFor('node','node-pair-'+i);
      let rust;
      try{
        rust=await appFor('rust','rust-pair-'+i);
        const payload=await seed(node,rust);
        const pair={};
        for(const runtime of i%2?[rust,node]:[node,rust])pair[runtime.engine]=await integrated(runtime,payload);
        reply.endpoint_pairs.push(pair);
      }finally{
        await Promise.allSettled([node.end(),rust?.end()]);
      }
    }
  }
  if(mode!=='endpoints'){
    for(const n of requested){
      const row={virtual_workers:n};
      reply.scalability.push(row);
      const engines=engineFilter==='both'?(n%2?['node','rust']:['rust','node']):[engineFilter];
      for(const engine of engines){
        const runtime=await appFor(engine,'scale-'+engine+'-'+n);
        try{row[engine]=await scale(runtime,n);}
        catch(error){await runtime.end().catch(()=>{});throw error;}
        fs.writeFileSync(output,JSON.stringify(reply,null,2)+'\n');
        console.log(engine,n,'virtual Workers',row[engine].heartbeat.count,'heartbeats',row[engine].errors,'errors');
      }
    }
  }
  reply.status='COMPLETE';
}catch(error){reply.status='FAIL';reply.error=error.stack;process.exitCode=1;}
finally{
  fs.writeFileSync(output,JSON.stringify(reply,null,2)+'\n');
  if(path.dirname(study)===root&&fs.realpathSync.native(study)===study)fs.rmSync(study,{recursive:true,force:true,maxRetries:3});
}
console.log(JSON.stringify({status:reply.status,endpoint_pairs:reply.endpoint_pairs.length,levels:reply.scalability.length,error:reply.error}));
