// Physical CUDA acceptance. Uses the installed model and interpreter read-only.
// Only a fresh loopback Coordinator and an isolated Electron profile are created.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {createHash,createPrivateKey} from 'node:crypto';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {launch,until} from '../../../scripts/compute-desktop-review.mjs';
import {pairingString} from '../../../compute/worker/client.mjs';
import {buildDataset,parseJSONL} from '../../../compute/datasets/engine.mjs';
import {verifyJSON} from '../../../compute/protocol/sign.mjs';
import {hashJSON} from '../../../compute/protocol/hash.mjs';
import {FIXTURE} from '../../../test/compute-helpers.mjs';
import {lab} from '../rust04/lab.mjs';
import {evaluationFaultProxy} from './evaluation-fault-proxy.mjs';
import {exerciseTerminalRecovery} from './evaluation-terminal-recovery.mjs';

const [executable,binary,output]=process.argv.slice(2).map(value=>path.resolve(value));
assert.ok(process.platform==='win32'&&executable&&binary&&output);
const profile=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-native-preview-'));
const installation=path.join(os.homedir(),'kvalah-compute');
const python=path.join(installation,'.venv','Scripts','python.exe');
const modelPath=path.join(installation,'models','ministral-3b');
const result={revision:process.env.KVALAH_CANDIDATE_SHA??null,host:os.hostname(),
  evidence_kind:'packaged Windows, actual CUDA; synthetic licensed rows',profile,stages:{},events:[],roles:[]};
const digest=input=>createHash('sha256').update(input).digest('hex');
const feature='/api/compute/v2/';
let app,coordinator,proxy,origin,token,stage='open_storage',last,observedPid;
const deadline={connection:20000,runtime:135000,setup:180000,preflight:720000,evaluation:600000,storage:45000};
const faultReplay=process.env.KVALAH_NATIVE_FAULT_REPLAY==='1';
const controlledExecutor=process.env.KVALAH_NATIVE_CONTROLLED_EXECUTOR==='1';
const expiryOnly=process.env.KVALAH_NATIVE_EXPIRY_ONLY==='1';
const terminalRecovery=process.env.KVALAH_NATIVE_TERMINAL_RECOVERY==='1'||expiryOnly;
const wiringOnly=process.env.KVALAH_NATIVE_WIRING_ONLY==='1';
result.observer={...deadline,reason:'Cold placement and forward passes are duty charged at the unchanged user target. Verification and waits have separate traces.'};
if(wiringOnly)result.evidence_kind='packaged Windows; authenticated Storage and Native preview; Evaluation unconfigured';


async function api(route,value,timeout=15000){
  const headers={'X-Local-Token':token,Origin:origin};
  if(value!==undefined)headers['Content-Type']='application/json';
  const reply=await fetch(origin+route,{
    headers,method:value===undefined?'GET':'POST',
    body:value===undefined?undefined:JSON.stringify(value),signal:AbortSignal.timeout(timeout)
  });
  const response={status:reply.status,body:await reply.json()};
  if(value!==undefined||response.status!==200){
    result.events.push({at:Date.now(),route,status:response.status,code:response.body?.code});
  }
  if(response.status!==200){
    throw Object.assign(Error(route+' '+JSON.stringify({status:response.status,code:response.body?.code,
      error:response.body?.error,detail:response.body?.detail})),{code:response.body?.code});
  }
  return response.body;
}
const compute=(route,value,timeout)=>api(feature+route,value,timeout);
async function read(){
  last=await compute('state');
  return last;
}
async function open(flag){
  app=await launch(executable,{args:[flag,'--user-data-dir='+profile],env:{KVALAH_TEST_ROOT:''}});
  await until(()=>app.evaluate('Boolean(window.kvalahDesktop&&window.kvCompute)'), 'Electron renderer');
  ({origin,token}=await app.evaluate('(async()=>({origin:location.origin,token:await window.kvalahDesktop.getToken()}))()'));
  const endpoint=new URL(origin);
  assert.equal(endpoint.hostname,'127.0.0.1');
  assert.equal(endpoint.protocol,'http:');
  const owner=await api('/api/runtime/ownership');
  assert.equal(owner.legacyDelegation,false);
  assert.equal(owner.mode,flag.slice(2));
  return owner;
}
async function close(){
  if(!app)return;
  const {pid}=await api('/api/runtime/ownership');
  await app.evaluate('window.kvalahDesktop.quit()');
  await until(()=>{
    try{process.kill(pid,0);return false;}catch(error){return error.code==='ESRCH';}
  },'Native child quiescence',15000);
  app.quit();
  app=null;
}
function scopes(state,storage_delivery,evaluation){
  return {text_revision:state.consent.text.text_revision,project_id:state.link.project_id,
    compute:false,prepare:false,storage_delivery,evaluation};
}
async function storage(device,label){
  const payload=Buffer.from(label.repeat(4096));
  const file=path.join(profile,label+'.bin');
  await fs.writeFile(file,payload);
  const signed=await coordinator.command({op:'storage_publish',file,chunk_bytes:262144});
  assert.equal(signed.artifact,digest(payload));
  const task=await coordinator.command({op:'storage_enqueue',device,artifact:signed.artifact,layout:signed.layout,
    window:{grant_ms:13000,lease_ms:22000,job_ms:60000}});
  return {id:task.id,digest:signed.artifact,bytes:payload.length};
}
function dataset(){
  const root=path.join(path.dirname(executable),'resources','app','compute','python');
  const tx=String.raw`import json,sys
from kvalah_compute.tokenize_rows import run
request=json.load(sys.stdin)
print(json.dumps(run(sys.argv[1],request['rows'],request['max_length'])))`;
  return fs.readFile(FIXTURE,'utf8').then(text=>buildDataset({rows:parseJSONL(text).rows,
    datasetId:'native-preview-cc0',revision:'1',profileId:'ministral3b-ffa-r8-v1',maxLength:256,
    tokenizer:async(rows,max_length)=>JSON.parse(execFileSync(python,['-c',tx,modelPath],{
      input:JSON.stringify({rows,max_length}),cwd:root,encoding:'utf8',timeout:30000,maxBuffer:4*2**20,
      env:{...process.env,PYTHONUTF8:'1',PYTHONIOENCODING:'utf-8',PYTHONDONTWRITEBYTECODE:'1',HF_HUB_OFFLINE:'1'}
    }))
  }));
}
function processTree(pid){
  if(!pid)return [];
  const command=`$ProgressPreference='SilentlyContinue'; $procs=Get-CimInstance Win32_Process; $procs | Where-Object { $_.ProcessId -in ${pid},${coordinator.pid} -or $_.ParentProcessId -eq ${pid} } | Select-Object Name,ProcessId,ParentProcessId,SessionId | ConvertTo-Json -Compress`;
  return JSON.parse(execFileSync('powershell.exe',['-NoProfile','-NonInteractive','-Command',command],
    {encoding:'utf8',windowsHide:true,timeout:10000}));
}
async function finish(run,owner,{concurrent=false,preflight=false,coordinatorOnly=false}={}){
  let signedStorage;
  let overlapped=false;
  let previousSample;
  let nextSample=0;
  let renewalBarrier=null;
  const waitForRenewal=concurrent&&!preflight&&proxy&&!controlledExecutor;
  const proof=await until(async()=>{
    const status=await read();
    const current=status.worker;
    const observation=await coordinator.command({op:'evaluation_evidence',id:run.id});
    const progress=current?.lanes.compute.progress;
    const phase=progress?.phase??current?.lanes.compute.phase;
    if(phase!==previousSample||Date.now()>=nextSample){
      previousSample=phase;
      nextSample=Date.now()+5000;
      result.roles.push({at:Date.now(),run:run.id,phase,progress,delivery:current?.lanes.delivery,
        coordinator:observation.run.status,lease:observation.attempts.at(-1)?.status,heartbeat:current?.last_heartbeat_at_ms});
    }
    if(current?.python_pid&&current.lanes.compute.phase==='EVALUATING'){
      if(observedPid!==current.python_pid){
        observedPid=current.python_pid;
        result.events.push({at:Date.now(),stage:'actual_sidecar',pid:observedPid,
          evaluations:current.evaluation_invocations,processes:processTree(owner.pid)});
      }
      if(waitForRenewal&&!renewalBarrier){
        const assignment=current.lanes.compute.assignment;
        renewalBarrier={assignment,started_at:Date.now()};
        proxy.holdRenewal(assignment);
      }
      const canScheduleStorage=!waitForRenewal||progress?.wait_reason==='RENEW_UNCONFIRMED';
      if(concurrent&&!signedStorage&&canScheduleStorage)signedStorage=await storage(status.link.device_id,preflight?'cold-storage':'scored-storage');
    }
    if(renewalBarrier&&!overlapped&&Date.now()-renewalBarrier.started_at>35000)
      throw Error('Storage did not commit within the controlled renewal pause');
    if(signedStorage&&!overlapped&&current?.lanes.compute.phase==='EVALUATING'){
      const progress=await coordinator.command({op:'storage_status',id:signedStorage.id});
      if(progress.state==='completed'){
        if(renewalBarrier){
          assert.equal(current.lanes.compute.progress.wait_reason,'RENEW_UNCONFIRMED');
          renewalBarrier.held_until_storage_commit=true;
          renewalBarrier.storage_commit_observed_at=Date.now();
          proxy.holdRenewal(null);
        }
        overlapped=true;
        result.roles.push({at:Date.now(),storage:signedStorage,compute:current.lanes.compute});
      }
    }
    if(['FAILED','RESTART_REQUIRED','CANCELLED'].includes(observation.run.status)){
      throw Error(JSON.stringify({run:observation.run.status,reason:observation.run.reason,worker:current,
        attempts:observation.attempts.map(attempt=>attempt.status)}));
    }
    return observation.run.status==='COMPLETE'&&(coordinatorOnly||current?.committed>0)&&observation;
  },'native Evaluation receives durable Coordinator result',preflight?deadline.preflight:deadline.evaluation);
  const {assignment,receipt,receipt_sha256}=proof.attempts[0];
  assert.equal(proof.attempts.length,1);
  assert.ok(verifyJSON(proof.coordinator_signing_key,assignment.manifest,assignment.signature));
  assert.ok(verifyJSON(proof.worker_signing_key,receipt.record,receipt.signature));
  assert.equal(hashJSON(receipt),receipt_sha256);
  if(waitForRenewal)assert.ok(renewalBarrier?.held_until_storage_commit);
  return {run:proof.run,assignment,receipt,receipt_sha256,overlapped,storage:signedStorage,renewalBarrier,
    worker_signing_key:proof.worker_signing_key,coordinator_signing_key:proof.coordinator_signing_key};
}

try{
  const server=await lab(binary,path.join(profile,'coordinator'));
  let queue=Promise.resolve();
  coordinator={...server,command(value){
    const next=queue.then(()=>server.command(value));
    queue=next.catch(()=>{});
    return next;
  }};
  if(faultReplay||terminalRecovery)proxy=await evaluationFaultProxy(coordinator);
  await coordinator.command({op:'enable_evaluation'});
  await open('--rust-storage');
  await compute('feature',{enabled:true});
  const {code}=await coordinator.command({op:'pair',alias:'ROG Native preview evidence'});
  const pair=await compute('link/pair',{pairing:pairingString({...coordinator,endpoint:proxy?.endpoint??coordinator.endpoint,code})});
  const device=pair.link.device_id;
  await coordinator.command({op:'approve',device});
  await compute('consent/accept',scopes(pair,true,false));
  const identity=path.join(profile,'rust-storage','credentials','identity.json');
  const old=await fs.readFile(identity);
  const sealed=JSON.parse(old);
  assert.equal(sealed.sealed,true);
  assert.equal(sealed.device_id,device);
  assert.throws(()=>createPrivateKey({key:Buffer.from(sealed.private_key,'base64'),format:'der',type:'pkcs8'}));
  await close();

  stage='preview_identity';
  const owner=await open('--rust-native-preview');
  const upgraded=await until(async()=>{
    const state=await read();
    return state.worker?.connection_ready&&state;
  },'original enrolled Worker reopens',deadline.connection);
  assert.equal(upgraded.link.device_id,device);
  assert.ok(upgraded.roles.storage.consented);
  assert.equal(upgraded.roles.evaluation.consented,false);
  assert.equal(upgraded.worker.python_pid,null);
  assert.equal(upgraded.capabilities.node_delegation,false);
  assert.equal(upgraded.test_mode,false);
  assert.deepEqual(await fs.readFile(identity),old);
  result.stages.preview_identity={owner,os_sealed:true,same_device:true,explicit_evaluation_required:true,
    worker:upgraded.worker,api_processes:processTree(owner.pid)};
  await app.evaluate("document.getElementById('openCompute').click()");
  result.stages.gui=await until(()=>app.evaluate(`(()=>{
    const text=document.getElementById('computeView')?.textContent||'';
    return /Model evaluation|Оценка модели/.test(text) && /Result delivery|Доставка результатов/.test(text)
      && {displayed:true,locale:document.documentElement.lang,roleCount:3};
  })()`),'all three Native roles in the renderer');

  if(wiringOnly){
    stage='independent_storage';
    await compute('consent/accept',scopes(upgraded,true,true));
    const observed=await until(async()=>{
      const state=await read();
      return state.roles.storage.ready&&state.roles.evaluation.consented&&state;
    },'Storage can run while the Evaluation role still requires setup',deadline.connection);
    assert.equal(observed.roles.evaluation.ready,false);
    assert.equal(observed.worker.evaluation_invocations,0);
    assert.equal(observed.worker.python_pid,null);
    const job=await storage(device,'unconfigured-evaluation');
    await until(async()=>(await coordinator.command({op:'storage_status',id:job.id})).state==='completed',
      'signed Storage commit with no Evaluation runtime',deadline.storage);
    result.stages.storage={...job,worker:(await read()).worker};
    await compute('consent/accept',scopes(last,true,false));
    assert.equal((await read()).roles.evaluation.consented,false);
  }else{
    stage='verify_runtime';
    const runtime=await compute('runtime',{python,backend:'cuda'},deadline.setup);
    result.stages.runtime=runtime.runtime.verification;
    stage='verify_files';
    const checked=await compute('model',{model_dir:modelPath,variant_id:'cuda-nf4'},deadline.setup);
    result.stages.files={digest:checked.model.files_digest,files:checked.model.files,total_bytes:checked.model.total_bytes};
    stage='verify_provenance';
    const verified=await compute('model/provenance',{},deadline.setup);
    const model=verified.model;
    assert.equal(model.provenance,'verified');
    result.stages.provenance={verified:model.provenance_check.verified,revision:model.pinned.source_revision,digest:model.files_digest};
    assert.equal(verified.roles.evaluation.configured,true);
    assert.equal(verified.roles.evaluation.consented,false);
    stage='synthetic_dataset';
    const built=await dataset();
    assert.ok(built.manifest.split_counts.validation>0);
    const datasetRow=await coordinator.command({op:'register_evaluation_dataset',manifest:built.manifest,
      shards:Object.entries(built.shards).map(([hash,data])=>[hash,Buffer.from(data).toString('base64')])});
    result.stages.dataset={id:datasetRow.id,manifest_sha256:hashJSON(built.manifest),counts:built.manifest.split_counts,
      target_tokens:built.manifest.tokens_by_split.validation.supervised};
    await coordinator.command({op:'register_evaluation_model',variant:model.variant_id,files_digest:model.files_digest,
      provenance:model.provenance,manifest:{pinned:model.pinned,provenance_check:model.provenance_check,
        file_list:model.file_list,architecture:model.architecture,total_bytes:model.total_bytes}});
    await coordinator.command({op:'approve',device});
    stage='evaluation_consent';
    await compute('consent/accept',scopes(verified,true,true));
    const active=await until(async()=>{
      const state=await read();
      const record=await coordinator.command({op:'device',device});
      return state.roles.evaluation.consented&&record.capabilities?.fusion_evaluation_v1&&{state,record};
    },'physical CUDA runtime and live sensor heartbeat',deadline.runtime);
    result.stages.evaluation_consent={reason:active.state.roles.evaluation.reason,device:active.record};
    const params={device_id:device,backend:'cuda',evaluation_mode:'bare',dataset_id:datasetRow.id,split:'validation'};
    stage='signed_cold_warm_preflight';
    const preflight=await coordinator.command({op:'start_evaluation',request:{...params,operation:'preflight'}});
    result.stages.preflight=await finish(preflight,owner,{preflight:true,concurrent:true});
    assert.equal(result.stages.preflight.assignment.manifest.evaluation_hardware.version,1);
    assert.deepEqual(result.stages.preflight.assignment.manifest.evaluation_hardware,
      result.stages.preflight.receipt.record.profile.hardware);
    const calibration=result.stages.preflight.run.result.calibration_id;
    const trusted=await coordinator.command({op:'trust_evaluation_calibration',id:calibration,trusted:true});
    result.stages.approved_calibration=trusted;
    await until(async()=>(await read()).roles.evaluation.approved_preflights>0,'retained approved local signed calibration',deadline.runtime);
    if(terminalRecovery){
      assert.ok(controlledExecutor,'terminal fault replay uses the controlled numerical executor');
      await exerciseTerminalRecovery({result,profile,params,device,proxy,coordinator,open,close,read,compute,storage,scopes,expiryOnly,
        executorLog:path.join(path.dirname(executable),'resources/app/compute/python/.native-composition-control/invocations.jsonl'),
        finish:(run)=>finish(run,owner),setStage:value=>{stage=value;}});
    }else{
    stage='evaluation';
    const evaluation=await coordinator.command({op:'start_evaluation',request:{...params,operation:'evaluate'}});
    if(faultReplay){
      proxy.faultReceipts(true);
      const observed=finish(evaluation,owner,{concurrent:true,coordinatorOnly:true});
      observed.catch(()=>{});
      const receipt503=await until(()=>proxy.trace.find(entry=>entry.event==='receipt_503'),'successful compute followed by HTTP 503',deadline.evaluation);
      const before=await read();
      const another=await storage(device,'delivery-retrying');
      await until(async()=>(await coordinator.command({op:'storage_status',id:another.id})).state==='completed',
        'signed Storage commits during receipt retry',deadline.storage);
      const during=await until(async()=>{
        const state=await read();
        return state.worker?.last_heartbeat_at_ms>before.worker.last_heartbeat_at_ms&&state;
      },'Control heartbeat while receipt is blocked',deadline.connection);
      assert.equal(during.worker.evaluation_invocations,2);
      assert.equal(during.worker.committed,1);
      const competing=await storage(device,'storage-backoff');
      proxy.failStorage(competing.id);
      const enterBackoff=await until(()=>proxy.trace.find(entry=>entry.event==='storage_503'&&entry.path.includes(competing.id)),
        'Storage entered a controlled Retry-After interval',deadline.storage);
      proxy.failAck();
      proxy.faultReceipts(false);
      result.stages.evaluation=await observed;
      await until(()=>proxy.trace.some(entry=>entry.event==='receipt_ack_dropped'),'first successful reply discarded',deadline.connection);
      assert.notEqual((await coordinator.command({op:'storage_status',id:competing.id})).state,'completed');
      proxy.failStorage(null);
      await until(async()=>(await coordinator.command({op:'storage_status',id:competing.id})).state==='completed',
        'Storage completes after controlled backoff',deadline.storage);
      const retries=proxy.trace.filter(event=>event.event.startsWith('receipt_')&&event.at>=receipt503.at&&event.digest);
      assert.ok(retries.length>=2&&retries.length<30);
      assert.ok(retries.every(event=>event.digest===result.stages.evaluation.receipt_sha256));
      result.stages.receipt_recovery={storage:another,original_sha256:receipt503.digest,retries,
        attempted_payload_bytes:retries.reduce((total,event)=>total+event.payload_bytes,0),
        heartbeat_before:before.worker.last_heartbeat_at_ms,heartbeat_after:during.worker.last_heartbeat_at_ms,
        invocations_before_reopen:during.worker.evaluation_invocations,
        storage_backoff:{assignment:competing,started_at:enterBackoff.at,receipt_committed_before_release:true}};
      await close();
      await open('--rust-native-preview');
      proxy.allowStatus();
      const recovered=await until(async()=>{
        const state=await read();
        return state.worker?.committed===1&&state;
      },'saved receipt is acknowledged after reopening',deadline.runtime);
      assert.equal(recovered.worker.evaluation_invocations,0);
      result.stages.receipt_recovery.invocations_after_reopen=recovered.worker.evaluation_invocations;
      result.stages.receipt_recovery.max_active_data=proxy.maxData();
      assert.equal(proxy.maxData(),1);
    }else{
      result.stages.evaluation=await finish(evaluation,owner,{concurrent:true});
      await until(async()=>(await read()).worker?.committed===2,'second ACK retained',15000);
    }
    assert.equal(result.stages.evaluation.assignment.manifest.memory_requirements.calibration_id,calibration);
    assert.equal(result.stages.evaluation.receipt.record.passes[0].supervised_tokens,
      built.manifest.tokens_by_split.validation.supervised);
    stage='reopen';
    await close();
    await open('--rust-native-preview');
    await until(async()=>{
      const state=await read();
      return state.link.device_id===device&&state.roles.evaluation.preflights>0;
    },'local signed calibration restores with installed runtime',deadline.runtime);
    result.stages.reopen={same_identity:true,preflights:last.roles.evaluation.preflights,worker:last.worker};
    await compute('consent/accept',scopes(last,true,false));
    const independent=await storage(device,'after-revoke');
    await until(async()=>(await coordinator.command({op:'storage_status',id:independent.id})).state==='completed',
      'signed Storage after Evaluation revoke',deadline.storage);
    result.stages.revoke={storage:independent,roles:(await read()).roles};
    }
  }
  result.status='PASS';
}catch(error){
  result.status='FAIL';
  result.stage=stage;
  result.error=error.message;
  if(last?.roles)result.last={roles:last.roles,worker:last.worker};
  throw error;
}finally{
  if(proxy){result.transport=proxy.trace;result.max_active_data=proxy.maxData();}
  result.finished_utc=new Date().toISOString();
  await fs.writeFile(output,JSON.stringify(result,null,2)+'\n');
  try{await close();}catch{app?.quit();}
  await proxy?.stop();
  await coordinator?.stop();
}
