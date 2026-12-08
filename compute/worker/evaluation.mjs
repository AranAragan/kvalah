import fs from 'node:fs';
import path from 'node:path';
import {ComputeError} from '../protocol/errors.mjs';
import {hashJSON} from '../protocol/hash.mjs';
import {signJSON} from '../protocol/sign.mjs';
import {PINNED} from '../registry.mjs';
import {availableVram,validSampleAge} from '../fusion/admission.mjs';
import {checkEvaluationAssignment,cudaEvaluationHardware,evaluationMemoryFit,evaluationRowsHash,evaluationSplit,EVALUATION_FEATURE,EVALUATION_VERSION} from '../fusion/evaluation-protocol.mjs';
import {terminalControl} from '../fusion/assignment-control.mjs';
import {runtimeIdentity} from '../fusion/unified-memory.mjs';
import {verifyEnvelope} from '../fusion/registry.mjs';
import {createStreamStore} from '../fusion/stream.mjs';
import {unifiedBudgetFromSensors} from '../fusion/unified-memory.mjs';
import {maintainLease} from './lease.mjs';

const route='/v2/fusion/evaluation';
const terminal=['LEASE_EXPIRED','STALE','NOT_OWNER','DUPLICATE_DIFFERENT','TOKEN_MISMATCH','NONFINITE','INVALID_SCHEMA','BAD_SIGNATURE'];

export function createRemoteEvaluationWorker({stateDir,scope,client,outbox,identity,runtime,governor,capabilities,now,serverNow,networkDecision,
  trafficRemaining,ev,residentDigest,residentBytes=()=>0,watchRenew=(_id,fn)=>fn(),checkRuntime=()=>null}){
  const entries=()=>outbox.pending().filter(e=>e.scope===scope);
  const supported=()=>client.features?.includes(EVALUATION_FEATURE)&&['cuda','mlx'].includes(runtime.backend);

  async function reconcile(session,signal){
    if(!supported())return false;
    const saved=entries()[0];
    if(!saved)return false;
    const id=saved.task.task_id;
    const lookup=route+'/'+id;
    const query='?session_id='+encodeURIComponent(session);
    try{
      const envelope=JSON.parse(outbox.bytes(saved.key).toString('utf8'));
      const expected=hashJSON(envelope);
      const status=await client.get(lookup+'/status'+query,{signal});
      const result=status.status==='COMPLETE'?status:await client.post(lookup+'/receipt',{session_id:session,envelope},{signal});
      if(result.status!=='COMPLETE'||result.assignment_id!==id||result.evaluation_id!==saved.task.run_id||result.receipt_sha256!==expected)
        throw new ComputeError('DUPLICATE_DIFFERENT','evaluation receipt does not match the Coordinator acknowledgement');
      outbox.update(saved.key,{state:'committed',closed_at:now(),result});
      ev('fusion.evaluation_committed',{assignment_id:id,receipt_sha256:expected});
    }catch(error){
      if(!terminal.includes(error.code)&&error.code!=='HASH_MISMATCH')throw error;
      outbox.update(saved.key,{state:['LEASE_EXPIRED','STALE'].includes(error.code)?'expired':'quarantined',
        closed_at:now(),last_error:{code:error.code}});
      ev('fusion.evaluation_receipt_rejected',{assignment_id:id,code:error.code});
    }
    return true;
  }

  function memoryCheck(f,job){
    const s=governor.sensors,g=s?.gpu??{},backend=runtime.backend,local=governor.policy.max_worker_mem_gib;
    const at=now();
    if(!validSampleAge(at-(s?.ram_observed_at??NaN))||
      (backend==='cuda'&&(!g.cuda_device_uuid||g.cuda_device_uuid!==capabilities().cuda_device_uuid||
        !validSampleAge(at-(g.observed_at??NaN))||!Number.isFinite(g.temperature_c)))){
      job.releaseReason='TELEMETRY_STALE';
      throw new ComputeError('STOPPED','evaluation requires fresh resource telemetry');
    }
    // The cold probe already reserved the full working set. Between its cold and warm passes
    // there is no second model load; the live Governor still checks pressure and worker limits.
    if(f.operation==='preflight'&&job.evaluation.residency==='warm')return;
    const vram=availableVram({free:g.memory_free_bytes,used:g.memory_used_bytes,total:g.memory_total_bytes}).bytes;
    const fit=evaluationMemoryFit(f.memory_requirements,{backend,ram:s?.ram_available_bytes??s?.ram_free_bytes,vram,
      unified:unifiedBudgetFromSensors(s,governor.policy),workerLimit:local==null?null:Math.floor(local*2**30),
      warm:f.operation==='evaluate'&&residentDigest()===f.model_sha256,residentBytes:Math.min(f.footprint.model_bytes,residentBytes()),
      ramReserve:Math.ceil(governor.policy.min_free_ram_gib*2**30),vramReserve:Math.ceil(governor.policy.min_free_vram_gib*2**30)});
    if(fit.code){
      job.releaseReason=fit.code;
      throw new ComputeError('STOPPED','evaluation exceeds the local memory budget',fit);
    }
  }

  function systemSample(){
    const s=governor.sensors;
    const available=s?.ram_available_bytes??s?.ram_free_bytes;
    const pressure=s?.memory_pressure??'unavailable';
    return {available:Number.isSafeInteger(available)&&validSampleAge(now()-(s?.ram_observed_at??NaN))?available:null,pressure};
  }

  async function claim({session,signal,onJob,execute,onPreparing}){
    if(!supported()||governor.policy.fusion_training!==true)return false;
    const reply=await client.post(route+'/claim',{session_id:session,protocol_version:EVALUATION_VERSION,consent:true,
      backend:runtime.backend,model_sha256:runtime.files_digest,available_bytes:trafficRemaining()},{signal});
    if(!reply.task)return false;
    const f=checkEvaluationAssignment(verifyEnvelope(reply.task,reply.public_key),
      {device:identity.device_id,backend:runtime.backend,model:runtime.files_digest,runtime:capabilities().runtime,at:serverNow()});
    if(f.evaluation_hardware&&hashJSON(f.evaluation_hardware)!==hashJSON(cudaEvaluationHardware(capabilities().cuda_device_uuid)))
      throw new ComputeError('RUNTIME_MISMATCH','evaluation calibration belongs to a different CUDA device');
    const pinned=PINNED[runtime.profile_id]?.['cuda-nf4'];
    if(!pinned||f.source_repo!==pinned.source_repo||f.model_provenance.source_repo!==pinned.source_repo||
      f.source_revision!==pinned.source_revision||f.model_variant!==runtime.variant_id)
      throw new ComputeError('MODEL_UNVERIFIED','evaluation provenance differs from the locally supported official model');
    const m={task_id:f.assignment_id,lease_id:f.assignment_id,run_id:f.evaluation_id,experiment_id:f.evaluation_id,
      local_steps:f.operation==='preflight'?4:f.expected_rows*(f.evaluation_mode==='paired'?2:1),
      expected_supervised_tokens:f.expected_supervised_tokens,lease_expires_at:f.lease_expires_at,round_deadline_at:f.expiration};
    const endpoint=route+'/'+f.assignment_id;
    let job, persisted=false, sampleWatch, scratch;
    let controlAt=-Infinity;
    const began=performance.now();
    const events=[],samples={};
    const pressures={unavailable:0,normal:1,warning:2,critical:3};
    let pressure='unavailable';
    const renew=async (requestSignal,boundary)=>{
      const reply=await watchRenew(f.assignment_id,()=>client.post(endpoint+'/renew',{session_id:session,phase:job.phase,rows:job.step,
        pass:job.evaluation.pass,reason:job.evaluation.reason,boundary},{signal:requestSignal}));
      controlAt=performance.now();
      if(terminalControl(reply.control?.state)&&!boundary)throw new ComputeError('STALE','evaluation assignment was terminated');
      return {...reply,lease_expires_at:reply.expires};
    };
    const lease=maintainLease({task:m,renew,serverNow,onEvent:ev});
    const owned=AbortSignal.any([signal,lease.signal]);
    function accountSample(){
      const s=systemSample(),active=samples[job.evaluation.residency];
      if(pressures[s.pressure]>pressures[pressure])pressure=s.pressure;
      if(active){
        if(s.available!==null)active.system_available_min_bytes=Math.min(active.system_available_min_bytes,s.available);
        if(pressures[s.pressure]>pressures[active.memory_pressure])active.memory_pressure=s.pressure;
      }
    }
    job={manifest:m,lease,step:0,sleepMs:0,phase:'DOWNLOADING',telemetry:{compute_ms:0},runtimeExpected:f.runtime_evidence??capabilities().runtime_check?.evidence,
      requestRestart:signal=>client.post(endpoint+'/release',{session_id:session,reason:'WORKER_STOPPED'},{signal}),evaluation:{
      operation:f.operation,pass:null,reason:null,residency:null,
      async permit(boundary){
        if(performance.now()-controlAt>=1500||job.phase==='PAUSED'||boundary)return renew(owned,boundary);
      },
      progress(e){
        job.step=f.operation==='preflight'?(this.residency==='warm'?(f.evaluation_mode==='paired'?2:1):0)+e.rows:e.rows;
        this.pass=e.pass;
        accountSample();
      },
      sample(residency){
        const s=systemSample();
        if(s.available===null){
          job.releaseReason='TELEMETRY_STALE';
          throw new ComputeError('STOPPED','evaluation preflight requires measured system memory');
        }
        this.residency=residency;
        samples[residency]={system_available_start_bytes:s.available,system_available_min_bytes:s.available,memory_pressure:s.pressure};
      },
      governor(kind,reason){
        const prev=events.at(-1);
        if(events.length<128&&(prev?.kind!==kind||prev.reason!==reason))events.push({kind,reason,at_ms:performance.now()-began});
      }
    }};
    onJob(job);
    try{
      memoryCheck(f,job);
      await checkRuntime(job.runtimeExpected,owned);
      onPreparing();
      await renew(owned);
      const names={};
      if(f.artifacts.length){
        const disk=createStreamStore(path.join(stateDir,'fusion-cache'),{quotaBytes:governor.policy.cache_limit_gib*2**30,
          onEvent:p=>ev('fusion.evaluation_download',p)});
        for(const artifact of f.artifacts){
          const received=await disk.receive(artifact,async(part,i,opts)=>{
            if(governor.policy.fusion_training!==true||!networkDecision().run)throw new ComputeError('STOPPED','evaluation download paused by local policy');
            if(trafficRemaining()<part.bytes)throw new ComputeError('TRAFFIC_CAP','evaluation part exceeds the remaining traffic budget');
            return (await client.get(endpoint+'/parts/'+part.sha256+'?session_id='+encodeURIComponent(session),
              {payload:true,json:false,maxPayload:opts.maxBytes,signal:owned})).bytes;
          },{permit:trafficRemaining,signal:owned});
          names[artifact.kind]=received.file;
        }
      }
      lease.check();
      memoryCheck(f,job);
      accountSample();
      sampleWatch=setInterval(accountSample,250);sampleWatch.unref?.();
      if(f.operation==='preflight'){
        const tasks=path.resolve(stateDir,'tasks');
        const stat=fs.statfsSync(tasks);
        if(stat.bavail*stat.bsize<f.memory_requirements.disk_bytes)throw new ComputeError('DISK_SPACE','evaluation preflight scratch space is unavailable');
        scratch=fs.mkdtempSync(path.join(tasks,'evaluation-'+f.assignment_id+'-'));
      }
      const result=await execute(m,lease,{backend:f.backend,operation:f.operation,evaluation_mode:f.evaluation_mode,
        model_files_digest:f.model_sha256,adapter_schema:f.adapter_schema,checkpoint_sha256:f.checkpoint_sha256,
        split:evaluationSplit(f),rows_sha256:evaluationRowsHash(f),dataset_manifest_sha256:f.dataset_manifest_sha256,
        max_length:f.context,expected_rows:f.expected_rows,expected_supervised_tokens:f.expected_supervised_tokens,
        paths:{model_dir:runtime.model_dir,rows:names[evaluationSplit(f)],checkpoint:names.checkpoint,manifest:names.manifest,probe_dir:scratch}},
        ()=>memoryCheck(f,job));
      accountSample();
      lease.check();
      if(pressure==='critical'||governor.policy.fusion_training!==true||
        (f.operation==='preflight'&&Object.values(samples).some(s=>s.memory_pressure==='warning'))){
        job.releaseReason='RESOURCE_POLICY_BLOCKED';
        throw new ComputeError('STOPPED','evaluation stopped before staging the result');
      }
      const ids=Object.fromEntries(['assignment_id','evaluation_id','device_id','model_sha256','checkpoint_sha256','validation_sha256',
        'dataset_manifest_sha256','backend','source_revision','quantization','evaluation_mode'].map(key=>[key,f[key]]));
      if(f.runtime_evidence)Object.assign(ids,{split:evaluationSplit(f),rows_sha256:evaluationRowsHash(f),runtime_evidence:result.loaded_runtime});
      const record=f.operation==='preflight'?{
        ...ids,version:EVALUATION_VERSION,method:'fusion-evaluation-cold-warm-v1',profile:f.memory_profile,
        recorded_at:Math.floor(serverNow()),expires_at:Math.floor(serverNow())+7*24*3600000,
        samples:result.samples.map(s=>({residency:s.residency,allocator_peak_bytes:s.allocator_peak_bytes,
          process_peak_bytes:s.process_peak_bytes,process_baseline_bytes:s.process_baseline_bytes,...samples[s.residency]}))
      }:{...ids,runtime:result.loaded_runtime?.runtime??runtimeIdentity(capabilities().runtime),status:'COMPLETE',passes:result.passes,model_load_ms:result.model_load_ms,
        allocator_peak_bytes:result.allocator_peak_bytes,process_peak_bytes:result.process_peak_bytes,wall_ms:performance.now()-began,
        memory_pressure:pressure,governor_events:events};
      const envelope={record,signature:signJSON(identity.private_key,record)};
      outbox.put(m,Buffer.from(JSON.stringify(envelope)),{evaluation_id:f.evaluation_id},{scope});
      persisted=true;
      job.updateStaged=true;
      job.phase='DELIVERING';
      await reconcile(session,signal);
    }catch(error){
      if(!persisted&&!signal.aborted){
        const reason=job.releaseReason??(error.code==='STOPPED'?'WORKER_STOPPED':error.code??'UNAVAILABLE');
        await client.post(endpoint+'/release',{session_id:session,reason},{signal}).catch(()=>{});
      }
      throw error;
    }finally{
      clearInterval(sampleWatch);lease.stop();onJob(null);
      if(scratch)try{fs.rmSync(scratch,{recursive:true,force:true});}catch(e){ev('fusion.evaluation_cleanup',{code:e.code});}
    }
    return true;
  }
  return {claim,reconcile};
}
