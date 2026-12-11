// Worker agent (spec §8): claim → verify signed task and artifacts → train in the sidecar under Governor
// permits → durable outbox → idempotent upload. Network, policy and lifecycle live here (Node); the
// sidecar only computes.
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import {randomUUID} from 'node:crypto';
import {setTimeout as delay} from 'node:timers/promises';
import {createClient} from './client.mjs';
import {createOutbox} from './outbox.mjs';
import {createArtifactCache} from './artifacts.mjs';
import {maintainLease} from './lease.mjs';
import {startSidecar as defaultSidecar} from './sidecar.mjs';
import {signJSON,verifyJSON} from '../protocol/sign.mjs';
import {hashJSON,sha256} from '../protocol/hash.mjs';
import {defaultChunkSize,chunkSizes} from '../protocol/transfer.mjs';
import {decode} from '../protocol/safetensors.mjs';
import {getProfile,verifyTensors,frozenAHash,schemaHash,trainableCount} from '../protocol/schema.mjs';
import {ComputeError} from '../protocol/errors.mjs';
import {isPrivateAddress} from '../../lan.mjs';
import {verifyEnvelope} from '../fusion/registry.mjs';
import {createStreamStore,indexArtifact,STREAM_CHUNK,checkStreamLayout} from '../fusion/stream.mjs';
import {assessTrainingMemory,availableVram,validSampleAge} from '../fusion/admission.mjs';
import {normalizeCudaUuid} from '../governor/sensors.mjs';
import {assessUnifiedMemory,unifiedBudgetFromSensors} from '../fusion/unified-memory.mjs';
import {createStorageDownload} from '../fusion/storage-peer.mjs';
import {createRemoteEvaluationWorker} from './evaluation.mjs';
import {assertLoadedRuntime,checkedRuntimeProbe} from '../fusion/runtime-evidence.mjs';
import {assignmentBoundary,terminalControl} from '../fusion/assignment-control.mjs';
import {createStepOutbox,measuredTrainingMetrics} from '../fusion/training-evidence.mjs';
import {createRenewJournal,createRenewObserver,transientRenew} from '../fusion/renew-diagnostics.mjs';
const sleep=(ms,signal)=>delay(ms,undefined,{signal}).catch(error=>{if(error.name!=='AbortError')throw error;});
const jitter=ms=>ms*(0.8+Math.random()*0.4);
const connectionTerminal=new Set(['REVOKED','SESSION_SUPERSEDED','UNAUTHORIZED','BAD_SIGNATURE','UNSUPPORTED_PROTOCOL']);
const connectionFailure=error=>connectionTerminal.has(error.code)||['SESSION_REQUIRED','CLOCK_SKEW','RATE_LIMITED','REPLAY'].includes(error.code)||
  error.network||[500,503].includes(error.httpStatus);
const FINAL=['STALE','CONFLICT','DUPLICATE_DIFFERENT','LEASE_EXPIRED','INVALID_SCHEMA','INVALID_TENSOR','NONFINITE','UPDATE_NORM_LIMIT','TOKEN_MISMATCH','HASH_MISMATCH','NOT_OWNER','FORBIDDEN_SCOPE','UNSUPPORTED_PROTOCOL','RUNTIME_MISMATCH','BAD_SIGNATURE'];
export function createWorker({stateDir,identity,link,governor,runtime,capabilities,startSidecar=defaultSidecar,onState=()=>{},onEvent=()=>{},pauseHoldMs=60000,now=Date.now,makeClient=createClient,memoryCalibrations=()=>[],refreshRuntime}){
  fs.mkdirSync(path.join(stateDir,'tasks'),{recursive:true});
  const outbox=createOutbox(path.join(stateDir,'outbox'),{now});
  const workerInstance=randomUUID();
  let stepOutbox;
  const stepStore=()=>stepOutbox??=createStepOutbox(path.join(stateDir,'fusion-step-outbox.sqlite'));
  const renewJournal=createRenewJournal(path.join(stateDir,'fusion-renew.jsonl'));
  const watchRenew=createRenewObserver(renewJournal,ev,now);
  const scope=hashJSON([link.project_id,link.endpoint,link.fingerprint,identity.device_id]);
  const address=new URL(link.endpoint).hostname.replace(/^\[|\]$/g,'');
  const trafficScope=isPrivateAddress(address)||address==='localhost'?'lan':'wan';
  const trafficRemaining=()=>governor.trafficRemaining(trafficScope);
  const networkDecision=()=>governor.decide({phase:'network',scope:trafficScope});
  const client=makeClient({endpoint:link.endpoint,fingerprint:link.fingerprint,identity,
    onTraffic:(bytes,direction)=>governor.accountTraffic(bytes,direction,trafficScope),
    onRequest:info=>{metrics.transfer_ms=(metrics.transfer_ms||0)+info.duration_ms;ev('rpc.transfer',info);}});
  const cache=createArtifactCache(path.join(stateDir,'cache-v1',scope),{limitBytes:()=>governor.policy.cache_limit_gib*2**30,onEvent:(code,details)=>ev(code,details)});
  const serverNow=()=>now()+(client.offset||0);
  const nativeMlx=runtime?.backend==='mlx';
  const cuda=runtime?.backend==='cuda';
  const cudaUuid=()=>normalizeCudaUuid(capabilities().cuda_device_uuid);
  const computePolicy=options=>governor.decide({...options,gpuRequired:cuda,cudaUuid:cuda?cudaUuid():null});
  let runtimeMismatch=false,refreshingRuntime=null,runtimeRefreshNeeded=false;
  const advertisedCapabilities=()=>({...capabilities(),...(runtimeMismatch||refreshingRuntime||runtimeRefreshNeeded?{runtime_check:null}:{}),
    fusion_evaluation_v1:['cuda','mlx'].includes(runtime?.backend),fusion_reliable_v1:true});
  const entries=()=>outbox.pending().filter(e=>e.scope===scope);
  const fusionScope='fusion:'+scope;
  const fusionEntries=()=>outbox.pending().filter(e=>e.scope===fusionScope);
  let fusionWaiting=null;
  const interrupted=new Set();
  let state='CONNECTING',reason=null,session=null,stopping=false,loop=null,hb=null,current=null,sidecar=null,abort=new AbortController(),lastAccepted=null,lastRpcError=null;
  let lastHeartbeat=null,heartbeatInFlight=null,maintenance=null,linkError=null,failures=0,retryAt=null,retryDelay=10000;
  let sidecarEvents=null,idleWatch=null,sidecarClosing=null,sidecarThreads=null,sidecarLane=null,lastEvaluation=false;
  let loadedEvidence=null,residentAllocation=null;
  const runtimeMode=()=>governor.policy.runtime_mode??(governor.policy.keep_warm?'warm':'cold');
  const metrics={tasks_accepted:0,tasks_rejected:0,accepted_tokens:0,supervised_tokens:0,optimizer_steps:0,busy_ms:0,bytes_in:0,bytes_out:0,last_loss:null,tokens_per_s:null,model_load_s:null,peak_allocated_bytes:null,peak_reserved_bytes:null,mlx_peak_bytes:null,cpu_fraction:null};
  const acceptedIds=new Set();
  const submittedCalibrations=new Set();
  const residentDigest=()=>sidecar?.running&&metrics.resident_model===1?runtime.files_digest:null;
  const cudaResident=()=>cuda&&sidecar?.running&&residentAllocation?.owner===sidecar&&residentAllocation.uuid===cudaUuid()&&
    residentAllocation.fingerprint===capabilities().runtime_check?.evidence?.fingerprint?residentAllocation:null;
  const evaluationResident=()=>sidecarLane==='fusion'&&(!cuda||cudaResident())?residentDigest():null;
  const remoteEvaluation=createRemoteEvaluationWorker({stateDir,scope:'fusion-evaluation:'+scope,client,outbox,identity,runtime,governor,
    capabilities,now,serverNow,networkDecision,trafficRemaining,ev,watchRenew,checkRuntime:verifyAssignmentRuntime,
    residentDigest:evaluationResident,residentBytes:()=>metrics.fusion_resident_bytes??0});
  for(const entry of outbox.all().filter(e=>e.scope===scope&&['accepted','committed','acked'].includes(e.state)).sort((a,b)=>a.closed_at-b.closed_at)){
    const id=entry.result?.update_id;
    if(!id||acceptedIds.has(id))continue;
    acceptedIds.add(id);
    metrics.tasks_accepted++;
    metrics.accepted_tokens+=entry.meta.supervised_tokens||0;
    lastAccepted={at:entry.closed_at,round:entry.task.round,task_id:entry.task.task_id};
  }
  for(const entry of outbox.all().filter(e=>e.scope===fusionScope&&['accepted','committed'].includes(e.state))){
    metrics.tasks_accepted++;
    metrics.accepted_tokens+=entry.meta.tokens||0;
  }
  outbox.gc();
  function setState(s,r=null,extra){if(s!==state||r!==reason){state=s;reason=r;onState({state:s,reason:r,task:current?publicTask(current):null,...extra});}}
  const publicTask=t=>({task_id:t.manifest.task_id,round:t.manifest.round,experiment_id:t.manifest.experiment_id,run_id:t.manifest.run_id,step:t.step||0,steps:t.manifest.local_steps,expected_tokens:t.manifest.expected_supervised_tokens,lease:t.lease?.snapshot??null,
    ...(t.evaluation?{kind:'evaluation-only'}:{})});
  function ev(code,details){onEvent({ts:now(),code,details});}
  function scheduleHeartbeat(ms){
    clearTimeout(hb);
    if(!stopping)hb=setTimeout(()=>void heartbeat(),ms).unref?.();
  }
  function failedConnection(error){
    if(stopping)return;
    linkError={at:now(),code:error.code??'UNAVAILABLE',...error.rpc};
    recordRpcError('heartbeat.error',error);
    if(connectionTerminal.has(error.code)){
      ev('session.'+error.code.toLowerCase(),{code:error.code});
      halt(error.code==='REVOKED'?'revoked':error.code==='SESSION_SUPERSEDED'?'session_superseded':error.code);
      return;
    }
    if(error.code==='SESSION_REQUIRED')session=null;
    failures++;
    const backoff=failures>5?60000:Math.min(30000,jitter(2000*2**(failures-1)));
    retryDelay=Math.round(Math.max(backoff,Math.min(60000,(error.retryAfter??0)*1000)));
    retryAt=now()+retryDelay;
    if(!current)setState('ERROR_RECOVERABLE',linkError.code);
    if(!heartbeatInFlight)scheduleHeartbeat(retryDelay);
  }
  function checkRecoveredRuntime(){
    if(!runtimeRefreshNeeded||!refreshRuntime||current||refreshingRuntime||stopping||!governor.decide({phase:'preflight'}).run)return;
    // Keep control heartbeats alive while Python verifies the configured runtime in the background.
    refreshingRuntime=Promise.resolve().then(()=>refreshRuntime(abort.signal)).then(ok=>{
      runtimeMismatch=!ok;
      if(!ok&&!stopping)ev('runtime.refresh_failed',{code:'RUNTIME_MISMATCH'});
    },error=>{
      runtimeMismatch=true;
      if(!stopping)ev('runtime.refresh_failed',{code:error.code??'RUNTIME_MISMATCH'});
    }).finally(()=>{runtimeRefreshNeeded=false;refreshingRuntime=null;});
  }
  function heartbeat(){
    if(stopping)return;
    if(heartbeatInFlight)return heartbeatInFlight;
    heartbeatInFlight=exchangeHeartbeat().finally(()=>{
      heartbeatInFlight=null;scheduleHeartbeat(retryDelay);
    });
    return heartbeatInFlight;
  }
  async function exchangeHeartbeat(){
    try{
      if(!session||linkError){
        await client.syncTime({signal:abort.signal});governor.setServerOffset(client.offset);
        if(!session)session=await client.post('/v2/devices/session',{},{signal:abort.signal});
      }
      if(linkError&&refreshRuntime)runtimeRefreshNeeded=true;
      await sendHeartbeat();
      lastHeartbeat=now();
      if(linkError)ev('connection.recovered',{attempt:failures,code:linkError.code});
      linkError=null;failures=0;retryAt=null;retryDelay=10000;
      checkRecoveredRuntime();
    }catch(error){failedConnection(error);return;}
    if(!current&&session?.state==='active'&&!stopping&&!maintenance)
      maintenance=maintainWorkerRecords().catch(error=>recordRpcError('heartbeat.maintenance_error',error)).finally(()=>{maintenance=null;});
  }
  async function reconcileAccepted(){
    const entries=[...outbox.awaitingAck(),...outbox.accepted()].filter(e=>e.scope===scope&&(e.result?.update_id||e.update_id)&&
      (!e.last_status_check||now()-e.last_status_check>=60000));
    for(const entry of entries.slice(0,4)){
      const st=await client.get('/v2/updates/'+(entry.result?.update_id||entry.update_id)+'/status',{signal:abort.signal});
      if(st.task_id!==entry.task.task_id||st.payload_sha256!==entry.payload_sha256)continue;
      if(entry.state==='awaiting_ack'){
        if(['accepted','rejected','quarantined'].includes(st.state))closeUpdate(entry,st);
        else closeUpdate(entry,{state:'expired',reason:'LEASE_EXPIRED',update_id:st.update_id});
        continue;
      }
      outbox.update(entry.key,{last_status_check:now(),result:st,
        ...(st.round_state==='COMMITTED'?{state:'committed',closed_at:now()}:null)});
    }
  }
  async function sendHeartbeat(){
    const b=client.bytes;metrics.bytes_in=b.in;metrics.bytes_out=b.out;
    const caps=advertisedCapabilities();
      const admission=computePolicy({phase:'admission'}),network=networkDecision();
      const disk=fs.statfsSync(stateDir);
      const sensors=governor.sensors,gpu=sensors?.gpu;
      const age=at=>Number.isFinite(at)?now()-at:null;
      const unified=nativeMlx?unifiedBudgetFromSensors(sensors,governor.policy):null;
      const r=await client.post('/v2/devices/heartbeat',{session_id:session.session_id,status:{state,pause_reason:reason,
        eligible:admission.run&&network.run&&!runtimeMismatch&&!runtimeRefreshNeeded&&state!=='BLOCKED_BY_TRAFFIC_POLICY',blocking_reason:admission.reason||network.reason||
          (runtimeMismatch||runtimeRefreshNeeded?'runtime_identity':null)||
          (state==='BLOCKED_BY_TRAFFIC_POLICY'?'traffic_cap':null)},
        metrics:{...metrics,traffic_remaining:trafficRemaining(),temperature_c:governor.sensors?.gpu?.temperature_c??null,
          ram_available_bytes:sensors?.ram_available_bytes??sensors?.ram_free_bytes??null,
          ...(sensors?.ram_source?{ram_free_bytes:sensors.ram_free_bytes??null}:{}),
          ...(nativeMlx||cuda?{resident_model_digest:cuda?cudaResident()?.digest??null:residentDigest()}:{}),
          ...(cuda?{cuda_device_uuid:gpu?.cuda_device_uuid??null,resident_runtime_fingerprint:cudaResident()?.fingerprint??null}:{}),
          evaluation_resident_digest:evaluationResident(),
          ...(nativeMlx?{unified_memory:unified,
            swap_in_bytes_per_sec:sensors.swap_in_bytes_per_sec??null,swap_out_bytes_per_sec:sensors.swap_out_bytes_per_sec??null}:{}),
          vram_used_bytes:gpu?.memory_used_bytes??null,vram_free_bytes:gpu?.memory_free_bytes??null,vram_total_bytes:gpu?.memory_total_bytes??null,
          ...(runtime?.backend==='cuda'?{gpu_sample_age_ms:age(gpu?.observed_at)}:{}),ram_sample_age_ms:age(sensors?.ram_observed_at),
          gpu_utilization_pct:gpu?.utilization_pct??null,power_w:gpu?.power_w??null,disk_free_bytes:disk.bavail*disk.bsize,
          fusion_worker_limit_bytes:governor.policy.max_worker_mem_gib==null?null:Math.floor(governor.policy.max_worker_mem_gib*2**30),
          fusion_ram_reserve_bytes:Math.ceil(governor.policy.min_free_ram_gib*2**30),fusion_vram_reserve_bytes:Math.ceil(governor.policy.min_free_vram_gib*2**30),
          fusion_opt_in:Number(governor.policy.fusion_training===true),fusion_duty_pct:governor.policy.gpu_target_pct,
          fusion_masked_training:1,fusion_telemetry_version:1,
          fusion_temp_limit:governor.policy.temp_limit_c,fusion_cache_bytes:Math.min(governor.policy.cache_limit_gib*2**30,disk.bavail*disk.bsize)},
        capabilities:caps,runtime_version:caps.runtime_version},{signal:abort.signal});
      session.state=r.state;
  }
  async function maintainWorkerRecords(){
        const caps=advertisedCapabilities();
        await reconcileAccepted();
        if(client.features?.includes('fusion-work-v2'))await reconcileFusion();
        if(nativeMlx&&client.features?.includes('fusion-unified-memory-v1')&&governor.policy.fusion_training){
          const record=memoryCalibrations().find(x=>x.id&&!submittedCalibrations.has(x.id)&&x.profile?.digest===runtime.files_digest&&
            hashJSON(x.profile.runtime)===hashJSON(caps.runtime??null)&&
            (x.profile.runtime_fingerprint??null)===(caps.runtime_check?.evidence?.fingerprint??null));
          if(record)try{
            await client.post('/v2/fusion/work/calibration',{session_id:session.session_id,record,envelope:{record,signature:signJSON(identity.private_key,record)}},{signal:abort.signal});
            submittedCalibrations.add(record.id);
          }catch(error){ev('fusion.calibration_retry',{code:error.code??'UNAVAILABLE'});}
        }
  }
  function halt(why){stopping=true;clearTimeout(hb);abort.abort();setState('ERROR_RECOVERABLE',why);}
  function recordRpcError(code,error,details={}){
    if(error.rpc)lastRpcError={at:now(),...error.rpc,...details};
    ev(code,{code:error.code,...error.rpc,...details});
  }
  function renew(m,signal){
    const phase=state==='UPLOADING'?'upload':state==='PAUSED'?'paused':state==='TRAINING'?'compute':'prepare';
    return client.post('/v2/tasks/'+m.task_id+'/renew',{lease_id:m.lease_id,session_id:session.session_id,phase},{signal:AbortSignal.any([abort.signal,signal])});
  }
  function leaseFor(m){
    return maintainLease({task:m,renew:signal=>renew(m,signal),serverNow,onEvent:ev});
  }
  function closeUpdate(entry,status){
    const accepted=status.state==='accepted';
    const phase=accepted?(status.round_state==='COMMITTED'?'committed':'accepted'):status.state;
    outbox.update(entry.key,{state:phase,result:status,closed_at:now()});
    if(accepted&&!acceptedIds.has(status.update_id)){
      acceptedIds.add(status.update_id);
      metrics.tasks_accepted++;
      metrics.accepted_tokens+=entry.meta.supervised_tokens;
      lastAccepted={at:now(),round:entry.task.round,task_id:entry.task.task_id};
    }else if(!accepted)metrics.tasks_rejected++;
    ev('update.'+status.state,{round:entry.task.round,task:entry.task.task_id,reason:status.reason});
  }
  function payloadOptions(lease){
    lease.check();
    const g=networkDecision();
    if(!g.run&&!['user_active','game'].includes(g.reason)){
      const error=new ComputeError(g.reason==='traffic_cap'?'TRAFFIC_CAP':'UNAVAILABLE',g.reason);
      error.policyReason=g.reason;
      throw error;
    }
    return {signal:AbortSignal.any([abort.signal,lease.signal]),payload:true,maxPayload:trafficRemaining()};
  }
  function blockedByTraffic(){
    setState('BLOCKED_BY_TRAFFIC_POLICY','traffic_cap');
  }
  async function upload(entry,lease,options){
    const id=entry.update_id,p='/v2/updates/'+id,sid=session.session_id;
    const bytes=outbox.bytes(entry.key);
    if(governor.policy.transfer_mode==='legacy'||!client.features?.includes('chunked-update-v1'))
      return client.put(p+'/content?session_id='+encodeURIComponent(sid),bytes,payloadOptions(lease));
    const body={session_id:sid,chunk_bytes:governor.policy.update_chunk_bytes??defaultChunkSize};
    let progress=await client.post(p+'/transfer/begin',body,options);
    if(progress.state!=='declared')return progress;
    const size=progress.chunk_bytes;
    if(progress.upload_id!==id||!chunkSizes.includes(size)||!Array.isArray(progress.missing)||
        progress.missing.some(i=>!Number.isSafeInteger(i)||i<0||i>=Math.ceil(bytes.length/size)))
      throw new ComputeError('INVALID_SCHEMA','invalid upload status');
    const required=progress.missing.reduce((n,i)=>n+Math.min(size,bytes.length-i*size),0);
    if(required>trafficRemaining())throw new ComputeError('TRAFFIC_CAP','missing chunks exceed traffic budget');
    for(const i of progress.missing){
      const chunk=bytes.subarray(i*size,(i+1)*size);
      const params=new URLSearchParams({session_id:sid,sha256:sha256(chunk)});
      progress=await client.put(p+'/parts/'+i+'?'+params,chunk,payloadOptions(lease));
      outbox.update(entry.key,{state:'uploading',upload_id:id,chunk_bytes:size,confirmed_chunks:progress.received??[]});
      metrics.uploaded_chunks=progress.received?.length??0;
      metrics.total_chunks=Math.ceil(bytes.length/size);
    }
    return client.post(p+'/transfer/complete',body,options);
  }
  async function deliver(initial,activeLease){
    let entry=initial,lease=activeLease;
    const m=entry.task,options={signal:abort.signal};
    try{
      try{verifyTask(m,entry.signature,{delivery:true});}
      catch(error){closeUpdate(entry,{state:'corrupt',reason:error.code});return;}
      if(!current)current={manifest:m,step:entry.meta.steps,lease};
      while(!stopping){
        try{
          setState('UPLOADING',entry.attempts?'retrying':null);
          let st;
          if(entry.update_id){
            st=await client.get('/v2/updates/'+entry.update_id+'/status',options);
          }else{
            const meta={...entry.meta,task_id:m.task_id,lease_id:m.lease_id,session_id:session.session_id,idempotency_key:entry.key,
              payload_sha256:entry.payload_sha256,bytes:entry.bytes,update_kind:'absolute_b',
              experiment_id:m.experiment_id,run_id:m.run_id,round:m.round,base_adapter_hash:m.base_adapter_hash,
              schema_hash:m.schema_hash,config_hash:m.config_hash,dataset_shard_hash:m.dataset_shard_hash,model_variant_id:m.model_variant_id};
            st=await client.post('/v2/updates',meta,options);
          }
          if(st.task_id!==m.task_id||st.payload_sha256!==entry.payload_sha256)throw new ComputeError('HASH_MISMATCH','coordinator status does not match the saved update');
          if(['accepted','rejected','quarantined'].includes(st.state)){closeUpdate(entry,st);return;}
          entry=outbox.update(entry.key,{state:st.state,update_id:st.update_id});
          if(!lease){
            const renewed=await renew(m,abort.signal);
            lease=leaseFor({...m,lease_expires_at:renewed.lease_expires_at});
            current.lease=lease;
          }
          lease.check();
          if(st.state==='declared'){
            st=await upload(entry,lease,options);
            entry=outbox.update(entry.key,{state:st.state});
          }
          if(st.state==='uploaded'){
            lease.check();
            entry=outbox.update(entry.key,{state:'committing'});
            st=await client.post('/v2/updates/'+st.update_id+'/commit',{session_id:session.session_id},options);
          }
          if(['accepted','rejected','quarantined'].includes(st.state)){closeUpdate(entry,st);return;}
          throw new ComputeError('INVALID_TRANSITION','unexpected update state');
        }catch(error){
          if(stopping)return;
          if(['REVOKED','SESSION_SUPERSEDED'].includes(error.code))throw error;
          if(error.code==='CLOCK_SKEW'){
            await client.syncTime().catch(err=>recordRpcError('clock.error',err));
          }
          const expired=error.code==='LEASE_EXPIRED'||serverNow()>=m.round_deadline_at;
          if(expired&&entry.update_id){
            try{
              const st=await client.get('/v2/updates/'+entry.update_id+'/status',options);
              if(st.task_id===m.task_id&&st.payload_sha256===entry.payload_sha256&&['accepted','rejected','quarantined'].includes(st.state)){
                closeUpdate(entry,st);return;
              }
            }catch{
              outbox.update(entry.key,{state:'awaiting_ack',last_error:{code:error.code},closed_at:now()});
              return;
            }
          }
          if(expired||FINAL.includes(error.code)||(!['CLOCK_SKEW','CHUNK_RETRY'].includes(error.code)&&[400,401,403,404,409,413,422].includes(error.status))){
            // The commit reply and a concurrent renewal can race. Reconcile on the next pass after
            // a lost reply, even after the local lease timer has fired.
            closeUpdate(entry,{state:expired?'expired':error.code==='HASH_MISMATCH'?'corrupt':'rejected',reason:error.code});
            return;
          }
          if(error.code==='TRAFFIC_CAP'){
            blockedByTraffic();
            const prior=trafficRemaining();
            outbox.update(entry.key,{state:'blocked',last_error:{code:error.code}});
            while(!stopping&&serverNow()<m.round_deadline_at&&!lease?.signal.aborted&&trafficRemaining()<=prior)
              await sleep(3000,abort.signal);
            continue;
          }
          const attempts=entry.attempts+1;
          const ms=Math.max(jitter(Math.min(30000,1000*2**Math.min(5,attempts-1))),1000*(error.retryAfter||0));
          const retry=Math.min(ms,Math.max(0,m.round_deadline_at-serverNow()));
          entry=outbox.update(entry.key,{state:'retry_wait',attempts,next_retry_at:now()+retry,last_error:error.rpc??{code:error.code}});
          recordRpcError('upload.retry',error,{next_retry_at:entry.next_retry_at,attempt:attempts});
          setState(error.policyReason?'PAUSED':'UPLOADING',error.policyReason||error.code||'retry_wait');
          await sleep(retry,abort.signal);
        }
      }
    }finally{
      if(lease!==activeLease)lease?.stop();
      if(!activeLease)current=null;
    }
  }
  async function fetchArtifact(sha,bytes,lease,reserve){
    return cache.get(sha,async()=>{
      const opts=payloadOptions(lease);
      opts.maxPayload=Math.max(0,opts.maxPayload-reserve);
      if(Number.isSafeInteger(bytes)&&bytes>opts.maxPayload)throw new ComputeError('TRAFFIC_CAP','artifact exceeds the remaining traffic budget');
      const r=await client.get('/v2/artifacts/'+sha,{...opts,json:false});
      return r.bytes;
    },bytes);
  }
  function verifyTask(m,sig,{delivery=false}={}){
    if(!verifyJSON(link.coordinator_key,m,sig))throw new ComputeError('BAD_SIGNATURE','task manifest signature invalid');
    if(m.project_id!==link.project_id||m.device_id!==identity.device_id)throw new ComputeError('NOT_OWNER','task issued for another device');
    if(!/^task-[\w-]+$/.test(m.task_id)||!/^lease-[a-f0-9]+$/.test(m.lease_id)||
      !Number.isSafeInteger(m.lease_expires_at)||!Number.isSafeInteger(m.round_deadline_at)||m.lease_expires_at>m.round_deadline_at){
      throw new ComputeError('INVALID_SCHEMA','invalid task lease');
    }
    if(m.task_type!=='ffa_lora_sft'||m.update_kind!=='absolute_b'||m.protocol_version!=='2.0')throw new ComputeError('UNSUPPORTED_PROTOCOL','unsupported task type');
    const p=getProfile(m.model_profile);
    if(!delivery&&(m.model_profile!==runtime.profile_id||m.model_variant_id!==runtime.variant_id))throw new ComputeError('INVALID_SCHEMA','task needs another model variant');
    if(!delivery&&!p.test_only&&(p.variants[m.model_variant_id]?.backend!==runtime.backend||!m.model_files_digest||m.model_files_digest!==runtime.files_digest))throw new ComputeError('MODEL_UNVERIFIED','task model does not match the verified local variant');
    if(m.schema_hash!==schemaHash(p)||m.rank!==p.rank||m.alpha!==p.alpha)throw new ComputeError('INVALID_SCHEMA','task schema differs from the local profile');
    if(!(m.local_steps>=1&&m.local_steps<=200&&m.batch_size===1&&[256,512].includes(m.max_length)))throw new ComputeError('INVALID_SCHEMA','task size outside the allowed range');
    // Only whitelisted fields drive the sidecar: no command, URL or path from the coordinator is ever used.
    return p;
  }
  async function runTask(m,sig){
    const p=verifyTask(m,sig);
    const lease=leaseFor(m);
    current={manifest:m,step:0,lease};setState('PREPARING');
    const dir=path.join(stateDir,'tasks',m.task_id.replace(/[^\\w-]/g,''));
    let saved=false;
    try{
      const reserve=trainableCount(p)*4+64*1024;
      metrics.traffic_reserved=reserve;
      for(const [field,size] of [['base_adapter_hash','base_adapter_bytes'],['dataset_shard_hash','dataset_shard_bytes']]){
        const decision=governor.decide({phase:'admission'});
        if(!decision.run)throw new ComputeError('STOPPED','policy:'+decision.reason);
        lease.check();
        const bytes=await fetchArtifact(m[field],m[size],lease,reserve);
        fs.mkdirSync(dir,{recursive:true});
        fs.writeFileSync(path.join(dir,field==='base_adapter_hash'?'base.safetensors':'rows.json'),bytes);
      }
      const baseBytes=fs.readFileSync(path.join(dir,'base.safetensors'));
      const rowsBytes=fs.readFileSync(path.join(dir,'rows.json'));
      const base=verifyTensors(decode(baseBytes).tensors,p,true);
      if(frozenAHash(base)!==m.frozen_A_hash)throw new ComputeError('FROZEN_A_CHANGED','base adapter A differs from the experiment');
      const rows=JSON.parse(rowsBytes.toString('utf8')).rows;
      if(JSON.stringify(rows.map(r=>r.id))!==JSON.stringify(m.row_ids))throw new ComputeError('HASH_MISMATCH','row set differs from the task');
      if(hashJSON(rows.map(r=>r.target_mask))!==m.mask_checksum)throw new ComputeError('HASH_MISMATCH','mask checksum differs');
      const tokens=rows.reduce((a,r)=>a+r.target_mask.slice(1).filter(Boolean).length,0);
      if(tokens!==m.expected_supervised_tokens)throw new ComputeError('TOKEN_MISMATCH','local supervised token count differs from the task');
      const pre=governor.decide({phase:'preflight'});
      if(!pre.run)throw new ComputeError('STOPPED','policy:'+pre.reason);
      lease.check();
      const result=await train(m,p,dir,lease);
      const updBytes=fs.readFileSync(result.update_path);
      verifyTensors(decode(updBytes).tensors,p,false);
      if(result.steps!==m.local_steps||result.supervised_tokens!==m.expected_supervised_tokens||result.a_unchanged!==true)throw new ComputeError('INVALID_SCHEMA','incomplete or inconsistent local result');
      metrics.supervised_tokens+=result.supervised_tokens;
      const entry=outbox.put(m,updBytes,{steps:result.steps,supervised_tokens:result.supervised_tokens,timing:result.timing||{},runtime_version:result.runtime_version,backend:runtime.backend},{signature:sig,scope});
      saved=true;
      await deliver(entry,lease);
      if(!stopping)fs.rmSync(dir,{recursive:true,force:true});
    }catch(error){
      if(!saved&&!stopping&&!lease.signal.aborted){
        await client.post('/v2/tasks/'+m.task_id+'/abandon',{lease_id:m.lease_id,session_id:session.session_id,reason:error.code==='STOPPED'?error.message:'error:'+error.code},{signal:abort.signal}).catch(e=>recordRpcError('abandon.error',e));
      }
      if(error.code!=='STOPPED')throw error;
      setState('PAUSED',error.message.replace(/^policy:/,''));
      await sleep(2000,abort.signal);
    }finally{
      lease.stop();
      metrics.traffic_reserved=0;
      current=null;
    }
  }
  async function closeSidecar(){
    clearInterval(idleWatch);idleWatch=null;
    if(sidecar){
      const sc=sidecar;sidecar=null;sidecarLane=null;lastEvaluation=false;
      loadedEvidence=null;residentAllocation=null;
      metrics.resident_model=0;metrics.fusion_resident_bytes=0;governor.setSensors?.({worker_memory_bytes:null});
      sidecarClosing=sc.stop(10000).catch(()=>{});
    }
    await sidecarClosing;
  }
  async function probeLoaded(sc,expected){
    const timer=setTimeout(()=>sc.kill(),60000);
    try{
      const probe=await sc.call('probe',{backend:runtime.backend}).promise;
      if(cuda&&(!cudaUuid()||normalizeCudaUuid(probe.cuda_device_uuid)!==cudaUuid()))
        throw new ComputeError('RUNTIME_MISMATCH','loaded CUDA runtime selected a different physical GPU');
      const evidence=checkedRuntimeProbe(probe,runtime);
      return expected?assertLoadedRuntime(evidence,expected):evidence;
    }catch(error){
      runtimeMismatch=error.code==='RUNTIME_MISMATCH';
      if(runtimeMismatch&&refreshRuntime)runtimeRefreshNeeded=true;
      throw error;
    }
    finally{clearTimeout(timer);}
  }
  async function verifyAssignmentRuntime(expected,signal){
    if(!expected&&!cuda)return null;
    const decision=computePolicy({phase:'preflight'});
    if(!decision.run)throw new ComputeError('STOPPED','local resource policy blocked runtime verification');
    clearInterval(idleWatch);idleWatch=null;
    await sidecarClosing;
    if(sidecar?.running){
      try{return loadedEvidence=await probeLoaded(sidecar,expected);}
      finally{monitorResident();}
    }
    const probe=startSidecar({python:runtime.python,threads:1,extraEnv:runtime.extraEnv});
    const kill=()=>probe.kill();
    signal?.addEventListener('abort',kill,{once:true});
    try{signal?.throwIfAborted();return await probeLoaded(probe,expected);}
    finally{signal?.removeEventListener('abort',kill);await probe.stop(3000).catch(()=>probe.kill());}
  }

  async function renewFusion(m,progress,{signal,delivery=false}={}){
    const sent=m.reliable?stepStore().batch(m.task_id):[];
    const reply=await watchRenew(m.task_id,()=>client.post(`/v2/fusion/work/${m.task_id}/renew`,
      {...progress,...(sent.length?{step_events:sent}:{}),...(delivery?{delivery:true}:{})},{signal}));
    if(sent.length&&!signal?.aborted)stepStore().ack(m.task_id,sent,reply.step_ack);
    return reply;
  }

  function observeControl(job,next){
    if(!job||!next)return;
    const old=job.control;
    if(!old||next.revision>old.revision||next.revision===old.revision&&
      !(old.state==='PAUSED'&&next.state==='PAUSE_REQUESTED'||old.state==='RUNNING'&&next.state==='RESUME_REQUESTED'))job.control=next;
  }
  function monitorResident(){
    const since=performance.now();
    clearInterval(idleWatch);
    idleWatch=setInterval(()=>{
      const mode=runtimeMode(),policy=governor.policy;
      const maxAge=Math.min(policy.runtime_idle_s??60,mode==='adaptive'?45:3600)*1000;
      if(stopping||mode==='cold'||!governor.decide({phase:'resident'}).run||performance.now()-since>=maxAge)
        void closeSidecar();
    },1000);
    idleWatch.unref?.();
  }
  async function train(m,p,dir,lease,fusionArgs=null,recheck=null){
    const logical=os.availableParallelism?.()||os.cpus().length,threads=governor.cpuThreads(logical);
    let lastAcc=performance.now(),pausedSince=null,pausedReason=null,stopSent=false,watchdog;
    const signal=AbortSignal.any([abort.signal,lease.signal]);
    const accountNow=(gpuMs=0)=>{const t=performance.now();governor.account({wallMs:t-lastAcc,gpuMs});lastAcc=t;};
    const evaluation=current.evaluation;
    const doingWork=evaluation?'EVALUATING':'TRAINING';
    const lane=fusionArgs?'fusion':'compute';
    const retain=runtimeMode()!=='cold'&&evaluation?.operation!=='preflight';
    let finished=false;
    try{
      setState('PREPARING','loading_model');
      if(fusionArgs)current.phase='LOADING_MODEL';
      clearInterval(idleWatch);idleWatch=null;
      await sidecarClosing;
      if(sidecar&&(!sidecar.running||sidecarThreads!==threads||!retain||((evaluation||lastEvaluation)&&sidecarLane!==lane)))await closeSidecar();
      sidecarEvents=async e=>{
        if(e.type==='loaded'){
          metrics.model_load_s=e.model_load_s??null;metrics.model_cache_hits=(metrics.model_cache_hits||0)+(e.cache_hit?1:0);
          metrics.resident_model=retain?1:0;
          metrics.fusion_resident_bytes=fusionArgs&&retain&&Number.isSafeInteger(e.resident_bytes)?e.resident_bytes:0;
          residentAllocation=cuda&&metrics.fusion_resident_bytes&&loadedEvidence?.fingerprint?
            {owner:sidecar,uuid:cudaUuid(),fingerprint:loadedEvidence.fingerprint,digest:runtime.files_digest,bytes:metrics.fusion_resident_bytes}:null;
          if(fusionArgs){current.phase=doingWork;current.telemetry.model_load_ms=Number.isFinite(e.model_load_s)?e.model_load_s*1000:null;}
          setState(doingWork);
        }
        if(evaluation&&e.type==='evaluation_sample'){
          try{evaluation.sample(e.residency);}
          catch{stopSent=true;sidecar.kill();}
        }
        if(evaluation&&e.type==='evaluation_progress'){
          evaluation.progress(e);
          const memory=nativeMlx?(e.process_footprint_bytes??e.allocator_peak_bytes):e.allocator_peak_bytes;
          if(Number.isFinite(memory))governor.setSensors?.({worker_memory_bytes:memory});
          accountNow(e.compute_ms||0);
          current.sleepMs=governor.afterStep(e.compute_ms||0);
          onState({state,reason,task:publicTask(current),metrics:{...metrics}});
        }
        if(e.type==='step'){
          current.step=e.step;metrics.last_loss=e.loss;metrics.optimizer_steps++;metrics.busy_ms+=e.compute_ms||0;
          for(const k of ['peak_allocated_bytes','peak_reserved_bytes','mlx_peak_bytes'])if(Number.isFinite(e[k]))metrics[k]=Math.max(metrics[k]||0,e[k]);
          const memory=e.physical_footprint_bytes??e.peak_reserved_bytes??e.mlx_peak_bytes;
          if(Number.isFinite(memory))governor.setSensors?.({worker_memory_bytes:memory});
          if(e.compute_ms>0)metrics.tokens_per_s=Math.round(e.supervised_tokens/(e.compute_ms/1000)*10)/10;
          if(Number.isFinite(e.cpu_ms)&&e.wall_ms>0)metrics.cpu_fraction=Math.round(e.cpu_ms/e.wall_ms/logical*1000)/1000;
          accountNow(e.compute_ms||0);
          current.sleepMs=governor.afterStep(e.compute_ms||0);
          if(fusionArgs){
            current.telemetry.compute_ms+=(e.compute_ms??0);
            if(m.reliable){
              try{if(!stepStore().add(m.task_id,e))ev('fusion.step_telemetry_incomplete',{task_id:m.task_id,step:e.step});}
              catch{ev('fusion.step_telemetry_incomplete',{task_id:m.task_id,step:e.step});}
            }else void renewFusion(m,{phase:current.phase,step:e.step,loss:e.loss,bytes:metrics.bytes_in},{signal}).catch(()=>{});
          }
          else client.post(`/v2/tasks/${m.task_id}/progress`,{lease_id:m.lease_id,session_id:session.session_id,step:e.step,steps:m.local_steps,supervised_tokens:e.supervised_tokens_total,loss:e.loss,state:'TRAINING'},{signal}).catch(()=>{});
          onState({state,reason,task:publicTask(current),metrics:{...metrics}});
        }
        if(e.type==='permit_request')permitLoop(e).catch(err=>{
          ev('permit.error',{code:err.code??'INTERNAL'});sidecar?.kill();
        });
      };
      if(!sidecar){
        sidecarThreads=threads;
        sidecar=startSidecar({python:runtime.python,threads,extraEnv:runtime.extraEnv,onLog:l=>ev('sidecar.log',{line:l}),
          onEvent:e=>sidecarEvents?.(e)});
      }
      sidecarLane=lane;
      lastEvaluation=!!evaluation;
      if(current.runtimeExpected||cuda){
        const verify=()=>sidecar.kill();
        signal.addEventListener('abort',verify,{once:true});
        try{signal.throwIfAborted();current.runtimeLoaded=loadedEvidence=await probeLoaded(sidecar,current.runtimeExpected);}
        finally{signal.removeEventListener('abort',verify);}
      }
      if(fusionArgs){
        const owned=sidecar;
        watchdog=setInterval(()=>{
          if(governor.sensors.memory_pressure==='critical'&&sidecar===owned&&!stopSent){
            current.releaseReason='RESOURCE_POLICY_BLOCKED';stopSent=true;owned.kill();
          }
        },250);
        watchdog.unref?.();
      }
      async function permitLoop(e){
        const throttleUntil=performance.now()+current.sleepMs;
        if(current.sleepMs>0){
          evaluation?.governor('throttled','time_share');
          current.sleepMs=0;
        }
        let cacheReleased=false;
        const stepDecision=()=>{
          const d=computePolicy({phase:e.step===0||evaluation&&cuda?'preflight':'compute',memoryHeadroom:!!fusionArgs});
          if(d.run&&fusionArgs&&nativeMlx){
            const s=governor.sensors,budget=unifiedBudgetFromSensors(s,governor.policy);
            if(!budget||!validSampleAge(now()-(s.ram_observed_at??NaN)))return {run:false,reason:'sensor_unavailable_memory'};
            if(budget.available_bytes<budget.reserve_bytes)return {run:false,reason:'low_memory'};
          }
          return d;
        };
        for(;;){
          if(stopSent)return;
          if(stopping||lease.signal.aborted){stopSent=true;sidecar.send({cmd:'stop',id:e.id,reason:stopping?'stopping':'lease_lost'});return;}
          if(fusionArgs&&!governor.policy.fusion_training){stopSent=true;sidecar.send({cmd:'stop',id:e.id,reason:'policy:fusion_disabled'});return;}
          let d=stepDecision();
          if(fusionArgs&&(d.run||current.control&&current.control.state!=='RUNNING')){
            try{
              let localReady=d.run;
              if(localReady&&current.control?.state==='RESUME_REQUESTED'&&recheck)try{recheck();}catch{localReady=false;}
              const boundary=assignmentBoundary(current.control,{localReady});
              const reply=evaluation?await evaluation.permit(boundary):await renewFusion(m,
                {phase:current.phase,step:current.step,bytes:metrics.bytes_in,boundary},{signal});
              observeControl(current,reply?.control);
              if(terminalControl(current.control?.state)){
                stopSent=true;sidecar.send({cmd:'stop',id:e.id,reason:current.control.state});return;
              }
            }
            catch(error){
              if(stopSent||signal.aborted)continue;
              if(!transientRenew(error.renewCategory)||!['UNAVAILABLE','RATE_LIMITED'].includes(error.code)){
                stopSent=true;sidecar.send({cmd:'stop',id:e.id,reason:error.code||'fusion_lease'});return;
              }
              d={run:false,reason:'renew_'+error.renewCategory.toLowerCase()};
            }
            if(stopSent||stopping||lease.signal.aborted||!governor.policy.fusion_training)continue;
            if(d.run)d=stepDecision();
          }
          if(d.run&&current.control&&current.control.state!=='RUNNING')d={run:false,reason:'admin_pause'};
          if(d.run&&performance.now()<throttleUntil){
            setState(doingWork,'throttle');await sleep(Math.min(1000,Math.max(0,throttleUntil-performance.now())),signal);accountNow();continue;
          }
          if(d.run){
            if(e.step===0&&recheck)try{recheck();}catch(error){
              stopSent=true;sidecar.send({cmd:'stop',id:e.id,reason:current.releaseReason??error.code});return;
            }
            if(evaluation){
              if(pausedSince!==null)evaluation.governor('resumed',evaluation.reason??'policy');
              evaluation.reason=null;
              current.phase=e.step===0?'LOADING_MODEL':doingWork;
            }
            if(pausedSince!==null){
              const observed={event:'governor.resumed',assignment_id:m.task_id,at:now(),reason:pausedReason,paused_ms:performance.now()-pausedSince};
              if(fusionArgs)renewJournal(observed);
              current.governorEvent?.('resumed',pausedReason);
            }
            pausedSince=null;pausedReason=null;setState(doingWork);sidecar.send({cmd:'permit',id:e.id});return;
          }
          if(evaluation){
            evaluation.governor('paused',d.reason);
            current.phase='PAUSED';evaluation.reason=d.reason;
          }
          if(pausedReason!==d.reason){
            pausedReason=d.reason;
            if(fusionArgs)renewJournal({event:'governor.paused',assignment_id:m.task_id,at:now(),reason:d.reason});
            current.governorEvent?.('paused',d.reason);
          }
          pausedSince??=performance.now();setState('PAUSED',d.reason);
          if(!cacheReleased&&fusionArgs&&runtime.backend==='mlx'&&d.reason==='memory_warning'){
            cacheReleased=true;sidecar.send({cmd:'release_mlx_cache',id:e.id});
          }
          const hardBlock=['disabled','temperature','thermal_state','memory_pressure','low_memory','low_vram','sensor_unavailable_gpu','sensor_unavailable_memory','worker_memory_limit','strict_operation_unbounded','cpu_zero','gpu_zero'].includes(d.reason);
          if(hardBlock||d.reason!=='admin_pause'&&performance.now()-pausedSince>pauseHoldMs||
            current.control?.hold_until!=null&&current.control.hold_until<=serverNow()){
            if(fusionArgs)current.releaseReason=d.reason==='low_memory'?'INSUFFICIENT_RAM':d.reason==='low_vram'?'INSUFFICIENT_VRAM':'RESOURCE_POLICY_BLOCKED';
            stopSent=true;sidecar.send({cmd:'stop',id:e.id,reason:'policy:'+d.reason});return;
          }
          await sleep(1000,signal);
          lastAcc=performance.now();   // paused time is not budget time
        }
      }
      const call=fusionArgs?sidecar.call(evaluation?'fusion_evaluate':'fusion_train',{...fusionArgs,retain_model:retain}):sidecar.call('train',{task:{task_id:m.task_id,lease_id:m.lease_id,run_id:m.run_id,round:m.round,round_attempt:m.round_attempt,dataset_shard_hash:m.dataset_shard_hash,mask_checksum:m.mask_checksum,model_files_digest:m.model_files_digest,
        local_steps:m.local_steps,grad_accum:m.grad_accum,max_length:m.max_length,optimizer:m.optimizer,rank:m.rank,alpha:m.alpha,
        profile:p.id,targets:p.targets,layers:p.layers,expected_supervised_tokens:m.expected_supervised_tokens,base_adapter_hash:m.base_adapter_hash,frozen_A_hash:m.frozen_A_hash},
        paths:{task_dir:dir,model_dir:runtime.model_dir},backend:runtime.backend,retain_model:retain});
      const result=await call.promise;
      finished=true;
      return {...result,loaded_runtime:current.runtimeLoaded??null};
    }finally{
      clearInterval(watchdog);
      accountNow();
      sidecarEvents=null;
      if(!finished||!retain||stopping)await closeSidecar();
      else monitorResident();
    }
  }
  function recordFusionReceipt(entry,confirmed){
    if(confirmed.id!==entry.task.task_id||!['accepted','committed','cancelled'].includes(confirmed.status)||
      (confirmed.status!=='cancelled'&&confirmed.sha256!==entry.payload_sha256))
      throw new ComputeError('HASH_MISMATCH','Fusion receipt does not match its outbox entry');
    outbox.update(entry.key,{state:confirmed.status,result:confirmed,last_status_check:now(),closed_at:now()});
    if(entry.state!=='accepted'&&confirmed.status!=='cancelled'){
      metrics.tasks_accepted++;metrics.accepted_tokens+=entry.meta.tokens;
      ev('fusion.accepted',{bytes:entry.bytes});
    }
    if(confirmed.status==='committed')ev('fusion.committed',{checkpoint:confirmed.checkpoint,round:confirmed.round});
  }
  async function reconcileFusion(){
    const waiting=outbox.accepted().filter(e=>e.scope===fusionScope&&e.state==='accepted'&&now()-(e.last_status_check??0)>=10000);
    for(const entry of waiting.slice(0,4)){
      const status=await client.get(`/v2/fusion/work/${entry.task.task_id}/status`,{signal:abort.signal});
      recordFusionReceipt(entry,status);
    }
  }
  async function deliverFusion(entry,signal){
    const uploadStarted=performance.now();
    const base=`/v2/fusion/work/${entry.task.task_id}`;
    const status=await client.get(base+'/status',{signal});
    if(status.status!=='pending'){recordFusionReceipt(entry,status);if(entry.task.reliable)stepStore().forget(entry.task.task_id);return;}
    if(entry.task.reliable){
      const store=stepStore();
      let batch=store.batch(entry.task.task_id);
      while(batch.length){
        const reply=await renewFusion(entry.task,{step:entry.task.local_steps,phase:'UPLOADING'},{signal,delivery:true});
        if(terminalControl(reply.control?.state))throw new ComputeError('STALE','Fusion assignment was terminated');
        const remaining=store.batch(entry.task.task_id);
        if(remaining[0]?.step===batch[0].step)break;
        batch=remaining;
      }
    }
    const route=base+'/upload';
    const source=outbox.file(entry.key);
    const artifact=await indexArtifact(source,{chunk:STREAM_CHUNK,expectedHash:entry.payload_sha256,signal});
    const started=await client.post(route+'/begin',{artifact,tokens:entry.meta.tokens},{signal});
    let confirmed=started.receipt;
    if(!confirmed){
      const missing=new Set(started.missing);
      let i=0;
      await indexArtifact(source,{chunk:STREAM_CHUNK,expectedHash:entry.payload_sha256,signal,onChunk:async(part,bytes)=>{
        const index=i++;
        if(!missing.has(index))return;
        if(!governor.policy.fusion_training||!networkDecision().run)throw new ComputeError('STOPPED','Fusion transfer paused by local policy');
        await client.put(`${route}/parts/${index}?sha256=${part.sha256}`,bytes,{signal,payload:true,maxPayload:trafficRemaining()});
      }});
      const elapsed=performance.now()-uploadStarted;
      const telemetry=entry.meta.telemetry;
      confirmed=await client.post(route+'/complete',{receipt:entry.meta.worker_receipt,
        ...(telemetry?{telemetry:{...telemetry,upload_ms:elapsed,wall_ms:telemetry.wall_ms+elapsed}}:{})}, {signal});
    }
    recordFusionReceipt(entry,confirmed);
    if(entry.task.reliable)stepStore().forget(entry.task.task_id);
  }
  async function claimFusion(){
    const pending=fusionEntries()[0];
    if(pending){
      try{await deliverFusion(pending,abort.signal);}
      catch(error){
        if(['LEASE_EXPIRED','STALE','NOT_OWNER','DUPLICATE_DIFFERENT'].includes(error.code))outbox.update(pending.key,{state:'expired',closed_at:now()});
        else if(['HASH_MISMATCH','TOKEN_MISMATCH'].includes(error.code)){
          outbox.update(pending.key,{state:'quarantined',last_error:{code:error.code},closed_at:now()});
          if(pending.task.reliable)stepStore().forget(pending.task.task_id);
          ev('fusion.result_quarantined',{code:error.code,task_id:pending.task.task_id});
        }
        else throw error;
      }
      return true;
    }
    if(runtimeMismatch)return false;
    const r=await client.post('/v2/fusion/work/claim',{consent:true,backend:runtime.backend,model_sha256:runtime.files_digest,available_bytes:trafficRemaining(),worker_instance:workerInstance,
      storage_downloads:governor.policy.fusion_peer_downloads},{signal:abort.signal});
    fusionWaiting=!r.task&&r.decision?.run_id?r.decision:null;
    if(!r.task)return false;
    // The signing key comes from the already pinned and authenticated coordinator connection.
    const f=verifyEnvelope(r.task,r.public_key);
    if(f.kind!=='worker-task'||f.device!==identity.device_id||!/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(f.id)||
      f.model_sha256!==runtime.files_digest||f.artifacts?.length!==2||f.expires<=serverNow()||
      !['backbone','ram','vram'].every(k=>Number.isSafeInteger(f.requirements?.[k])&&f.requirements[k]>=0)||
      (f.parameter_mask!==undefined&&(!Array.isArray(f.parameter_mask)||!f.parameter_mask.length||
        !Number.isSafeInteger(f.result_bytes)||f.result_bytes<4||f.parameter_mask.some(t=>typeof t!=='string')))||
      f.artifacts.find(a=>a.kind==='expert')?.sha256!==f.parent||!f.artifacts.some(a=>a.kind==='train'))
      throw new ComputeError('INVALID_SCHEMA','Fusion assignment does not match this worker');
    if(interrupted.has(f.id)){
      await client.post(`/v2/fusion/work/${f.id}/release`,{reason:'RESTART_REQUIRED'},{signal:abort.signal});
      interrupted.delete(f.id);stepStore().forget(f.id);return true;
    }
    const checkMemory=()=>{
      const s=governor.sensors,g=s?.gpu??{},ram=s?.ram_available_bytes??s?.ram_free_bytes;
      const vram=availableVram({free:g.memory_free_bytes,used:g.memory_used_bytes,total:g.memory_total_bytes}).bytes;
      const local=governor.policy.max_worker_mem_gib;
      const at=now();
      if(!validSampleAge(at-(s?.ram_observed_at??NaN))||
        (cuda&&(!cudaUuid()||g.cuda_device_uuid!==cudaUuid()||!validSampleAge(at-(g.observed_at??NaN))||!Number.isFinite(g.temperature_c)))){
        current.releaseReason='TELEMETRY_STALE';throw new ComputeError('STOPPED','Fusion assignment needs fresh resource telemetry');
      }
      if(runtime.backend==='mlx'){
        const result=assessUnifiedMemory(f.requirements.unified_memory,unifiedBudgetFromSensors(s,governor.policy),
          {warm:residentDigest()===f.model_sha256,workerLimit:local==null?null:Math.floor(local*2**30)});
        if(result.code){current.releaseReason=result.code;throw new ComputeError('STOPPED','Fusion assignment exceeds local unified memory budget',result);}
        return;
      }
      const allocation=cudaResident();
      const result=assessTrainingMemory(f.requirements,{ram,vram,backend:runtime.backend,
        ramReserve:Math.ceil(governor.policy.min_free_ram_gib*2**30),vramReserve:Math.ceil(governor.policy.min_free_vram_gib*2**30),
        workerLimit:local==null?null:Math.floor(local*2**30),resident:allocation?.digest===f.model_sha256?allocation.bytes:0});
      if(result.code){
        current.releaseReason=result.code;
        throw new ComputeError('STOPPED','Fusion assignment exceeds current local memory limits',result);
      }
    };
    const m={task_id:f.id,lease_id:f.id,experiment_id:f.run,run_id:f.run,round:f.round??1,local_steps:f.training.local_steps,expected_supervised_tokens:f.expected_tokens,
      lease_expires_at:f.expires,round_deadline_at:f.round_deadline_at??f.expires+24*3600000,reliable:!!f.runtime_evidence};
    const lease=maintainLease({task:m,renew:async signal=>{
      const reply=await renewFusion(m,{phase:current?.phase,step:current?.step??0,bytes:metrics.bytes_in},{signal});
      if(current?.manifest===m)observeControl(current,reply.control);
      if(terminalControl(reply.control?.state))throw new ComputeError('STALE','Fusion assignment was terminated');
      return {lease_expires_at:reply.expires};
    },serverNow,onEvent:ev});
    const started=performance.now();
    const governorEvents=[];
    current={manifest:m,lease,step:0,sleepMs:0,phase:'DOWNLOADING',telemetry:{compute_ms:0},runtimeExpected:f.runtime_evidence,
      requestRestart:signal=>client.post(`/v2/fusion/work/${f.id}/release`,{reason:'RESTART_REQUIRED'},{signal}),
      governorEvent:(kind,reason)=>{if(governorEvents.length<128)governorEvents.push({kind,reason,at_ms:performance.now()-started});}};
    const signal=AbortSignal.any([abort.signal,lease.signal]);
    const working=path.join(stateDir,'tasks','fusion-'+f.id);
    fs.mkdirSync(working,{recursive:true,mode:0o700});
    let persisted=false,computing=false;
    try{
      checkMemory();
      await verifyAssignmentRuntime(f.runtime_evidence,signal);
      const disk=createStreamStore(path.join(stateDir,'fusion-cache'),{quotaBytes:governor.policy.cache_limit_gib*2**30,onEvent:progress=>ev('fusion.download',progress)});
      const files={};
      setState('PREPARING','fetching_artifacts');
      observeControl(current,(await renewFusion(m,{phase:current.phase},{signal})).control);
      for(const artifact of f.artifacts){
        checkStreamLayout(artifact);
        const peer=artifact.kind==='expert'&&governor.policy.fusion_peer_downloads?createStorageDownload(r.storage,{
          key:r.public_key,task:f.id,artifact,identity,permit:()=>governor.trafficRemaining('lan'),now:serverNow,
          onTraffic:(bytes,direction)=>governor.accountTraffic(bytes,direction,'lan'),onEvent:ev}):null;
        try{
          const allowed=()=>{if(!governor.policy.fusion_training||!networkDecision().run)
            throw new ComputeError('STOPPED','Fusion download paused by local policy');};
          const received=await disk.receive(artifact,async(part,i,opts)=>{
            const fallback=async()=>{
              allowed();
              if(trafficRemaining()<part.bytes)throw new ComputeError('TRAFFIC_CAP','checkpoint part exceeds the remaining traffic budget');
              return (await client.get(`/v2/fusion/work/${f.id}/parts/${part.sha256}`,{payload:true,json:false,maxPayload:opts.maxBytes,signal})).bytes;
            };
            allowed();
            return peer&&governor.policy.fusion_peer_downloads?peer.part(part,i,opts,fallback):fallback();
          },{permit:trafficRemaining,signal});
          files[artifact.kind]={...received,hash:artifact.sha256};
        }finally{peer?.close();}
      }
      lease.check();
      const pre=governor.decide({phase:'preflight'});
      if(!pre.run){current.releaseReason='RESOURCE_POLICY_BLOCKED';throw new ComputeError('STOPPED','policy:'+pre.reason);}
      checkMemory();
      current.telemetry.download_ms=performance.now()-started;
      const resultPath=path.join(working,'result.safetensors');
      computing=true;
      const trained=await train(m,null,working,lease,{backend:runtime.backend,model_files_digest:runtime.files_digest,expert:f.spec,
        checkpoint_sha256:f.parent,rows_sha256:files.train.hash,max_length:f.max_length,training:f.training,expected_supervised_tokens:f.expected_tokens,
        ...(f.parameter_mask?{parameter_mask:f.parameter_mask}:{}),
        paths:{model_dir:runtime.model_dir,checkpoint:files.expert.file,rows:files.train.file,result:resultPath}},checkMemory);
      if(nativeMlx&&governor.sensors.memory_pressure==='critical'){
        current.releaseReason='RESOURCE_POLICY_BLOCKED';
        throw new ComputeError('STOPPED','critical memory pressure before staging the Fusion update');
      }
      if(trained.steps!==m.local_steps||trained.supervised_tokens!==f.expected_tokens||trained.frozen_unchanged!==true)
        throw new ComputeError('TOKEN_MISMATCH','Fusion result differs from its supervised budget');
      const telemetry={...current.telemetry,
        wall_ms:performance.now()-started,peak_allocated_bytes:trained.peak_allocated_bytes,peak_reserved_bytes:trained.peak_reserved_bytes,
        mlx_peak_bytes:trained.mlx_peak_bytes,physical_footprint_bytes:trained.physical_footprint_bytes};
      const record=m.reliable?{format:'kvalah-fusion-training-receipt/1',assignment_id:f.id,device_id:identity.device_id,
        round_contract_sha256:f.round_contract_sha256??null,parent_sha256:f.parent,train_sha256:files.train.hash,runtime:trained.loaded_runtime,
        steps:trained.steps,supervised_tokens:trained.supervised_tokens,update_sha256:trained.sha256,metrics:measuredTrainingMetrics(telemetry),
        governor_events:governorEvents,frozen_unchanged:true,status:'UPDATE_READY'}:null;
      const workerReceipt=record?{record,signature:signJSON(identity.private_key,record)}:undefined;
      const saved=outbox.putFile(m,resultPath,trained.sha256,{tokens:trained.supervised_tokens,telemetry,worker_receipt:workerReceipt},{scope:fusionScope});
      persisted=true;
      current.updateStaged=true;
      current.phase='UPLOADING';
      setState('UPLOADING');
      await deliverFusion(saved,abort.signal);
      return true;
    }catch(error){
      if(error.code==='RUNTIME_MISMATCH')current.releaseReason='RUNTIME_MISMATCH';
      else if(m.reliable&&computing&&!persisted&&!terminalControl(current.control?.state)){
        current.releaseReason??='RESTART_REQUIRED';interrupted.add(f.id);
      }
      throw error;
    }finally{
      if(!persisted&&current?.releaseReason&&!stopping)await client.post(`/v2/fusion/work/${f.id}/release`,{reason:current.releaseReason},
        {signal:abort.signal}).then(()=>{interrupted.delete(f.id);if(m.reliable)stepStore().forget(f.id);}).catch(()=>{});
      lease.stop();current=null;
      if(fs.existsSync(working))fs.rmSync(working,{recursive:true,force:true});
    }
  }
  async function main(){
    let backoff=2000;
    await heartbeat();
    while(!stopping){
      try{
        if(!session||linkError){await sleep(1000,abort.signal);continue;}
        if(session.state==='pending'){setState('CONNECTING','pending_approval');await sleep(2000,abort.signal);continue;}
        if(networkDecision().run&&await remoteEvaluation.reconcile(session.session_id,abort.signal)){backoff=2000;continue;}
        const pending=entries()[0];
        if(pending){await deliver(pending);continue;}
        const d=governor.decide({phase:'admission'});
        const network=networkDecision();
        if(d.run&&!network.run){if(network.reason==='traffic_cap')blockedByTraffic();else setState('PAUSED',network.reason);await sleep(2000,abort.signal);continue;}
        if(!d.run){setState('PAUSED',d.reason);await sleep(2000,abort.signal);continue;}
        if(runtimeMismatch||runtimeRefreshNeeded){
          setState('PAUSED',runtimeMismatch?'RUNTIME_MISMATCH':'runtime_checking');
          await sleep(1000,abort.signal);continue;
        }
        if(await remoteEvaluation.claim({session:session.session_id,signal:abort.signal,onJob:job=>{current=job;},
          execute:(m,lease,args,check)=>train(m,null,null,lease,args,check),onPreparing:()=>setState('PREPARING','fetching_artifacts')})){backoff=2000;continue;}
        if(governor.policy.fusion_training&&client.features?.includes('fusion-work-v2')&&await claimFusion()){backoff=2000;continue;}
        if(runtime.profile_id&&trafficRemaining()<trainableCount(getProfile(runtime.profile_id))*4+64*1024){
          blockedByTraffic();await sleep(3000,abort.signal);continue;
        }
        const r=await client.post('/v2/tasks/claim',{session_id:session.session_id,capabilities:advertisedCapabilities(),available_payload_bytes:trafficRemaining()},{signal:abort.signal});
        if(r.reason==='insufficient_traffic_budget'){
          blockedByTraffic();await sleep(10000,abort.signal);continue;
        }
        if(!r.task){
          const waiting=governor.policy.fusion_training&&r.reason==='no_running_experiment'?fusionWaiting:null;
          setState(waiting||r.reason==='waiting_round'?'WAITING_ROUND':'IDLE',waiting?.code??r.reason);
          backoff=2000;
          await sleep(jitter(Math.min(30,r.retry_after_s||5)*1000),abort.signal);continue;
        }
        await runTask(r.task,r.signature);
        backoff=2000;
      }catch(e){
        if(stopping)break;
        if(connectionFailure(e)){failedConnection(e);continue;}
        setState('ERROR_RECOVERABLE',e.code||'error',{message:e.message});ev('worker.error',{code:e.code,message:e.message});
        if(e.rpc)recordRpcError('rpc.error',e);
        await sleep(jitter(backoff),abort.signal);backoff=Math.min(30000,backoff*2);
      }
    }
  }
  return {
    start(){if(!loop){stopping=false;abort=new AbortController();
      loop=main().finally(async()=>{await closeSidecar();await Promise.allSettled([refreshingRuntime,maintenance,heartbeatInFlight]);stepOutbox?.close();stepOutbox=null;client.close?.();loop=null;});}return loop;},
    async stop(){
      stopping=true;setState('STOPPING',current?'safe_boundary':null);
      const job=current;
      if(job?.runtimeExpected&&!job.updateStaged)void job.requestRestart?.(AbortSignal.timeout(1500)).catch(()=>{});
      abort.abort();
      try{sidecar?.send({cmd:'stop',id:'*',reason:'stopping'});}catch{}
      const grace=setTimeout(()=>sidecar?.kill(),12000);
      await loop?.catch(()=>{});clearTimeout(grace);clearTimeout(hb);client.close?.();governor.save();
      setState('STOPPED');
    },
    get state(){return {state,reason,task:current?publicTask(current):null,metrics:{...metrics},last_accepted:lastAccepted,outbox:entries().length,last_rpc_error:lastRpcError,session:session?{state:session.state}:null,runtime_evidence:loadedEvidence,
      connection:{state:linkError?(stopping?'BLOCKED':'RETRY_WAIT'):lastHeartbeat?'CONNECTED':'CONNECTING',
        last_heartbeat_at:lastHeartbeat,error:linkError,retry_at:retryAt,attempt:failures,
        protocol_version:client.protocolVersion??null,runtime_checking:runtimeRefreshNeeded||!!refreshingRuntime}};},
    outbox,client
  };
}
