import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {performance} from 'node:perf_hooks';
import {createCoordinatorService} from '../../../compute/coordinator/service.mjs';
import {buildDataset,parseJSONL} from '../../../compute/datasets/engine.mjs';
import {createGovernor} from '../../../compute/governor/governor.mjs';
import {canonicalJSON,hashJSON,sha256} from '../../../compute/protocol/hash.mjs';
import {fedavg} from '../../../compute/protocol/aggregate.mjs';
import {getProfile} from '../../../compute/protocol/schema.mjs';
import {decode,encode} from '../../../compute/protocol/safetensors.mjs';
import {createClient,pairingString} from '../../../compute/worker/client.mjs';
import {createIdentity,fileSecretBox} from '../../../compute/worker/identity.mjs';
import {pairWithCoordinator} from '../../../compute/worker/pair.mjs';
import {createWorker} from '../../../compute/worker/worker.mjs';
import {FIXTURE,jsTokenizer} from '../../../test/compute-helpers.mjs';
import {eventually,lab} from '../rust04/lab.mjs';
import {outbox,rustWorker,sensors,testIdentity,workerConfig} from './worker-lab.mjs';

process.env.KVALAH_COMPUTE_TEST='1';
const [coordinator,workerBinary,python,output]=process.argv.slice(2);
assert.ok(coordinator&&workerBinary&&python&&output);
const base=fs.realpathSync.native(os.tmpdir());
const root=fs.mkdtempSync(path.join(base,'kvalah-rust05-'));
const profile='tiny-test-ffa-r4';
const actualReducer=process.env.KVALAH_RUST06_REDUCER==='1';
const results=[];

async function nodeWorker(home,pairing,approve){
  const starting=performance.now();
  const timings={first_heartbeat_ms:null,first_task_ms:null,heartbeat_rtt_ms:[],renew_rtt_ms:[],transfer_ms:[]};
  const timeline=async(method,route,send)=>{
    const start=performance.now();
    const reply=await send();
    const elapsed=performance.now()-start;
    if(method==='POST'&&route==='/v2/devices/heartbeat'){
      timings.first_heartbeat_ms??=performance.now()-starting;
      timings.heartbeat_rtt_ms.push(elapsed);
    }
    if(route.endsWith('/renew'))timings.renew_rtt_ms.push(elapsed);
    if(route.startsWith('/v2/artifacts/')||method==='PUT')timings.transfer_ms.push(elapsed);
    return reply;
  };
  const identity=await createIdentity(path.join(home,'ident'),fileSecretBox);
  const link=await pairWithCoordinator({pairing,identity,alias:'Node fixture'});
  await approve(identity.device_id);
  const governor=createGovernor({stateDir:home,policy:{profile:'full',gpu_target_pct:100,cpu_target_pct:50,
    only_idle:false,only_ac:false,pause_on_games:false,pause_on_local_ai:false}});
  const sample=()=>governor.setSensors({...sensors(),ram_free_bytes:8*2**30});
  governor.setEnabled(true);
  sample();
  const refresh=setInterval(sample,500);
  refresh.unref();
  const w=createWorker({stateDir:home,identity,link,governor,
    runtime:{python,backend:'mock',model_dir:'',profile_id:profile,variant_id:'mock'},
    capabilities:()=>({backend:'mock',preflight_ok:true,runtime_version:'kvalah-compute-sidecar/0.4.0',
      variants:[{profile_id:profile,variant_id:'mock',files_digest:null}]}),
    onState:s=>{if(s.state==='TRAINING')timings.first_task_ms??=performance.now()-starting;},
    makeClient:options=>{
      const c=createClient(options);
      return Object.create(c,Object.fromEntries(['get','post','put'].map(method=>[
        method,{value:(route,...args)=>timeline(method.toUpperCase(),route,()=>c[method](route,...args))}
      ])));
    }});
  w.start();
  return {id:identity.device_id,w,timings,async stop(){clearInterval(refresh);await w.stop();}};
}

function durableState(record){
  if(!record)return null;
  return {
    key:record.key,task_id:record.task?.task_id,scope:record.scope??'legacy',
    state:record.state,payload_sha256:record.payload_sha256,update_id:record.update_id??null,
    wire_state:record.result?.state??record.result?.status??null,
  };
}

function observeDrain(stateDir,started){
  const transitions=[];
  let last;
  let skipped=0;
  return {
    observe(point,worker,coordinator){
      const files=outbox(stateDir,{previous:true}).map(({record,previous})=>({
        current:durableState(record),previous:durableState(previous),
      }));
      const now=Date.now();
      const sample={
        point,ready:worker.ready,live:worker.live,phase:worker.phase,
        active_task:worker.active_task,connected:worker.connected,registration:worker.registration,
        delivery_ready:worker.delivery_ready,reason:worker.last_error,
        runtime_error:worker.runtime_error,connection_epoch:worker.connection_epoch,
        lanes:Object.fromEntries(Object.entries(worker.lanes??{}).map(([name,lane])=>[
          name,{phase:lane.phase,assignment:lane.assignment,generation:lane.generation,error:lane.last_error},
        ])),
        files,coordinator,
      };
      const key=JSON.stringify(sample);
      const timed={...sample,elapsed_ms:Math.round(performance.now()-started),
        heartbeat_age_ms:worker.last_heartbeat_at_ms==null?null:now-worker.last_heartbeat_at_ms,
        runtime_age_ms:worker.runtime_checked_at_ms==null?null:now-worker.runtime_checked_at_ms};
      if(key!==last?.key){
        if(transitions.length===32){transitions.splice(1,1);skipped++;}
        transitions.push(timed);
      }
      last={key,timed};
      return files;
    },
    report:()=>({transitions,skipped,last:last?.timed??null}),
  };
}

async function run(engine,faults,label){
  const home=path.join(root,label);
  fs.mkdirSync(home);
  const reference=createCoordinatorService({dir:path.join(home,'node')});
  const versions=[];
  let rust,node,worker,stateDir;
  const drainAck=label==='accepted-while-drained';
  let aggregateAt;
  let drainProof;
  let drainedTask;
  const checkpoints=[];
  try{
    const ds=await buildDataset({rows:parseJSONL(fs.readFileSync(FIXTURE,'utf8')).rows,
      datasetId:'rust05-'+label,revision:'1',profileId:profile,maxLength:256,tokenizer:jsTokenizer});
    const di=reference.coord.registerDataset(ds.manifest,ds.shards).id;
    const e=reference.coord.createExperiment({preset:'smoke',name:'Mixed Worker '+label,
      profile_id:profile,variants:['mock'],dataset_id:di,rounds:1,local_steps:2,
      eval:{initial:false,final:false,every:0},quorum:{mode:'all',min:2,target:2}});
    reference.coord.startExperiment(e.id);
    const parent=reference.coord.latestCheckpoint(e.id).hash;
    let pair,approve;
    let plan;
    if(engine==='rust'){
      rust=await lab(path.resolve(coordinator),path.join(home,'control'));
      const values=reference.coord.db.prepare('SELECT * FROM assignments WHERE experiment_id=? ORDER BY slot').all(e.id);
      const slots=values.map(row=>({slot:row.slot,worker:null,shard:row.rows_sha,mask_checksum:row.mask_checksum,
        row_ids:JSON.parse(row.row_ids),tokens:row.expected_tokens,steps:e.config.local_steps,
        train_indices:JSON.parse(row.row_ids).map((_,i)=>row.slot*e.config.local_steps+i)}));
      const dataset_sha256=hashJSON(ds.manifest);
      plan={id:'mixed-'+label,parent,dataset_id:di,dataset_sha256,context:e.config.max_length,
        cursor:{epoch:0,index:0},next_cursor:{epoch:0,index:4},quorum:{...e.config.quorum,min_tokens:0},slots};
      const data=[['dataset',Buffer.from(canonicalJSON(ds.manifest)),dataset_sha256],
        ['checkpoint',reference.coord.cas.get(parent),parent],
        ...slots.map(s=>['assignment',reference.coord.cas.get(s.shard),s.shard])];
      for(const [kind,bytes,digest] of data)
        assert.equal((await rust.command({op:'import',kind,content:bytes.toString('base64')})).sha256,digest);
      const {digest}=await rust.command({op:'preview',contract:plan});
      await rust.command({op:'create',plan:{id:e.id,run_id:e.run_id,config:e.config,contract:plan,
        confirmed_digest:digest,variant:'mock',model_digest:null}});
      await rust.command({op:'start',id:e.id});
      pair=async()=>pairingString({...rust,code:(await rust.command({op:'pair'})).code});
      approve=id=>rust.command({op:'approve',device:id});
    }else{
      await reference.start({bindIp:'127.0.0.1',port:0});
      pair=async()=>reference.createPairing().pairing;
      approve=id=>reference.coord.approveDevice(id);
    }
    node=await nodeWorker(path.join(home,'node-worker'),await pair(),approve);
    const keys=testIdentity();
    stateDir=path.join(home,'rust-worker-Юникод');
    const cfg=workerConfig(python,engine==='node'?'legacy':'auto');
    const started=performance.now();
    if(drainAck)drainProof=observeDrain(stateDir,started);
    worker=await rustWorker(path.resolve(workerBinary),stateDir,
      {keys,config:cfg,pairing:await pair(),fault:faults[0]});
    const processStartup=performance.now()-started;
    const preflightPause=label==='legacy-after-journal';
    if(preflightPause)await worker.command({op:'pause',value:true});
    await approve(keys.device);
    if(preflightPause){
      await worker.command({op:'admin_pause',value:false});
      const block=await eventually(async()=>{
        const s=await worker.sample();
        return s.ready&&s.phase==='PAUSED'?s:null;
      },'local pause takes precedence over administrator resume',45000);
      assert.equal(block.training_invocations,0);
      await worker.command({op:'pause',value:false});
    }
    for(const [i,point] of faults.entries()){
      const failed=await eventually(async()=>{
        const s=await worker.sample();
        return s.injected_fault===point?s:null;
      },'Rust Worker fault '+point,60000);
      versions.push(failed);
      const artifacts=outbox(stateDir);
      if(point==='before_journal'){
        assert.equal(artifacts.length,0);
      }else{
        assert.equal(artifacts.length,1);
        assert.equal(sha256(artifacts[0].bytes),artifacts[0].record.payload_sha256);
        const journal=durableState(artifacts[0].record);
        checkpoints.push({point,...journal,sha256:journal.payload_sha256});
        if(drainAck)drainProof.observe(point,failed);
        if(drainAck&&point==='after_commit'){
          assert.ok(journal.task_id,'lost ACK must name the exact durable task');
          drainedTask=journal;
        }
      }
      await worker.stop();
      if(drainAck && point==='after_commit'){
        // A drain rejects new claims with a 30 s backoff. The already accepted
        // contribution must still obtain its independent terminal status.
        await rust.command({op:'drain',device:keys.device,on:true});
      }
      worker=await rustWorker(path.resolve(workerBinary),stateDir,{keys,config:cfg,fault:faults[i+1]});
    }
    let final;
    if(rust){
      const accepted=await eventually(async()=>{
        await worker.sample();
        const state=await rust.command({op:'status',id:e.id});
        return state.round.state==='SEALING'?state:null;
      },'two accepted Rust Coordinator contributions',60000);
      assert.equal(accepted.round.accepted.length,2);
      assert.deepEqual(accepted.cursor,plan.cursor);
      if(actualReducer){
        const cas=digest=>fs.readFileSync(path.join(home,'control','coordinator','cas',digest.slice(0,2),digest));
        const updates=accepted.round.accepted.map(u=>({id:u.task_id,weight:u.weight,tensors:decode(cas(u.payload_sha)).tensors}));
        const node=fedavg(decode(cas(parent)).tensors,updates,getProfile(profile));
        const expected=encode(node.tensors,{kind:'kvalah-ffa-adapter',profile,round:'1'});
        if(drainAck){
          const contribution=accepted.round.accepted.find(value=>value.task_id===drainedTask.task_id);
          assert.deepEqual(
            [contribution?.device_id,contribution?.payload_sha],
            [keys.device,drainedTask.payload_sha256],
            'sealed round must contain the exact interrupted contribution',
          );
          await eventually(async()=>{
            const s=await worker.sample();
            const files=drainProof.observe('before-aggregate',s,contribution);
            const row=files.find(({current})=>current.key===drainedTask.key)?.current;
            return s.ready && s.phase==='IDLE' && row?.state==='accepted'
              && row.task_id===drainedTask.task_id && row.payload_sha256===drainedTask.payload_sha256;
          },'pending terminal proof before aggregate',30000);
        }
        final=await rust.command({op:'aggregate',id:e.id});
        aggregateAt=performance.now();
        assert.equal(final.round.checkpoint_hash,sha256(expected));
        assert.deepEqual(cas(final.round.checkpoint_hash),expected);
        assert.deepEqual(await rust.command({op:'aggregate',id:e.id}),final);
      }else{
        for(const stage of ['AGGREGATING','EVALUATING','COMMITTED'])
          final=await rust.command({op:'executor',id:e.id,stage,checkpoint:stage==='COMMITTED'?parent:null});
      }
      assert.deepEqual(final.cursor,plan.next_cursor);
    }else{
      final=await eventually(async()=>{
        await worker.sample();
        const state=reference.coord.status(e.id);
        return state.committed_rounds===1?state:null;
      },'one Node Coordinator commit',60000);
      const updates=reference.coord.db.prepare('SELECT count(*) n,count(DISTINCT device_id) distinct_devices FROM updates WHERE state=\'accepted\'').get();
      assert.deepEqual([updates.n,updates.distinct_devices],[2,2]);
    }
    const recovered=await eventually(async()=>{
      const state=await worker.sample();
      return state.committed===1?state:null;
    },'reopened Worker received COMMITTED',30000);
    const ackMs=aggregateAt===undefined?null:performance.now()-aggregateAt;
    if(drainAck){
      drainProof.observe('after-aggregate',recovered);
      assert.ok(ackMs!==null&&ackMs<15000,'accepted status must not wait for the 30s claim timer');
    }
    versions.push(recovered);
    const stored=outbox(stateDir);
    assert.equal(stored.length,1);
    assert.equal(stored[0].record.state,'committed');
    assert.equal(stored[0].record.meta.steps,2);
    assert.equal(versions.reduce((n,state)=>n+state.optimizer_steps,0),2);
    assert.equal(versions.reduce((n,state)=>n+state.training_invocations,0),faults.includes('before_journal')?2:1);
    assert.equal(recovered.training_invocations,faults.includes('before_journal')?1:0);
    if(faults.includes('before_journal'))assert.equal(recovered.resumed_steps,2);
    if(faults.includes('after_part'))assert.deepEqual(versions.slice(0,2).map(s=>s.chunks),[1,0]);
    assert.ok(versions.some(s=>s.renew_rtt_ms.length));
    assert.ok([0,1,2].every(phase=>versions.some(s=>s.renew_phases[phase]>0)));
    if(versions.every(s=>Math.floor(s.last_heartbeat_at_ms/86400000)===Math.floor(versions[0].last_heartbeat_at_ms/86400000)))
      assert.ok(versions.every((s,i)=>i===0||s.charged_payload_bytes>=versions[i-1].charged_payload_bytes));
    const digest=sha256(stored[0].bytes);
    assert.ok(checkpoints.every(point=>point.key===stored[0].record.key&&point.sha256===digest));
    const stock=await eventually(()=>node.w.state.metrics.tasks_accepted===1?node.w.state.metrics:null,'stock Node Worker accepted');
    assert.equal(stock.optimizer_steps,2);
    const observation={engine,label,ackMs,status:'PASS',local_pause_precedence:preflightPause,node:{training_steps:stock.optimizer_steps,
      accepted:stock.tasks_accepted,reconcile:node.w.state.outbox,timings:node.timings,metrics:stock},
      rust:{process_startup_ms:processStartup,versions,continuity:checkpoints,payload_sha256:digest,
        trained_steps:2,publish_state:stored[0].record.state,
        ...(drainProof?{drain_proof:drainProof.report()}: {})},
      result:rust?{cursor:final.cursor,round:final.round.state,executor:actualReducer?'fedavg':'synthetic',
        ...(actualReducer?{checkpoint_sha256:final.round.checkpoint_hash,oracle_equal:true}: {})}:{committed_rounds:final.committed_rounds}};
    console.log(engine,label,'mixed pair PASS');
    return observation;
  }catch(error){
    let last;
    try{last=worker&&await worker.sample();}catch{}
    let durable;
    try{
      durable=outbox(stateDir,{previous:true}).map(({record,previous})=>({
        ...durableState(record),steps:record.meta?.steps,previous:durableState(previous),
      }));
    }catch(error){durable={error:error.code??error.message};}
    return {engine,label,status:'FAIL',error:error.stack,versions,last,durable,drain_proof:drainProof?.report()};
  }finally{
    if(worker)await worker.stop().catch(()=>{});
    if(node)await node.stop().catch(()=>{});
    if(rust)await rust.stop().catch(()=>{});
    await reference.close();
  }
}

let drained;
try{
  for(const [engine,faults,label] of [
    ['node',['after_journal'],'legacy-after-journal'],
    ['rust',['after_part','after_commit'],'chunked-lost-ack'],
    ['node',['before_journal'],'checkpoint-before-journal'],
  ]){
    const item=await run(engine,faults,label);
    results.push(item);
    if(item.status!=='PASS'){console.error(item.error);break;}
  }
  if(actualReducer&&results.every(r=>r.status==='PASS')){
    drained=await run('rust',['after_part','after_commit'],'accepted-while-drained');
    if(drained.status!=='PASS')console.error(drained.error);
  }
}finally{
  const ok=results.length===3&&results.every(r=>r.status==='PASS')&&(!actualReducer||drained?.status==='PASS');
  fs.writeFileSync(output,JSON.stringify({source:process.env.KVALAH_CANDIDATE_SHA??null,
    status:ok?'PASS':'FAIL',platform:process.platform,arch:process.arch,
    scope:'pinned Node and native Rust Worker, Python mock backend, isolated HTTPS',results,drained},null,2)+'\n');
  if(path.dirname(root)===base&&fs.realpathSync.native(root)===root)
    fs.rmSync(root,{recursive:true,force:true,maxRetries:4});
  if(!ok)process.exitCode=1;
}
