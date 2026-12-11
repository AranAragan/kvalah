import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs/promises';
import {createServer} from 'node:net';
import os from 'node:os';
import path from 'node:path';
import {pairingString} from '../../../compute/worker/client.mjs';
import {eventually,keys,lab} from '../rust04/lab.mjs';
import {sensors,testIdentity} from '../rust05/worker-lab.mjs';
import {startNative} from '../rust07completion/http-client.mjs';

const [desktop,coordinator,output]=process.argv.slice(2);
assert.ok(desktop&&coordinator&&output);
const root=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-participation-recovery-'));
const data=path.join(root,'desktop');
const identity=keys(),worker=testIdentity();
const env={KVALAH_NATIVE_COMPUTE_FIXTURE:'1',CUDA_VISIBLE_DEVICES:'-1'};
const limit=250;
const durations={};
const route='/api/compute/v2/';
let a,b,app,blackhole,socket;
const open=()=>startNative(desktop,{data,env});
const pair=async (server)=>pairingString({...server,code:(await server.command({op:'pair'})).code});
const api=async (name,input,code)=>{
  const reply=await app.api(route+name,input);
  if(code)assert.equal(reply.body.code,code,JSON.stringify(reply.body));
  else assert.equal(reply.status,200,JSON.stringify(reply.body));
  return reply.body;
};
const storage=[];
async function storageDelivery(server,label){
  const file=path.join(root,label+'.bin');
  const bytes=Buffer.from('retained Storage consent: '+label);
  await fs.writeFile(file,bytes);
  await eventually(async()=> (await server.command({op:'device',device:worker.device})).capabilities?.storage_delivery_v1===true,
    'Storage capability after '+label);
  const info=await server.command({op:'storage_publish',file,chunk_bytes:256*1024});
  const job=await server.command({op:'storage_enqueue',device:worker.device,artifact:info.artifact,layout:info.layout,
    window:{grant_ms:13000,lease_ms:22000,job_ms:60000}});
  await eventually(async()=> (await server.command({op:'storage_status',id:job.id})).state==='completed','signed Storage commit: '+label);
  assert.equal(info.artifact,createHash('sha256').update(bytes).digest('hex'));
  storage.push({label,bytes:bytes.length,sha256:info.artifact});
}

try {
  await fs.mkdir(data);
  await fs.mkdir(path.join(root,'workspace'));
  await fs.writeFile(path.join(data,'compute-rust-fixture.json'),JSON.stringify({
    format:'kvalah-desktop-cpu-fixture/1',...identity,worker:{
      device:worker.device,signer:worker.pkcs8,python:'',sensors:{...sensors(),idle_s:1000},
    },
  }));
  a=await lab(coordinator,path.join(root,'a'),{identity});
  app=await open();
  await api('feature',{enabled:true});
  const aInvite=await pair(a);
  const original=await api('link/pair',{pairing:aInvite});
  assert.equal(original.link.project_id,identity.project);
  await api('consent/accept',{project_id:identity.project,text_revision:original.consent.text.text_revision,compute:false,storage_delivery:true});
  await a.command({op:'approve',device:worker.device});
  await eventually(async()=> (await api('state')).link.device_state==='active','active first link');
  const same=await api('link/pair',{pairing:aInvite,replace:true});
  assert.equal(same.link.device_state,'active');
  assert.equal(same.consent.current.project_id,identity.project);
  await api('link/forget',{});
  const restored=await api('link/pair',{pairing:aInvite});
  assert.equal(restored.consent.current.project_id,identity.project);
  await api('participation',{enabled:true});
  await storageDelivery(a,'forget-a-return-a');

  b=await lab(coordinator,path.join(root,'b'));
  const bInvite=await pair(b);
  const other=await api('link/pair',{pairing:bInvite,replace:true});
  assert.equal(other.consent.current,null);
  assert.equal(other.participation,false);
  await api('link/pair',{pairing:aInvite,replace:true});
  await api('participation',{enabled:true});
  await storageDelivery(a,'a-switch-b-return-a');

  blackhole=createServer();
  blackhole.listen(0,'127.0.0.1');
  await once(blackhole,'listening');
  const arrived=once(blackhole,'connection').then(([peer])=>{socket=peer;});
  const blocked=new URL(aInvite);
  blocked.searchParams.set('e',`https://127.0.0.1:${blackhole.address().port}`);
  const pending=api('link/pair',{pairing:blocked.href,replace:true},'STOPPED');
  await arrived;
  for(const [name,input] of [['state',undefined],['pause',{}],['consent/revoke',{}]]) {
    const start=performance.now();
    const current=await api(name,input);
    durations[name]=performance.now()-start;
    assert.ok(durations[name]<=limit,`${name} took ${durations[name]} ms`);
    assert.equal(current.link.project_id,identity.project);
  }
  await pending;
  assert.equal((await api('state')).consent.current,null);
  socket.destroy();
  await new Promise(resolve=>blackhole.close(resolve));
  blackhole=null;

  const invalid=new URL(bInvite);
  invalid.searchParams.set('fp','00'.repeat(32));
  await api('link/pair',{pairing:invalid.href,replace:true},'UNAUTHORIZED');
  assert.equal((await api('state')).link.project_id,identity.project);
  await api('link/pair',{pairing:bInvite},'INVITE_REPLACE');
  const replaced=await api('link/pair',{pairing:bInvite,replace:true});
  assert.equal(replaced.link.project_id,b.identity.project);
  assert.equal(replaced.consent.current,null);
  assert.equal(replaced.participation,false);
  const profiles=(await fs.readdir(data)).filter(name=>/^compute-rust-worker-[a-f0-9]{64}$/.test(name));
  assert.equal(profiles.length,2);
  const enrollments=await Promise.all(profiles.map(async name=>JSON.parse(
    await fs.readFile(path.join(data,name,'worker-enrollment.json'),'utf8'))));
  assert.deepEqual(new Set(enrollments.map(link=>link.project)),new Set([identity.project,b.identity.project]));
  await app.stop();
  app=await open();
  assert.equal((await api('state')).link.project_id,b.identity.project);
  await api('consent/accept',{project_id:b.identity.project,text_revision:replaced.consent.text.text_revision,
    compute:false,storage_delivery:true});
  const originalB=b;
  const port=Number(new URL(b.endpoint).port);
  const nextIdentity={...keys(),project:b.identity.project,cert:b.identity.cert,key:b.identity.key};
  await b.stop();
  b=await lab(coordinator,path.join(root,'changed-signer'),{identity:nextIdentity,port});
  assert.equal(b.endpoint,originalB.endpoint);
  const changedSigner=await pair(b);
  await api('link/pair',{pairing:changedSigner},'INVITE_REPLACE');
  const replacedSigner=await api('link/pair',{pairing:changedSigner,replace:true});
  assert.equal(replacedSigner.consent.current,null);
  assert.equal(replacedSigner.participation,false);
  await api('link/forget',{});
  assert.equal((await api('state')).link,null);
  assert.equal((await api('link/pair',{pairing:aInvite})).link.project_id,identity.project);

  await fs.writeFile(output,JSON.stringify({status:'PASS',platform:process.platform,
    desktop_sha256:createHash('sha256').update(await fs.readFile(desktop)).digest('hex'),
    revision:process.env.KVALAH_CANDIDATE_SHA??null,control_limit_ms:limit,control_latency_ms:durations,
    same_invitation:true,cancelled_blackholed_pairing:true,invalid_pin_kept_old_link:true,
    authority_scopes:3,replace:true,reopen:true,same_endpoint_and_pin_changed_signer:true,
    forget_then_previous_authority:true,storage_without_desktop_restart:storage},null,2)+'\n');
} finally {
  socket?.destroy();
  if(blackhole)await new Promise(resolve=>blackhole.close(resolve));
  await app?.stop();
  await a?.stop();
  await b?.stop();
  await fs.rm(root,{force:true,recursive:true});
}
