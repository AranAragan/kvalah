import {applyFusionCalibration,assessTrainingMemory,availableVram,fusionFootprint,fusionMemoryMinimum,validSampleAge} from './admission.mjs';
import {assessUnifiedMemory,unifiedBudget,unifiedRequirements,UNIFIED_MEMORY_VERSION} from './unified-memory.mjs';

const guidance={FUSION_DISABLED:'enable_fusion',DEVICE_OFFLINE:'connect_device',HEARTBEAT_EXPIRED:'refresh_heartbeat',
  DEVICE_NOT_APPROVED:'approve_device',DEVICE_DRAINED:'resume_device',BACKEND_INCOMPATIBLE:'configure_backend',
  MODEL_DIGEST_MISMATCH:'verify_model',PREFLIGHT_REQUIRED:'run_preflight',CONTEXT_UNSUPPORTED:'check_context',
  INSUFFICIENT_VRAM:'free_vram_or_choose_device',INSUFFICIENT_RAM:'free_ram_or_choose_device',INSUFFICIENT_DISK:'free_disk',
  TRAFFIC_CAP:'wait_for_traffic_budget',THERMAL_LIMIT:'cool_device',TEMPERATURE_UNAVAILABLE:'restore_gpu_sensor',
  TELEMETRY_STALE:'refresh_hardware_sample',RESOURCE_POLICY_BLOCKED:'review_resource_policy',DEVICE_BUSY:'wait_for_device',
  ASSIGNMENT_MISMATCH:'check_assignment',NO_COMPATIBLE_TASK:'wait_for_compatible_task',WAITING_FOR_AGGREGATION:'wait_for_aggregation',
  WAITING_FOR_EVALUATION:'wait_for_evaluation',RUNTIME_MISMATCH:'check_runtime',WAITING_FOR_NAMED_WORKER:'wait_for_device'};

export function fusionDecision(code,{run,device,round,required=null,available=null,at}){
  return {code,expert_id:run?.expert??null,run_id:run?.id??null,round:round??null,device_id:device??null,
    required,available,at,remediation:guidance[code]??null};
}

export function fusionEligibility(device,{expert,cfg,task,compatible,busy=false,payloadBudget,at,calibration=null,modelDigest=null}){
  const m=device.metrics??{},c=device.capabilities??{},backend=c.backend;
  const runtime=backend==='cuda'?'cuda-nf4':backend==='mlx'?'mlx':'torch-cpu';
  const transport=m.fusion_transport_age_ms,heartbeat=device.heartbeat_age_ms;
  // Legacy clients may omit the version. They must still deliver fresh numeric samples.
  const fresh=key=>validSampleAge(heartbeat)&&validSampleAge(transport)&&validSampleAge(m[key])&&
    validSampleAge(m[key]+heartbeat+transport);
  const gpu=availableVram({free:m.vram_free_bytes,used:m.vram_used_bytes,total:m.vram_total_bytes??c.memory_total_bytes});
  const temperature=m.temperature_c??null;
  const pooled=m.unified_memory;
  const unified=backend==='mlx'&&pooled?.version===UNIFIED_MEMORY_VERSION?unifiedBudget({available:pooled.available_bytes,
    reserve:pooled.reserve_bytes,total:pooled.total_bytes,pressure:pooled.pressure,source:pooled.source}):null;
  const available={ram_bytes:m.ram_available_bytes??null,vram_bytes:gpu.bytes,vram_source:gpu.source,
    disk_bytes:m.fusion_cache_bytes??null,traffic_bytes:Math.min(payloadBudget??Infinity,m.traffic_remaining??0),temperature_c:temperature,
    gpu_sample_age_ms:m.gpu_sample_age_ms??null,ram_sample_age_ms:m.ram_sample_age_ms??null,heartbeat_age_ms:heartbeat??null,
    transport_age_ms:transport??null,...(backend==='mlx'?{unified_memory:unified,ram_bytes:unified?.available_bytes??null}:null)};
  const resultBytes=(task.result_bytes??expert.bytes)+1024**2;
  const mask=task.parameter_mask?new Set(task.parameter_mask):null;
  const trainingExpert=mask?{...expert,tensors:expert.tensors.map(t=>({...t,trainable:t.trainable&&mask.has(t.name)}))}:expert;
  const estimated=fusionFootprint(trainingExpert,{backend,context:cfg.maxLength,modelLayout:cfg.modelLayout});
  const legacyPeak=Number.isSafeInteger(c.preflight_peak_bytes)&&c.preflight_peak_bytes>0?c.preflight_peak_bytes:null;
  const peakMemory=backend==='cuda'?'vram':'ram';
  // A legacy q/v workload has no exact Fusion profile binding.
  const footprint=applyFusionCalibration(estimated,backend,calibration);
  const residentMatches=m.resident_model===1&&modelDigest!==null&&m.resident_model_digest===modelDigest;
  const resident=residentMatches&&(backend==='mlx'||cudaResidentMatches(device))?m.fusion_resident_bytes??0:0;
  const warm=backend==='mlx'&&residentMatches;
  if(backend==='mlx')footprint.unified_memory=unifiedRequirements(footprint,calibration?.verified);
  const fit=backend==='mlx'?assessUnifiedMemory(footprint.unified_memory,unified,{warm,workerLimit:m.fusion_worker_limit_bytes??null}):null;
  const dedicated=fit?null:assessTrainingMemory(footprint,{ram:available.ram_bytes,vram:gpu.bytes,
    ramReserve:m.fusion_ram_reserve_bytes??undefined,vramReserve:m.fusion_vram_reserve_bytes??undefined,
    workerLimit:m.fusion_worker_limit_bytes,resident,backend});
  if(dedicated)Object.assign(available,{ram_budget_bytes:dedicated.ramBudget,vram_budget_bytes:dedicated.vramBudget});
  const required={...fusionMemoryMinimum(footprint,resident,backend),
    ...(fit?{ram_bytes:fit.required_bytes??null,calibration_margin_bytes:fit.calibration_margin_bytes,
      working_set_bytes:fit.working_set_bytes,residency:fit.residency}:null),footprint,context:cfg.maxLength,
    requirement_source:footprint.measured_total||fit?.calibration_margin_bytes>0?'measured_profile':'static_estimate',
    legacy_memory_observation:legacyPeak===null?null:{source:'legacy_preflight',kind:'whole_workload_peak',bytes:legacyPeak,memory:peakMemory},
    calibration:calibration?{peak_bytes:calibration.peak_bytes??null,verified:!!calibration.verified}:null,
    disk_bytes:task.train.bytes+cfg.weight.bytes+resultBytes,traffic_bytes:task.train.bytes+cfg.weight.bytes+resultBytes,
    temperature_limit_c:m.fusion_temp_limit??80};
  let code=null;
  if(device.state!=='active')code='DEVICE_NOT_APPROVED';
  else if(device.status?.drain)code='DEVICE_DRAINED';
  else if(device.heartbeat_age_ms==null)code='DEVICE_OFFLINE';
  else if(device.online!==true||device.heartbeat_age_ms>90000)code='HEARTBEAT_EXPIRED';
  else if(m.fusion_opt_in!==1)code='FUSION_DISABLED';
  else if(!['cuda','mlx','torch-cpu-test'].includes(backend)||!expert.runtimes.includes(runtime)||!compatible(backend)||(mask&&m.fusion_masked_training!==1))code='BACKEND_INCOMPATIBLE';
  else if(!c.variants?.some(v=>compatible(backend,v.files_digest)))code='MODEL_DIGEST_MISMATCH';
  else if(c.preflight_ok!==true)code='PREFLIGHT_REQUIRED';
  else if(runtime!=='torch-cpu'&&(c.preflight_max_length??0)<cfg.maxLength)code='CONTEXT_UNSUPPORTED';
  else if(busy)code='DEVICE_BUSY';
  else if((m.fusion_telemetry_version!==undefined&&m.fusion_telemetry_version!==1)||!fresh('ram_sample_age_ms')||
    (backend==='cuda'&&!fresh('gpu_sample_age_ms')))code='TELEMETRY_STALE';
  else if(backend==='cuda'&&!Number.isFinite(temperature))code='TEMPERATURE_UNAVAILABLE';
  else if((temperature!==null&&temperature>=required.temperature_limit_c)||['temperature','thermal_state'].includes(device.status?.blocking_reason))code='THERMAL_LIMIT';
  else if(backend==='cuda'&&c.cuda_device_uuid&&c.cuda_device_uuid!==m.cuda_device_uuid)code='TELEMETRY_STALE';
  else if(backend==='mlx'&&fit.code)code=fit.code;
  else if(dedicated?.code)code=dedicated.code;
  else if((available.disk_bytes??0)<required.disk_bytes)code='INSUFFICIENT_DISK';
  else if(available.traffic_bytes<required.traffic_bytes)code='TRAFFIC_CAP';
  else if(device.status?.eligible!==true||!(m.fusion_duty_pct>0))code='RESOURCE_POLICY_BLOCKED';
  return {code,required,available,footprint,candidate:code?null:{id:device.id,state:device.state,consent:true,
    governor:{allowed:true,target_pct:m.fusion_duty_pct},last_seen:at-device.heartbeat_age_ms,runtime,group:cfg.group,
    free_ram:dedicated?.ramBudget??available.ram_bytes,free_vram:dedicated?.vramBudget??0,temp_c:temperature??0,max_temp_c:required.temperature_limit_c,
    remaining_traffic:available.traffic_bytes,free_disk:available.disk_bytes,resident:resident?cfg.modelDigest:null,
    tokens_per_s:m.tokens_per_s??1,bytes_per_s:Math.max(1,m.fusion_link_bytes_s??10**6),cold_start_s:m.model_load_s??0}};
}

function cudaResidentMatches({capabilities:c,metrics:m}){
  return c?.backend==='cuda'&&!!c.cuda_device_uuid&&c.cuda_device_uuid===m?.cuda_device_uuid&&
    !!c.runtime_check?.evidence?.fingerprint&&c.runtime_check.evidence.fingerprint===m.resident_runtime_fingerprint;
}
