// © 2026 Enver Abdullaev. Kvalah Source Available License 1.0.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import {pairingString} from '../../../compute/worker/client.mjs';
import {tempDir} from '../../../test/helpers.mjs';
import {eventually,keys,lab} from '../rust04/lab.mjs';
import {testIdentity} from '../rust05/worker-lab.mjs';
import {createFixtureHost,freeDiscoveryPort,startNative} from '../rust07completion/http-client.mjs';

const [desktop,coordinator,output]=process.argv.slice(2);
const root=await tempDir('kvalah-desktop-transfer-only-');
const data=path.join(root,'data');
const authority=await createFixtureHost(root);
await fs.mkdir(data);
await fs.mkdir(path.join(root,'workspace'));
const identity=keys(), worker=testIdentity();
await fs.writeFile(path.join(data,'compute-rust-fixture.json'),JSON.stringify({
  format:'kvalah-desktop-cpu-fixture/1',...identity,worker:{
    device:worker.device,signer:worker.pkcs8,python:path.join(root,'missing-python'),
    sensors:{on_battery:false,game:false,idle_s:900,memory_pressure:'normal',ram_available_bytes:2**32},
  },
}),{mode:0o600});
const coo=await lab(coordinator,path.join(root,'coordinator'),{identity});
let app;
const open=async()=>{
  app=await startNative(desktop,{data,env:{KVALAH_LAB_AUTHORITY_DIR:authority,KVALAH_NATIVE_COMPUTE_FIXTURE:'1',
    KVALAH_PEER_BIND:'127.0.0.1',KVALAH_DISCOVERY_PORT:String(await freeDiscoveryPort())}});
};
const call=async(route,body)=>{
  const reply=await app.api('/api/compute/v2/'+route,body);
  assert.equal(reply.status,200,JSON.stringify(reply.body));
  return reply.body;
};
const enqueue=async(n)=>{
  const file=path.join(root,`synthetic-${n}`);
  const bytes=Buffer.alloc(384*1024,n);
  await fs.writeFile(file,bytes);
  const artifact=await coo.command({op:'storage_publish',file,chunk_bytes:256*1024});
  assert.equal(artifact.artifact,createHash('sha256').update(bytes).digest('hex'));
  const job=await coo.command({op:'storage_enqueue',device:worker.device,artifact:artifact.artifact,layout:artifact.layout,
    window:{grant_ms:13000,lease_ms:22000,job_ms:60000}});
  return {id:job.id,sha256:artifact.artifact};
};
const device=()=>coo.command({op:'device',device:worker.device});
const ready=()=>eventually(async()=>{
  const state=await call('state');
  if(!state.worker?.transfer_ready)return false;
  assert.equal(state.worker.compute_ready,false);
  assert.equal(state.worker.runtime_ready,false);
  assert.equal(state.runtime,null);
  assert.equal(state.model,null);
  assert.equal(state.worker.training_invocations,0);
  assert.equal(state.worker.device_id,worker.device);
  return state.worker;
},'Desktop worker transfer-ready without Python or the model');
const committed=async task=>{
  await eventually(async()=> (await coo.command({op:'storage_status',id:task.id})).state==='completed','signed Storage commit');
  return task;
};
try{
  await open();
  await call('feature',{enabled:true});
  const {code}=await coo.command({op:'pair'});
  const paired=await call('link/pair',{pairing:pairingString({...coo,code})});
  await coo.command({op:'approve',device:worker.device});
  await call('link/refresh',{});
  assert.equal((await device()).capabilities.storage_delivery_v1,undefined);
  const text=paired.consent.text;
  await call('consent/accept',{text_revision:text.text_revision,project_id:text.project_id,
    prepare:false,storage_delivery:true,compute:false});
  await ready();
  const first=await committed(await enqueue(1));
  await app.stop();
  app=null;
  const second=await enqueue(2);
  await open();
  await ready();
  await committed(second);
  await call('consent/revoke',{});
  await eventually(async()=> (await device()).capabilities.storage_delivery_v1!==true,'Storage capability withdrawn');
  const state=await call('state');
  assert.equal(state.worker.transfer_ready,false);
  assert.equal(state.link.device_id,worker.device);
  await call('consent/accept',{text_revision:text.text_revision,project_id:text.project_id,
    prepare:false,storage_delivery:true,compute:false});
  await ready();
  const afterReaccept=await committed(await enqueue(3));
  await fs.writeFile(output,JSON.stringify({
    status:'PASS',environment:'isolated Native Desktop and signed loopback Coordinator',
    files:[first,second,afterReaccept],opt_in:true,retained_registration:true,reopen_without_bootstrap:true,
    python_configured:false,optimizer_steps:0,capability_withdrawn:true,accepted_again_on_same_profile:true,
  },null,2)+'\n');
}finally{
  await app?.stop();
  await coo.stop();
  await fs.rm(root,{recursive:true,force:true});
}
