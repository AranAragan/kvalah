import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {createCoordinator} from '../../../compute/coordinator/coordinator.mjs';
import {createCoordinatorService} from '../../../compute/coordinator/service.mjs';
import {buildDataset,parseJSONL} from '../../../compute/datasets/engine.mjs';
import {canonicalJSON,hashJSON,sha256} from '../../../compute/protocol/hash.mjs';
import {getProfile,schemaHash} from '../../../compute/protocol/schema.mjs';
import {verifyJSON} from '../../../compute/protocol/sign.mjs';
import {PINNED} from '../../../compute/registry.mjs';
import {pairingString} from '../../../compute/worker/client.mjs';
import {FIXTURE,jsTokenizer} from '../../../test/compute-helpers.mjs';
import {eventually,lab} from '../rust04/lab.mjs';
import {rustWorker,sensors,testIdentity,workerConfig} from '../rust05/worker-lab.mjs';

const [coordinatorBinary,workerBinary,python,output,privateBind]=process.argv.slice(2);
assert.ok(coordinatorBinary&&workerBinary&&python&&output);
const bindIp=privateBind??'127.0.0.1';
const temp=fs.realpathSync.native(os.tmpdir());
const root=fs.mkdtempSync(path.join(temp,'kvalah-rust06-eval-matrix-'));
const gb=2**30, profile='ministral3b-ffa-r8-v1', pin=PINNED[profile]['cuda-nf4'];
const model=sha256('RUST-06 fixture model registry identity');
const proof=sha256('RUST-06 fixture tokenizer file');
const tokenizer=createHash('sha256').update('tekken.json\0').update(Buffer.from(proof,'hex')).digest('hex');
const result=[];
const firstMetadataOnly=process.env.KVALAH_EVAL_FIRST_METADATA_ONLY==='1';

async function catalog(coord, label){
  const built=await buildDataset({rows:parseJSONL(fs.readFileSync(FIXTURE,'utf8')).rows,
    datasetId:'rust06-fixture-'+label,revision:'1',profileId:profile,maxLength:256,
    tokenizer:async(...args)=>({...await jsTokenizer(...args),tokenizer_hash:tokenizer})});
  const {id}=coord.registerDataset(built.manifest,built.shards);
  const out=[{path:'synthetic-model.tensor',size:32,sha256:sha256('RUST-06 fixture output')}];
  const conversion={format:'kvalah-mlx-conversion/1',profile_id:profile,variant_id:'mlx-4bit',files_digest:hashJSON(out),
    schema_hash:schemaHash(getProfile(profile)),source:{status:'official_revision_verified',repo:pin.source_repo,revision:pin.source_revision,
      files:[{path:'tekken.json',sha256:proof}]},conversion:{status:'local_attestation',publisher_signed:false,admin_reviewed:true,output_files:out,
      quantization:{mode:'affine',bits:4,group_size:64}}};
  coord.registerVariant({profile_id:profile,variant_id:'cuda-nf4',files_digest:model,provenance:'verified',
    manifest:{pinned:pin,provenance_check:{verified:true,repo:pin.source_repo,revision:pin.source_revision},
      architecture:{hidden_size:3072,intermediate_size:8192,vocab_size:32000},total_bytes:1_000_000_000}});
  coord.db.prepare('INSERT INTO model_variants VALUES (?,?,?,?,?,?)').run(profile,'mlx-4bit',conversion.files_digest,
    'locally_attested',canonicalJSON({local_conversion:conversion}),1);
  return {id,hash:hashJSON(built.manifest),tokens:built.manifest.tokens_by_split.test.supervised};
}

async function run(engine){
  const directory=path.join(root,engine), coordinator=path.join(directory,'coord');
  fs.mkdirSync(directory);
  let worker, rust, node, dataset, admin;
  let clockOffset=0;
  const keys=testIdentity(), workerDir=path.join(directory,'worker');
  const config=workerConfig(python);
  config.storage_opt_in=engine==='Rust';
  config.capacity={...config.capacity,ram_bytes:10*gb,vram_bytes:8*gb,gpu_slots:1};
  const sample=()=>({...sensors(),ram_available_bytes:10*gb,vram_total_bytes:12*gb,vram_used_bytes:4*gb,temperature_c:52});
  try{
    if(engine==='Rust'){
      const initial=await lab(path.resolve(coordinatorBinary),coordinator);
      await initial.stop();
      const seed=createCoordinator({dir:path.join(coordinator,'coordinator')});
      try{dataset=await catalog(seed,engine.toLowerCase());}finally{seed.close();}
      rust=await lab(path.resolve(coordinatorBinary),coordinator,{mode:'open',
        identity:{...initial.identity,...(privateBind?{bind_ip:privateBind}:{})},adjustable_time:true});
      await rust.command({op:'enable_evaluation'});
      admin={pair:async()=>pairingString({...rust,code:(await rust.command({op:'pair'})).code}),
        approve:()=>rust.command({op:'approve',device:keys.device}),
        start:request=>rust.command({op:'start_evaluation',request}),
        snapshot:id=>rust.command({op:'evaluation_evidence',id}),
        expire:async expiry=>{
          await rust.command({op:'clock',at:expiry+1});
          await rust.command({op:'tick'});
        },
        resetClock:()=>rust.command({op:'clock',at:0}),
        trust:id=>rust.command({op:'trust_evaluation_calibration',id,trusted:true}),
        cancel:(run,assignment)=>rust.command({op:'control_evaluation',id:assignment,device:keys.device,action:'cancel'})};
    } else {
      node=createCoordinatorService({dir:path.join(coordinator,'coordinator'),now:()=>Date.now()+clockOffset});
      dataset=await catalog(node.coord,engine.toLowerCase());
      await node.start({bindIp,port:0});
      admin={pair:()=>node.createPairing().pairing,approve:()=>node.coord.approveDevice(keys.device),
        start:request=>node.remoteEvaluationStart(request),snapshot:id=>node.remoteEvaluationExport({id}),
        expire:expiry=>{clockOffset=expiry-Date.now()+1;},
        resetClock:()=>{clockOffset=0;},
        trust:id=>node.remoteEvaluationTrust({id,trusted:true}),cancel:run=>node.remoteEvaluationCancel({id:run})};
    }
    const runtime={protocol:1,backend:'cuda',fingerprint:sha256('RUST-06 synthetic protocol discriminator'),
      runtime:{os:process.platform,os_version:'fixture',python:'3.12.10',mlx:null,torch:'synthetic-fixture',sidecar:'0.4.0',kvalah:config.app_version}};
    const evaluationFixture={model,source_repo:pin.source_repo,source_revision:pin.source_revision,dataset:dataset.hash,runtime};
    const binary=path.resolve(workerBinary);
    worker=await rustWorker(binary,workerDir,{keys,config,pairing:await admin.pair(),evaluationFixture,sample,fault:firstMetadataOnly?'evaluation_before_metadata':'after_commit'});
    await admin.approve();
    const request={device_id:keys.device,backend:'cuda',dataset_id:dataset.id,evaluation_mode:'bare'};
    async function start(extra){
      let lastError, lastStatus;
      try{
        return await eventually(async()=>{
          const status=await worker.sample();
          lastStatus={ready:status.ready,connected:status.connected,registration:status.registration,
            runtime_error:status.runtime_error,phase:status.phase,lanes:status.lanes,python_pid:status.python_pid};
          if(!status.ready)return null;
          try{return await admin.start({...request,...extra});}
          catch(error){lastError=error;return null;}
        },'Coordinator starts admitted evaluation',30000);
      }catch(error){
        throw new Error((lastError?.stack??error.message)+' '+JSON.stringify({lastStatus,diagnostics:worker.diagnostics()}));
      }
    }
    if(firstMetadataOnly){
      const run=await start({operation:'preflight',split:'validation'});
      const fault=await eventually(async()=>{
        const state=await worker.sample();
        return state.injected_fault==='evaluation_before_metadata'&&state;
      },'sealed result prior to first metadata file',30000);
      assert.equal(fault.evaluation_invocations,1);
      const folder=path.join(workerDir,'fusion-evaluation-outbox','evaluation-reservation');
      assert.ok(!fs.existsSync(path.join(folder,'meta.json')));
      assert.ok(!fs.existsSync(path.join(folder,'previous.json')));
      const journal=fs.readFileSync(path.join(folder,'receipt-journal.bin'));
      assert.equal(journal.toString('ascii',0,8),'KC2EDON1');
      const offset=48+journal.readUInt32BE(8);
      const bytes=journal.subarray(offset,offset+journal.readUInt32BE(12));
      const receipt=JSON.parse(bytes);
      const staged=await admin.snapshot(run.id);
      assert.equal(staged.attempts.length,1);
      assert.equal(staged.attempts[0].status,'LEASED');
      assert.ok(verifyJSON(staged.worker_signing_key,receipt.record,receipt.signature));
      await worker.stop();
      const deliveryOnly={...config,python:'',python_root:'',evaluation_delivery_opt_in:true};
      worker=await rustWorker(binary,workerDir,{keys,config:deliveryOnly,sample,fault:'after_commit'});
      await eventually(async()=>{
        const state=await worker.sample();
        assert.equal(state.evaluation_invocations,0);
        assert.equal(state.python_pid,null);
        return state.injected_fault==='after_commit';
      },'recovered receipt reaches the Coordinator, ACK lost',20000);
      const committed=await admin.snapshot(run.id);
      assert.equal(committed.attempts.length,1);
      assert.equal(committed.attempts[0].receipt_sha256,sha256(bytes));
      await worker.stop();
      worker=await rustWorker(binary,workerDir,{keys,config:deliveryOnly,sample});
      await eventually(async()=>{
        const state=await worker.sample();
        assert.equal(state.evaluation_invocations,0);
        assert.equal(state.python_pid,null);
        return state.committed===1;
      },'second reopen acknowledges the receipt without evaluating',20000);
      await worker.stop();
      worker=await rustWorker(binary,workerDir,{keys,config,evaluationFixture,sample});
      await admin.trust(committed.run.result.calibration_id);
      const next=await start({operation:'evaluate',split:'validation'});
      await eventually(async()=>(await admin.snapshot(next.id)).run.status==='COMPLETE','next assignment after ACK replay',30000);
      const after=await worker.sample();
      assert.equal(after.evaluation_invocations,1);
      result.push({status:'PASS',mode:'signed HTTPS, synthetic executor; no hardware claim',
        assignment:staged.attempts[0].assignment,receipt,receipt_sha256:sha256(bytes),
        worker_signing_key:staged.worker_signing_key,coordinator_signing_key:staged.coordinator_signing_key,
        executor_invocations:[fault.evaluation_invocations,0,0,after.evaluation_invocations],recovered_without_python:true,attempts:committed.attempts.length});
      return;
    }
    const preflight=await start({operation:'preflight',split:'validation'});
    await eventually(async()=>{
      const state=await worker.sample();
      return state.injected_fault==='after_commit' || null;
    },'durable preflight after Coordinator commit before local ACK',30000);
    const pre=await admin.snapshot(preflight.id);
    const calibration=pre.run.result.calibration_id;
    assert.equal(pre.run.result.status,'CALIBRATED');
    assert.equal(pre.attempts.length,1);
    const pending=path.join(workerDir,'fusion-evaluation-outbox');
    const names=fs.readdirSync(pending).filter(name=>/^[a-f0-9]{64}$/.test(name));
    assert.equal(names.length,1);
    const meta=()=>JSON.parse(fs.readFileSync(path.join(pending,names[0],'meta.json'),'utf8'));
    const before=meta();
    assert.equal(before.state,'pending');
    assert.equal(before.payload_sha256,pre.attempts[0].receipt_sha256);
    const bytes=fs.readFileSync(path.join(pending,names[0],'update.safetensors'));
    const persisted=JSON.parse(bytes);
    assert.equal(sha256(bytes),before.payload_sha256);
    assert.ok(verifyJSON(pre.worker_signing_key,persisted.record,persisted.signature));
    await worker.stop();
    const storageCoexistence=[];
    async function verifyStorage(preflightOk,tag){
      const device=await eventually(async()=>{
        const current=await rust.command({op:'device',device:keys.device});
        return current.capabilities?.storage_delivery_v1===true&&
          current.capabilities?.fusion_evaluation_v1===preflightOk&&current;
      },`signed Storage and Evaluation heartbeat (${tag})`);
      assert.equal(device.capabilities.preflight_ok,preflightOk);
      const file=path.join(directory,`storage-${tag}`);
      fs.writeFileSync(file,Buffer.alloc(64*1024,preflightOk?2:1));
      const artifact=await rust.command({op:'storage_publish',file,chunk_bytes:256*1024});
      const task=await rust.command({op:'storage_enqueue',device:keys.device,artifact:artifact.artifact,layout:artifact.layout,
        window:{grant_ms:13000,lease_ms:22000,job_ms:60000}});
      await eventually(async()=> (await rust.command({op:'storage_status',id:task.id})).state==='completed',`Storage commit (${tag})`);
      storageCoexistence.push({tag,preflight_ok:preflightOk,sha256:artifact.artifact});
    }
    if(privateBind&&rust){
      const identity=rust.identity,port=Number(new URL(rust.endpoint).port);
      await rust.crash();
      rust=await lab(path.resolve(coordinatorBinary),coordinator,{mode:'open',identity,port,adjustable_time:true});
      await rust.command({op:'enable_evaluation'});
    }
    if(rust){
      worker=await rustWorker(binary,workerDir,{keys,config:{...config,python:''},evaluationFixture,sample});
      await verifyStorage(false,'evaluation-unready');
      await worker.stop();
    }
    worker=await rustWorker(binary,workerDir,{keys,config,evaluationFixture,sample});
    await eventually(async()=>{
      const s=await worker.sample();
      return s.committed===1 && meta().state==='committed';
    },'Rust Worker reconciles committed preflight using a replacement session',30000);
    if(rust)await verifyStorage(true,'evaluation-recovered');
    assert.equal((await admin.snapshot(preflight.id)).attempts.length,1);
    assert.ok((await admin.trust(calibration)).trusted_at);
    const holdout=await start({operation:'evaluate',split:'test'});
    let last;
    const observed=await eventually(async()=>{
      const status=await worker.sample();
      const e=await admin.snapshot(holdout.id);
      last={status:e.run.status,reason:e.run.reason,phase:status.phase,code:status.last_error,attempts:e.attempts.map(x=>x.status)};
      if(e.run.status==='COMPLETE')return e;
      if(['FAILED','RESTART_REQUIRED','CANCELLED'].includes(e.run.status)){
        throw new Error(JSON.stringify({...last,diagnostics:worker.diagnostics()}));
      }
      return null;
    },`held-out Test on ${engine} Coordinator`,30000).catch(error=>{throw Error(`${error.message} ${JSON.stringify(last)}`);});
    assert.equal(observed.attempts.length,1);
    const {assignment,receipt,receipt_sha256}=observed.attempts[0];
    assert.ok(verifyJSON(observed.coordinator_signing_key,assignment.manifest,assignment.signature));
    assert.ok(verifyJSON(observed.worker_signing_key,receipt.record,receipt.signature));
    assert.equal(hashJSON(receipt),receipt_sha256);
    assert.equal(assignment.manifest.memory_requirements.calibration_id,calibration);
    assert.equal(assignment.manifest.split,'test');
    assert.equal(Object.hasOwn(receipt.record,'validation_sha256'),Object.hasOwn(assignment.manifest,'validation_sha256'));
    assert.equal(receipt.record.rows_sha256,assignment.manifest.rows_sha256);
    assert.equal(observed.run.result.passes[0].nll,2);
    assert.equal(observed.run.result.passes[0].supervised_tokens,dataset.tokens);
    await worker.stop();
    worker=await rustWorker(binary,workerDir,{keys,config,evaluationFixture,sample,fault:'after_journal'});
    const cancelled=await start({operation:'evaluate',split:'test'});
    const stopped=await eventually(async()=>{
      const state=await worker.sample();
      return state.injected_fault==='after_journal'&&state;
    },'durable Evaluation receipt before its cancelled delivery',30000);
    const journal=fs.readdirSync(pending).filter(name=>/^[a-f0-9]{64}$/.test(name)).map(name=>path.join(pending,name,'meta.json')).find(file=>{
      const entry=JSON.parse(fs.readFileSync(file,'utf8'));
      return entry.evaluation_id===cancelled.id&&entry.state==='pending';
    });
    assert.ok(journal);
    const entry=JSON.parse(fs.readFileSync(journal,'utf8'));
    await worker.crash();
    await admin.cancel(cancelled.id,entry.task.task_id);
    worker=await rustWorker(binary,workerDir,{keys,config,evaluationFixture,sample});
    await eventually(async()=>{
      const state=await worker.sample();
      const record=JSON.parse(fs.readFileSync(journal,'utf8'));
      if(record.state!=='cancelled')return null;
      assert.equal(record.result.assignment_id,entry.task.task_id);
      assert.equal(record.result.evaluation_id,cancelled.id);
      assert.equal(record.payload_sha256,entry.payload_sha256);
      assert.equal(state.charged_payload_bytes,stopped.charged_payload_bytes);
      const original=fs.readFileSync(path.join(path.dirname(journal),'update.safetensors'));
      assert.equal(sha256(original),entry.payload_sha256);
      return true;
    },'authenticated CANCELLED retires the receipt without charging a POST',15000);
    const next=await start({operation:'evaluate',split:'test'});
    await eventually(async()=> (await admin.snapshot(next.id)).run.status==='COMPLETE','valid next Evaluation after terminal head',30000);
    await worker.stop();
    worker=await rustWorker(binary,workerDir,{keys,config,evaluationFixture,sample,fault:'after_journal'});
    const interrupted=await start({operation:'evaluate',split:'test'});
    const undelivered=await eventually(async()=>{
      const state=await worker.sample();
      return state.injected_fault==='after_journal'&&state;
    },'controlled Evaluation journal before lease expiry',30000);
    const source=await admin.snapshot(interrupted.id);
    const manifest=source.attempts[0].assignment.manifest;
    const filename=fs.readdirSync(pending).filter(name=>/^[a-f0-9]{64}$/.test(name)).map(name=>path.join(pending,name,'meta.json')).find(file=>{
      const entry=JSON.parse(fs.readFileSync(file,'utf8'));
      return entry.evaluation_id===interrupted.id&&entry.state==='pending';
    });
    assert.ok(filename);
    const unacknowledged=JSON.parse(fs.readFileSync(filename,'utf8'));
    const receiptFile=path.join(path.dirname(filename),'update.safetensors');
    const original=fs.readFileSync(receiptFile);
    await worker.crash();
    await admin.expire(manifest.expiration);
    const restarted=await eventually(async()=>{
      const state=await admin.snapshot(interrupted.id);
      return state.run.status==='RESTART_REQUIRED'&&state;
    },'Coordinator tick retires the controlled assignment',15000);
    assert.equal(restarted.attempts[0].status,'RESTART_REQUIRED');
    await admin.resetClock();
    const wrongGeneration={...unacknowledged,assignment_binding:{...unacknowledged.assignment_binding,generation:manifest.lease_expires_at+1}};
    fs.writeFileSync(filename,JSON.stringify(wrongGeneration));
    worker=await rustWorker(binary,workerDir,{keys,config,evaluationFixture,sample});
    await eventually(async()=>{
      const state=await worker.sample();
      if(state.last_error!=='FORBIDDEN_SCOPE')return null;
      assert.equal(state.charged_payload_bytes,undelivered.charged_payload_bytes);
      assert.equal(JSON.parse(fs.readFileSync(filename,'utf8')).state,'pending');
      return true;
    },'signed restart for a different generation leaves the journal pending',15000);
    await worker.stop();
    fs.writeFileSync(filename,JSON.stringify(unacknowledged));
    worker=await rustWorker(binary,workerDir,{keys,config,evaluationFixture,sample});
    const closed=await eventually(async()=>{
      const state=await worker.sample();
      const entry=JSON.parse(fs.readFileSync(filename,'utf8'));
      if(entry.state!=='restart_required')return null;
      assert.equal(state.charged_payload_bytes,undelivered.charged_payload_bytes);
      assert.equal(state.committed,0);
      assert.deepEqual(fs.readFileSync(receiptFile),original);
      assert.equal(entry.payload_sha256,unacknowledged.payload_sha256);
      const {retirement}=entry.result;
      assert.ok(verifyJSON(restarted.coordinator_signing_key,retirement.manifest,retirement.signature));
      assert.equal(retirement.manifest.device_id,keys.device);
      assert.equal(retirement.manifest.assignment_id,manifest.assignment_id);
      assert.equal(retirement.manifest.assignment_generation,manifest.lease_expires_at);
      assert.equal(retirement.manifest.assignment_sha256,hashJSON(manifest));
      assert.ok(retirement.manifest.control_revision>0);
      return retirement.manifest;
    },'authenticated RESTART_REQUIRED closes the saved result without a receipt upload',15000);
    const replacement=await start({operation:'evaluate',split:'test'});
    await eventually(async()=> (await admin.snapshot(replacement.id)).run.status==='COMPLETE','next Evaluation after RESTART_REQUIRED',30000);
    result.push({coordinator:engine,worker:'Rust',status:'PASS',calibration:true,worker_restart:true,ack_loss:true,
      terminalCancellation:{persistedOriginal:true,noPayloadCharge:true,nextEvaluationCompleted:true},storageCoexistence,
      controlledExpiry:{...closed,persistedOriginal:true,noPayloadCharge:true,nextEvaluationCompleted:true,rejectedWrongGeneration:true},
      coordinator_restart:!!privateBind&&engine==='Rust',bind:privateBind?'private_ipv4':'loopback',exact_tokens:dataset.tokens});
  }finally{
    await worker?.stop();
    await rust?.stop();
    await node?.close();
  }
}

try{
  for(const engine of firstMetadataOnly?['Rust']:['Rust','Node']) await run(engine);
  fs.writeFileSync(output,JSON.stringify({status:'PASS',scope:'evaluation-only TLS matrix; stock coordinators, Rust Worker and synthetic numerical executor',
    commit:process.env.KVALAH_CANDIDATE_SHA??null,runs:result},null,2)+'\n');
}finally{
  if(path.dirname(fs.realpathSync.native(root))===temp && path.basename(root).startsWith('kvalah-rust06-eval-matrix-'))
    fs.rmSync(root,{recursive:true});
}
