import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {createHash} from 'node:crypto';
import {createCoordinator} from '../../../compute/coordinator/coordinator.mjs';
import {buildDataset,parseJSONL} from '../../../compute/datasets/engine.mjs';
import {canonicalJSON,hashJSON,sha256} from '../../../compute/protocol/hash.mjs';
import {getProfile,schemaHash} from '../../../compute/protocol/schema.mjs';
import {PINNED} from '../../../compute/registry.mjs';
import {newKeyPair,verifyJSON} from '../../../compute/protocol/sign.mjs';
import {createClient,pairingString} from '../../../compute/worker/client.mjs';
import {pairWithCoordinator} from '../../../compute/worker/pair.mjs';
import {createOutbox} from '../../../compute/worker/outbox.mjs';
import {createRemoteEvaluationWorker} from '../../../compute/worker/evaluation.mjs';
import {FIXTURE,jsTokenizer} from '../../../test/compute-helpers.mjs';
import {lab} from '../rust04/lab.mjs';

const [binary,output]=process.argv.slice(2);
assert.ok(binary&&output);
const root=fs.mkdtempSync(path.join(fs.realpathSync.native(os.tmpdir()),'kvalah-rust06-eval-'));
const profile=path.join(root,'coordinator-fixture'),workerRoot=path.join(root,'worker-fixture');
const lane='ministral3b-ffa-r8-v1',pin=PINNED[lane]['cuda-nf4'];
const BF16=sha256('synthetic bf16 registry identity');
const proofFile=sha256('test-only tokenizer');
const tokenizer=createHash('sha256').update('tekken.json\0').update(Buffer.from(proofFile,'hex')).digest('hex');
const outFiles=[{path:'test-only.tensor',size:32,sha256:sha256('ordered weights fixture')}];
const mlx={format:'kvalah-mlx-conversion/1',profile_id:lane,variant_id:'mlx-4bit',files_digest:hashJSON(outFiles),
  schema_hash:schemaHash(getProfile(lane)),source:{status:'official_revision_verified',repo:pin.source_repo,revision:pin.source_revision,
    files:[{path:'tekken.json',sha256:proofFile}]},
  conversion:{status:'local_attestation',publisher_signed:false,admin_reviewed:true,output_files:outFiles,
    quantization:{mode:'affine',bits:4,group_size:64}}};
const runtime={os:'win32',os_version:'11',python:'3.12.10',mlx:null,torch:'2.9.1+cu128',sidecar:'0.4.0',kvalah:'v0.10.0-fusion.1.dev.8'};
const runtimeEvidence={protocol:1,backend:'cuda',fingerprint:sha256('synthetic remote evaluation interpreter'),runtime};
const cudaDeviceUuid='a0123456-0123-0123-0123-0123456789ab';
const gb=2**30,guard=new AbortController();
const cases=[];
let server,client;
try {
  // Use the stock Dataset Engine and SQLite schema. The two model identities
  // are synthetic and this fixture is never installed on a physical Worker.
  const initial=await lab(path.resolve(binary),profile);
  await initial.stop();
  const node=createCoordinator({dir:path.join(profile,'coordinator')});
  let dataset,tokens;
  try {
    const built=await buildDataset({rows:parseJSONL(fs.readFileSync(FIXTURE,'utf8')).rows,
      datasetId:'rust06-remote-eval',revision:'1',profileId:lane,maxLength:256,
      tokenizer:async(...args)=>({...await jsTokenizer(...args),tokenizer_hash:tokenizer})});
    dataset=node.registerDataset(built.manifest,built.shards).id;
    tokens=built.manifest.tokens_by_split.test.supervised;
    assert.ok(tokens>0);
    node.registerVariant({profile_id:lane,variant_id:'cuda-nf4',files_digest:BF16,provenance:'verified',
      manifest:{pinned:pin,provenance_check:{verified:true,repo:pin.source_repo,revision:pin.source_revision},
        architecture:{hidden_size:3072,intermediate_size:8192,vocab_size:32000},total_bytes:1_000_000_000}});
    node.db.prepare('INSERT INTO model_variants VALUES (?,?,?,?,?,?)')
      .run(lane,'mlx-4bit',mlx.files_digest,'locally_attested',canonicalJSON({local_conversion:mlx}),1);
  } finally {
    node.close();
  }
  server=await lab(path.resolve(binary),profile,{mode:'open',identity:initial.identity});
  await server.command({op:'enable_evaluation'});
  const pair=await server.command({op:'pair'});
  const keys=newKeyPair();
  const identity={device_id:'dev-'+'1'.repeat(32),private_key:keys.privateKey,public_key:keys.publicKey};
  const caps={runtime,backend:'cuda',cuda_device_uuid:cudaDeviceUuid,fusion_evaluation_v1:true,fusion_reliable_v1:true,preflight_ok:true,
    preflight_max_length:256,runtime_check:{evidence:runtimeEvidence,app_version:runtime.kvalah,checked_at:Date.now()},
    variants:[{profile_id:lane,variant_id:'cuda-nf4',files_digest:BF16}]};
  const connection=await pairWithCoordinator({pairing:pairingString({...server,code:pair.code}),identity,alias:'Node evaluation fixture',capabilities:caps});
  await server.command({op:'approve',device:identity.device_id});
  client=createClient({...connection,identity});
  await client.syncTime();
  assert.ok(client.features.includes('fusion-evaluation-v1'));
  let session=(await client.post('/v2/devices/session',{})).session_id;
  async function heartbeat(){
    await client.post('/v2/devices/heartbeat',{session_id:session,status:{state:'IDLE',eligible:true},capabilities:caps,metrics:{
      fusion_opt_in:1,cuda_device_uuid:cudaDeviceUuid,ram_available_bytes:10*gb,vram_free_bytes:8*gb,vram_total_bytes:12*gb,temperature_c:52,
      ram_sample_age_ms:0,gpu_sample_age_ms:0,fusion_duty_pct:25,fusion_ram_reserve_bytes:gb,fusion_vram_reserve_bytes:gb,
      fusion_cache_bytes:2*gb,traffic_remaining:gb}});
  }
  await heartbeat();
  const request={device_id:identity.device_id,backend:'cuda',dataset_id:dataset,evaluation_mode:'bare'};
  fs.mkdirSync(path.join(workerRoot,'tasks'),{recursive:true});
  const outbox=createOutbox(path.join(workerRoot,'outbox'));
  const memory=()=>({ram_available_bytes:10*gb,ram_observed_at:Date.now(),memory_pressure:'normal',
    gpu:{observed_at:Date.now(),cuda_device_uuid:cudaDeviceUuid,temperature_c:52,memory_free_bytes:8*gb,memory_total_bytes:12*gb}});
  const governor={policy:{fusion_training:true,cache_limit_gib:1,min_free_ram_gib:1,min_free_vram_gib:1},get sensors(){return memory();}};
  let job,dropAck=false,receiptCalls=0,executions=0;
  const transport={
    get features(){return client.features;},
    get(...args){return client.get(...args);},
    async post(route,...args){
      const reply=await client.post(route,...args);
      if(route.endsWith('/receipt')){
        receiptCalls++;
        if(dropAck){dropAck=false;throw Object.assign(new Error('laboratory injected receipt response loss'),{code:'UNAVAILABLE'});}
      }
      return reply;
    }
  };
  const remote=createRemoteEvaluationWorker({stateDir:workerRoot,scope:'fusion-evaluation:local-fixture',client:transport,outbox,identity,governor,
    runtime:{backend:'cuda',profile_id:lane,variant_id:'cuda-nf4',files_digest:BF16,model_dir:workerRoot},capabilities:()=>caps,
    now:Date.now,serverNow:Date.now,networkDecision:()=>({run:true}),trafficRemaining:()=>gb,ev:()=>{},residentDigest:()=>null,
    checkRuntime:evidence=>assert.deepEqual(evidence,runtimeEvidence)});
  async function run(){
    return remote.claim({session,signal:guard.signal,onJob:value=>{job=value;},onPreparing:()=>{},async execute(task,lease,args,memoryCheck){
      executions++;
      memoryCheck();
      await job.evaluation.permit();
      if(args.operation==='preflight'){
        assert.equal(args.paths.rows,undefined);
        const samples=['cold','warm'].map(residency=>{
          job.evaluation.sample(residency);
          return {residency,allocator_peak_bytes:400_000_000,process_peak_bytes:200_000_000,process_baseline_bytes:80_000_000};
        });
        return {loaded_runtime:runtimeEvidence,samples};
      }
      // Same token accounting as the Worker contract. Loss and timings in
      // this method are fixture values, with no hardware measurement.
      const raw=fs.readFileSync(args.paths.rows);
      assert.equal(sha256(raw),args.rows_sha256);
      const rows=JSON.parse(raw);
      assert.equal(rows.split,'test');
      const count=rows.rows.reduce((total,r)=>total+r.target_mask.slice(1).filter(Boolean).length,0);
      assert.equal(count,args.expected_supervised_tokens);
      assert.equal(count,tokens);
      return {loaded_runtime:runtimeEvidence,model_load_ms:0,allocator_peak_bytes:100,process_peak_bytes:200,
        passes:[{mode:'bare',rows:rows.rows.length,supervised_tokens:count,sum_nll:2*count,elapsed_ms:0,compute_ms:0,
          finite_logits:true,finite_loss:true,correct_tokens:0}]};
    }});
  }
  const preflight=await server.command({op:'start_evaluation',request:{...request,operation:'preflight',split:'validation'}});
  assert.equal(await run(),true);
  const observed=await server.command({op:'evaluation_evidence',id:preflight.id});
  const calibration=observed.run.result.calibration_id;
  assert.equal(observed.run.result.status,'CALIBRATED');
  const first=observed.attempts[0];
  assert.ok(verifyJSON(observed.coordinator_signing_key,first.assignment.manifest,first.assignment.signature));
  assert.ok(verifyJSON(observed.worker_signing_key,first.receipt.record,first.receipt.signature));
  assert.equal(hashJSON(first.receipt.record),calibration);
  const trusted=await server.command({op:'trust_evaluation_calibration',id:calibration,trusted:true});
  assert.ok(trusted.trusted_at>0);
  cases.push({name:'Node evaluation worker preflight over pinned HTTPS',status:'PASS'});
  const test=await server.command({op:'start_evaluation',request:{...request,operation:'evaluate',split:'test'}});
  assert.equal(test.admission.required.calibration_id,calibration);
  dropAck=true;
  await assert.rejects(run(),{code:'UNAVAILABLE'});
  assert.equal(outbox.pending().length,1);
  client.close();
  await server.stop();
  server=await lab(path.resolve(binary),profile,{mode:'open',identity:initial.identity});
  await server.command({op:'enable_evaluation'});
  client=createClient({...connection,endpoint:server.endpoint,identity});
  await client.syncTime();
  session=(await client.post('/v2/devices/session',{})).session_id;
  assert.equal(await remote.reconcile(session,guard.signal),true);
  assert.equal(outbox.pending().length,0);
  const done=await server.command({op:'evaluation_evidence',id:test.id});
  assert.equal(done.run.result.passes[0].nll,2);
  assert.equal(done.attempts.length,1);
  assert.equal(executions,2);
  assert.equal(receiptCalls,2);
  cases.push({name:'Test parts, receipt, lost ACK and restart with stock Node outbox',status:'PASS',
    split:'test',supervised_tokens:tokens,simulated_nll:2,executions});
  const result={status:'PASS',source:process.env.KVALAH_CANDIDATE_SHA??null,
    scope:'Native Rust Coordinator and stock Node Remote Evaluation orchestrator. Synthetic evaluator, sensors, tokens and model registry.',cases};
  fs.writeFileSync(output,JSON.stringify(result,null,2)+'\n');
  console.log(JSON.stringify({status:result.status,cases:cases.length}));
} finally {
  guard.abort();
  client?.close();
  await server?.stop();
  assert.equal(path.dirname(root),fs.realpathSync.native(os.tmpdir()));
  fs.rmSync(root,{recursive:true,force:true});
}
