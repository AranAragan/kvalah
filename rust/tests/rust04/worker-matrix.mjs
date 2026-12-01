import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {performance} from 'node:perf_hooks';
import {createCoordinatorService} from '../../../compute/coordinator/service.mjs';
import {buildDataset,parseJSONL} from '../../../compute/datasets/engine.mjs';
import {createGovernor} from '../../../compute/governor/governor.mjs';
import {canonicalJSON,hashJSON} from '../../../compute/protocol/hash.mjs';
import {pairingString,createClient} from '../../../compute/worker/client.mjs';
import {createIdentity,fileSecretBox} from '../../../compute/worker/identity.mjs';
import {pairWithCoordinator} from '../../../compute/worker/pair.mjs';
import {createWorker} from '../../../compute/worker/worker.mjs';
import {FIXTURE,jsTokenizer} from '../../../test/compute-helpers.mjs';
import {eventually,lab} from './lab.mjs';

const PROFILE='tiny-test-ffa-r4';
const [binary,python,destination]=process.argv.slice(2);
assert.ok(binary&&python&&destination,'pass the Coordinator example, CPU Python and result path');
process.env.KVALAH_COMPUTE_TEST='1';
const base=fs.realpathSync.native(os.tmpdir());
const root=fs.mkdtempSync(path.join(base,'kvalah-rust04-'));
const oracle=createCoordinatorService({dir:path.join(root,'node')});
let rust;
const workers=[];
const result={status:'RUNNING',source:process.env.KVALAH_CANDIDATE_SHA??null,
  lane:'unmodified Node Worker, mock CPU Sidecar, laboratory TLS and synthetic data',platform:process.platform};

function fixture(){
  const created=oracle.coord.createExperiment({preset:'smoke',name:'Rust 04 interoperability',
    profile_id:PROFILE,variants:['mock'],dataset_id:'rust04-synthetic@1',rounds:1,local_steps:2,
    eval:{initial:false,final:false,every:0},quorum:{mode:'all',min:2,target:2}});
  oracle.coord.startExperiment(created.id);
  const parent=oracle.coord.latestCheckpoint(created.id).hash;
  const entries=oracle.coord.db.prepare('SELECT * FROM assignments WHERE experiment_id=? ORDER BY slot').all(created.id);
  const slots=entries.map(row=>({slot:row.slot,worker:null,shard:row.rows_sha,mask_checksum:row.mask_checksum,
    row_ids:JSON.parse(row.row_ids),tokens:row.expected_tokens,steps:created.config.local_steps,
    train_indices:JSON.parse(row.row_ids).map((_,i)=>row.slot*created.config.local_steps+i)}));
  return {id:created.id,run_id:created.run_id,config:created.config,variant:'mock',model_digest:null,
    contract:{id:'rust04-smoke-round',parent,dataset_id:created.config.dataset_id,
      dataset_sha256:result.dataset_sha256,context:created.config.max_length,cursor:{epoch:0,index:0},
      next_cursor:{epoch:0,index:4},quorum:{...created.config.quorum,min_tokens:0},slots}};
}

async function worker(name,engine,linkInfo,enroll,approve){
  const home=path.join(root,name);
  fs.mkdirSync(home);
  const identity=await createIdentity(path.join(home,'id'),fileSecretBox);
  const pairing=await enroll();
  const link=await pairWithCoordinator({pairing,identity,alias:name});
  assert.equal(link.device_state,'pending');
  assert.equal(link.fingerprint,linkInfo.fingerprint);
  const pending=createClient({...linkInfo,identity});
  await assert.rejects(async()=>{
    const session=await pending.post('/v2/devices/session',{});
    await pending.post('/v2/tasks/claim',{session_id:session.session_id});
  },e=>e.code==='PENDING_APPROVAL');
  pending.close();
  await approve(identity.device_id);
  const governor=createGovernor({stateDir:home,policy:{profile:'full',gpu_target_pct:100,cpu_target_pct:50,
    only_idle:false,only_ac:false,pause_on_games:false,transfer_mode:name.endsWith('-full')?'legacy':'auto'}});
  governor.setEnabled(true);
  const probe=()=>governor.setSensors({ram_available_bytes:8*2**30,on_battery:false,game:false});
  probe();
  const reminder=setInterval(probe,1000);reminder.unref();
  const observations={rpcs:[],trainings:0,renews:0,commit_replies:0,simulated_lost_ack:0};
  const states=new Set();
  const runtime={python,backend:'mock',model_dir:'',profile_id:PROFILE,variant_id:'mock'};
  const w=createWorker({stateDir:home,identity,link,governor,runtime,
    capabilities:()=>({backend:'mock',preflight_ok:true,runtime_version:'rust04-fixture',
      variants:[{profile_id:PROFILE,variant_id:'mock',files_digest:null}]}),
    onState:state=>states.add(state.reason?state.state+':'+state.reason:state.state),
    onEvent:event=>{if(event.code==='task.started')observations.trainings++;},
    makeClient:opts=>{
      const client=createClient(opts);
      return Object.create(client,{
        post:{value:async(route,body,...rest)=>{
          const reply=await client.post(route,body,...rest);
          observations.rpcs.push(['POST',route]);
          if(route==='/v2/tasks/claim'&&reply.task&&!observations.renews){
            const t=reply.task;
            const renew=await client.post('/v2/tasks/'+t.task_id+'/renew',{session_id:body.session_id,lease_id:t.lease_id,phase:'upload'});
            assert.ok(renew.lease_expires_at>=t.lease_expires_at&&renew.lease_expires_at<=t.round_deadline_at);
            observations.renews++;
            observations.rpcs.push(['POST','/v2/tasks/'+t.task_id+'/renew']);
          }
          if(route.endsWith('/commit')){
            observations.commit_replies++;
            if(name.endsWith('-chunk')&&observations.simulated_lost_ack===0){
              observations.simulated_lost_ack++;
              throw Object.assign(Error('isolated lost commit ACK'),{code:'UNAVAILABLE',network:true});
            }
          }
          return reply;
        }},
        get:{value:async(route,...args)=>{const data=await client.get(route,...args);observations.rpcs.push(['GET',route]);return data;}},
        put:{value:async(route,...args)=>{const data=await client.put(route,...args);observations.rpcs.push(['PUT',route]);return data;}},
      });
    }
  });
  const handle={w,observations,states,identity,link,engine,async stop(){clearInterval(reminder);await w.stop();}};
  workers.push(handle);
  w.start();
  return handle;
}

try{
  const dataset=await buildDataset({rows:parseJSONL(fs.readFileSync(FIXTURE,'utf8')).rows,
    datasetId:'rust04-synthetic',revision:'1',profileId:PROFILE,maxLength:256,tokenizer:jsTokenizer});
  result.dataset_sha256=hashJSON(dataset.manifest);
  oracle.coord.registerDataset(dataset.manifest,dataset.shards);
  const info=await oracle.start({bindIp:'127.0.0.1',port:0});
  const plan=fixture();
  rust=await lab(path.resolve(binary),path.join(root,'rust'));
  const request=async(kind,hash)=>{
    const artifact=await rust.command({op:'import',kind,content:oracle.coord.cas.get(hash).toString('base64')});
    assert.equal(artifact.sha256,hash);
  };
  await request('checkpoint',plan.contract.parent);
  const registered=await rust.command({op:'import',kind:'dataset',
    content:Buffer.from(canonicalJSON(dataset.manifest)).toString('base64')});
  assert.equal(registered.sha256,result.dataset_sha256);
  for(const slot of plan.contract.slots)await request('assignment',slot.shard);
  const preview=await rust.command({op:'preview',contract:plan.contract});
  const reversed=await rust.command({op:'preview',contract:{...plan.contract,slots:[...plan.contract.slots].reverse()}});
  assert.equal(preview.digest,reversed.digest);
  const made=await rust.command({op:'create',plan:{...plan,confirmed_digest:preview.digest}});
  assert.deepEqual(made.cursor,{epoch:0,index:0});
  assert.equal(made.state,'CREATED');
  await rust.command({op:'start',id:plan.id});
  result.contract=preview.digest;
  const started=performance.now();
  const nodePair=async()=>oracle.createPairing().pairing;
  const rustPair=async()=>{
    const {code}=await rust.command({op:'pair'});
    return pairingString({...rust,code});
  };
  const approveNode=async device=>oracle.coord.approveDevice(device);
  const approveRust=async device=>rust.command({op:'approve',device});
  for(const [engine,ep,pair,approve] of [['node',info,nodePair,approveNode],['rust',rust,rustPair,approveRust]]){
    await worker(engine+'-full',engine,ep,pair,approve);
    await worker(engine+'-chunk',engine,ep,pair,approve);
  }
  const accepted=await eventually(async()=>{
    const s=await rust.command({op:'status',id:plan.id});
    return s.round.state==='SEALING'?s:null;
  },'Rust accepted both mock updates '+JSON.stringify(workers.map(w=>[w.engine,[...w.states]])));
  assert.deepEqual(accepted.cursor,{epoch:0,index:0});
  assert.equal(accepted.round.accepted.length,2);
  const executed=['AGGREGATING','EVALUATING','COMMITTED'];
  for(const stage of executed)
    await rust.command({op:'executor',id:plan.id,stage,checkpoint:stage==='COMMITTED'?plan.contract.parent:null});
  const closed=await rust.command({op:'status',id:plan.id});
  assert.deepEqual(closed.cursor,plan.contract.next_cursor);
  assert.equal(closed.round.state,'COMMITTED');
  const nodeStatus=await eventually(()=>{
    const s=oracle.coord.status(plan.id);
    return s.state==='COMPLETED'?s:null;
  },'Node reference round committed');
  assert.equal(nodeStatus.committed_rounds,1);
  await eventually(()=>workers.every(w=>w.w.state.outbox===0),'Worker outbox reconciliation',45000);
  for(const w of workers){
    assert.equal(w.observations.renews,1);
    assert.ok(w.observations.commit_replies>=1);
    assert.equal(w.w.state.metrics.tasks_accepted,1);
    assert.equal(w.w.state.metrics.optimizer_steps,2);
    assert.ok(w.observations.rpcs.some(([,url])=>url.startsWith('/v2/artifacts/')));
    if(w.link.endpoint===rust.endpoint){
      const device=await rust.command({op:'device',device:w.identity.device_id});
      assert.equal(device.state,'active');
      assert.equal(device.capabilities.backend,'mock');
      assert.ok(device.heartbeat_age_ms<30000);
    }
  }
  for(const engine of ['node','rust']){
    const [full,chunk]=workers.filter(w=>w.engine===engine);
    assert.ok(full.observations.rpcs.some(([method,url])=>method==='PUT'&&url.includes('/content')));
    assert.ok(chunk.observations.rpcs.some(([method,url])=>method==='PUT'&&url.includes('/parts/')));
    assert.ok(chunk.observations.rpcs.some(([method,url])=>method==='POST'&&url.endsWith('/transfer/complete')));
    assert.equal(chunk.observations.simulated_lost_ack,1);
  }
  result.duration_ms=performance.now()-started;
  result.workers=workers.map(w=>({engine:w.engine,metrics:w.w.state.metrics,...w.observations,
    rpcs:w.observations.rpcs.map(([method,url])=>[method,url.replace(/(task|upd)-[a-f0-9-]+/g,'$1-{id}').replace(/[a-f0-9]{64}/g,'{sha256}')])}));
  result.cursor={accepted:accepted.cursor,committed:closed.cursor};
  result.synthetic_executor={stages:executed,checkpoint:'verified parent bytes used as a test outcome',validation_quality:'NOT RUN'};
  result.status='PASS';
}catch(error){
  result.status='FAIL';
  result.error=error.stack;
  result.states=workers.map(w=>({engine:w.engine,states:[...w.states],observations:w.observations}));
  process.exitCode=1;
}finally{
  await Promise.allSettled(workers.map(w=>w.stop()));
  await rust?.stop().catch(()=>{});
  await oracle.close();
  fs.writeFileSync(destination,JSON.stringify(result,null,2)+'\n');
  if(path.dirname(root)===base&&fs.realpathSync.native(root)===root)fs.rmSync(root,{recursive:true,force:true,maxRetries:3});
}
console.log(JSON.stringify({status:result.status,workers:result.workers?.length,error:result.error}));
