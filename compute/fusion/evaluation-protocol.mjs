import {fail} from '../protocol/errors.mjs';
import {hashJSON,isHex64,sha256} from '../protocol/hash.mjs';
import {verifyJSON} from '../protocol/sign.mjs';
import {availableVram,validSampleAge} from './admission.mjs';
import {assessUnifiedMemory,runtimeIdentity,unifiedBudget} from './unified-memory.mjs';
import {checkStreamLayout} from './stream.mjs';
import {assertLoadedRuntime,runtimeEvidence} from './runtime-evidence.mjs';

export const EVALUATION_FEATURE='fusion-evaluation-v1';
export const EVALUATION_VERSION=1;
export const EVALUATION_MODES={bare:['bare'],candidate:['candidate'],paired:['candidate','bare']};
export const EVALUATION_MAX_ROWS=4096;
const MiB=1024**2;
const day=24*3600000;
const uuid=v=>typeof v==='string'&&/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(v);
const integer=(v,minimum=0)=>Number.isSafeInteger(v)&&v>=minimum;
const real=(v,minimum=0)=>Number.isFinite(v)&&v>=minimum;
const same=(a,b)=>hashJSON(a??null)===hashJSON(b??null);
const modes=mode=>Object.hasOwn(EVALUATION_MODES,mode)?EVALUATION_MODES[mode]:null;
const totalTokens=f=>f.expected_supervised_tokens*modes(f.evaluation_mode).length;
export const evaluationSplit=f=>f.split??'validation';
export const evaluationRowsHash=f=>f.rows_sha256??f.validation_sha256;

export function cudaEvaluationHardware(value){
  const normalized=typeof value==='string'?value.replace(/^GPU-/,'').toLowerCase():null;
  return uuid(normalized)?{version:1,cuda_uuid_sha256:sha256(normalized)}:null;
}

export const validCudaEvaluationHardware=v=>v!=null&&Object.keys(v).length===2&&v.version===1&&isHex64(v.cuda_uuid_sha256);

export function evaluationProfile(f,deviceRuntime){
  const runtime=runtimeIdentity(deviceRuntime);
  if(!runtime||(f.backend==='mlx'?(runtime.os!=='darwin'||!runtime.mlx):(f.backend!=='cuda'||!runtime.torch)))
    fail('PREFLIGHT_FAILED','evaluation requires a recognized native runtime');
  if(Object.hasOwn(f,'evaluation_hardware')&&(f.backend!=='cuda'||!validCudaEvaluationHardware(f.evaluation_hardware)))
    fail('INVALID_SCHEMA','invalid signed evaluation hardware');
  return {purpose:'fusion-evaluation',version:EVALUATION_VERSION,device_id:f.device_id,model_sha256:f.model_sha256,
    source_revision:f.source_revision,backend:f.backend,quantization:f.quantization,runtime,context:f.context,
    adapter_schema:f.adapter_schema?.sha256??null,evaluation:{mode:f.evaluation_mode,batch_size:1,loss:'masked-token-nll-fp32'},
    residency:['cold','warm'],...(f.runtime_evidence?{runtime_fingerprint:f.runtime_evidence.fingerprint}:{}),
    ...(f.evaluation_hardware?{hardware:f.evaluation_hardware}:{})};
}

export function checkEvaluationAssignment(f,{device,backend,model,runtime,at}){
  if(f?.protocol_version!==EVALUATION_VERSION||f.kind!=='evaluation-only')fail('UNSUPPORTED_PROTOCOL','unsupported evaluation assignment');
  if(f.device_id!==device||f.backend!==backend||f.model_sha256!==model)fail('MODEL_UNVERIFIED','evaluation identity or model does not match this Worker');
  if(!integer(f.expiration,1)||f.expiration<=at||!integer(f.lease_expires_at,1)||f.lease_expires_at<=at||f.lease_expires_at>f.expiration)
    fail('LEASE_EXPIRED','evaluation assignment expired');
  const profile=evaluationProfile(f,runtime);
  const expectedQuantization=backend==='mlx'?'mlx-affine-4bit-g64':'cuda-nf4';
  const provenance=f.model_provenance;
  if(f.quantization!==expectedQuantization||!isHex64(model)||!/^[0-9a-f]{40}$/.test(f.source_revision)||
    provenance?.source_revision!==f.source_revision||provenance?.model_sha256!==model||provenance?.official_source_verified!==true||
    (backend==='mlx'&&(provenance.conversion!=='local_attestation'||!isHex64(provenance.attestation_sha256))))
    fail('MODEL_UNVERIFIED','evaluation model provenance could not be verified');
  const split=evaluationSplit(f),rowsHash=evaluationRowsHash(f);
  if(!uuid(f.assignment_id)||!uuid(f.evaluation_id)||!['evaluate','preflight'].includes(f.operation)||!modes(f.evaluation_mode)||
    !['validation','test'].includes(split)||split==='test'&&(!f.runtime_evidence||f.validation_sha256!=null)||
    ![rowsHash,f.dataset_manifest_sha256].every(isHex64)||f.runtime_evidence&&!runtimeEvidence(f.runtime_evidence)||!integer(f.context,2)||f.context>8192||
    !integer(f.expected_rows,1)||f.expected_rows>EVALUATION_MAX_ROWS||!integer(f.expected_supervised_tokens,1)||
    f.expected_supervised_tokens>f.expected_rows*(f.context-1)||!same(f.memory_profile,profile))
    fail('INVALID_SCHEMA','invalid evaluation contract');
  if(f.evaluation_mode==='bare'?(f.checkpoint_sha256!==null||f.adapter_schema!==null):
    (!isHex64(f.checkpoint_sha256)||!Array.isArray(f.adapter_schema?.tensors)||!f.adapter_schema.tensors.length||
      hashJSON(f.adapter_schema.tensors)!==f.adapter_schema.sha256||!f.adapter_schema.spec))
    fail('INVALID_TENSOR','invalid evaluation adapter schema');
  const refs=f.operation==='preflight'?{}:{[split]:rowsHash,manifest:f.dataset_manifest_sha256,
    ...(f.checkpoint_sha256?{checkpoint:f.checkpoint_sha256}:{})};
  if(!Array.isArray(f.artifacts)||f.artifacts.length!==Object.keys(refs).length||new Set(f.artifacts.map(a=>a.kind)).size!==f.artifacts.length||
    f.artifacts.some(a=>!Object.hasOwn(refs,a.kind)||a.sha256!==refs[a.kind]))
    fail('HASH_MISMATCH','evaluation artifact references do not match the signed contract');
  for(const a of f.artifacts)checkStreamLayout(a);
  const mem=f.memory_requirements;
  if(!mem||!integer(mem.ram_bytes,1)||!integer(mem.vram_bytes)||
    (backend==='mlx'&&(!integer(mem.unified_memory?.cold?.working_set_bytes,1)||mem.unified_memory.version!==1)))
    fail('INVALID_SCHEMA','evaluation admission requirements are missing');
  return f;
}

export function verifyEvaluationCalibration(envelope,{device,publicKey,at}){
  const r=envelope?.record,p=r?.profile;
  if(!p||r.version!==EVALUATION_VERSION||r.method!=='fusion-evaluation-cold-warm-v1'||p.device_id!==device||
    !verifyJSON(publicKey,r,envelope.signature))fail('BAD_SIGNATURE','invalid evaluation memory calibration signature');
  if(p.purpose!=='fusion-evaluation'||p.version!==EVALUATION_VERSION||!isHex64(p.model_sha256)||!modes(p.evaluation?.mode)||
    Object.hasOwn(p,'hardware')&&(p.backend!=='cuda'||!validCudaEvaluationHardware(p.hardware))||
    !['cuda','mlx'].includes(p.backend)||!runtimeIdentity(p.runtime)||!integer(r.recorded_at,1)||
    r.recorded_at>at+2000||!integer(r.expires_at,1)||r.expires_at<=at||r.expires_at<=r.recorded_at||r.expires_at-r.recorded_at>7*day||
    !Array.isArray(r.samples)||r.samples.length!==2)fail('INVALID_SCHEMA','invalid evaluation memory calibration');
  for(const [i,s] of r.samples.entries()){
    if(s?.residency!==p.residency?.[i]||s.residency!==['cold','warm'][i]||!['normal','unavailable'].includes(s.memory_pressure)||
      (p.backend==='mlx'&&s.memory_pressure!=='normal')||!integer(s.allocator_peak_bytes,1)||!integer(s.process_peak_bytes,1)||
      !integer(s.system_available_start_bytes,1)||!integer(s.system_available_min_bytes)||s.system_available_min_bytes>s.system_available_start_bytes||
      !integer(s.process_baseline_bytes,1)||s.process_baseline_bytes>s.process_peak_bytes)
      fail('INVALID_SCHEMA','invalid evaluation cold/warm measurement');
  }
  return {id:hashJSON(r),profile_key:hashJSON(p),record:r,signature:envelope.signature};
}

export function evaluationRequirements(f,calibration=null){
  const {model_bytes,adapter_bytes,width,intermediate,vocab}=f.footprint;
  // One forward row. Keep FP32 logits, loss workspace, temporary dequantization and a host reserve.
  const buffers=4*f.context*(3*vocab+12*width+3*intermediate)+4*width*intermediate;
  const coldEstimate=model_bytes+adapter_bytes+buffers+512*MiB;
  const measured=calibration?.samples??null;
  const margin=n=>Math.max(512*MiB,Math.ceil(.20*n));
  if(f.backend==='mlx'){
    const estimate={additional_bytes:coldEstimate,margin_bytes:0,working_set_bytes:coldEstimate};
    const plan=s=>{
      const top=Math.max(s.allocator_peak_bytes,s.process_peak_bytes);
      const additional=Math.max(adapter_bytes,buffers,s.process_peak_bytes-s.process_baseline_bytes,
        s.system_available_start_bytes-s.system_available_min_bytes,s.residency==='cold'?top:0);
      return {additional_bytes:additional,margin_bytes:margin(top),working_set_bytes:Math.max(top,additional)+margin(top)};
    };
    const cold=measured?plan(measured[0]):estimate;
    return {ram_bytes:cold.additional_bytes+cold.margin_bytes,vram_bytes:0,
      unified_memory:{version:1,cold,warm:measured?plan(measured[1]):null}};
  }
  const process=measured?Math.max(...measured.map(s=>s.process_peak_bytes)):0;
  const allocator=measured?Math.max(...measured.map(s=>s.allocator_peak_bytes)):0;
  return {ram_bytes:Math.max(1024*MiB+2*adapter_bytes,process+margin(process)),
    vram_bytes:measured?Math.max(model_bytes+adapter_bytes,allocator)+margin(allocator):coldEstimate};
}

export function evaluationMemoryFit(requirements,{backend,ram,vram,unified,workerLimit=null,warm=false,residentBytes=0,
  ramReserve=null,vramReserve=null}){
  if(backend==='mlx')return assessUnifiedMemory(requirements.unified_memory,unified,{workerLimit,warm});
  const credit=warm&&integer(residentBytes)?Math.min(residentBytes,requirements.vram_bytes):0;
  const need=requirements.vram_bytes-credit+(vramReserve??0);
  const host=requirements.ram_bytes+(ramReserve??0);
  const details={required_bytes:need,required_ram_bytes:host,working_set_bytes:requirements.vram_bytes,residency:credit?'warm':'cold'};
  const code=!real(ram)||!real(vram)||!integer(ramReserve)||!integer(vramReserve)?'TELEMETRY_STALE':ram<host?'INSUFFICIENT_RAM':
    vram<need?'INSUFFICIENT_VRAM':workerLimit!==null&&requirements.vram_bytes>workerLimit?'RESOURCE_POLICY_BLOCKED':null;
  return {code,...details};
}

export function evaluationAdmission(f,device,{calibration=null,busy=false,availableBytes=null}={}){
  const c=device?.capabilities??{},m=device?.metrics??{},age=device?.heartbeat_age_ms;
  const fresh=sample=>validSampleAge(age)&&validSampleAge(m.fusion_transport_age_ms)&&validSampleAge(sample)&&
    validSampleAge(age+m.fusion_transport_age_ms+sample);
  const ram=m.ram_available_bytes??null;
  const vram=availableVram({free:m.vram_free_bytes,used:m.vram_used_bytes,total:m.vram_total_bytes??c.memory_total_bytes}).bytes;
  const pooled=m.unified_memory;
  const unified=pooled?.version===1?unifiedBudget({available:pooled.available_bytes,reserve:pooled.reserve_bytes,total:pooled.total_bytes,
    pressure:pooled.pressure,source:pooled.source}):null;
  const requirements=evaluationRequirements(f,calibration);
  const gpuBound=!!c.cuda_device_uuid&&c.cuda_device_uuid===m.cuda_device_uuid;
  const warm=f.operation==='evaluate'&&m.resident_model===1&&m.evaluation_resident_digest===f.model_sha256&&
    (f.backend!=='cuda'||gpuBound&&!!f.runtime_evidence?.fingerprint&&m.resident_runtime_fingerprint===f.runtime_evidence.fingerprint);
  const fit=evaluationMemoryFit(requirements,{backend:f.backend,ram,vram,unified,workerLimit:m.fusion_worker_limit_bytes??null,warm,
    residentBytes:Math.min(f.footprint.model_bytes,m.fusion_resident_bytes??0),
    ramReserve:m.fusion_ram_reserve_bytes,vramReserve:m.fusion_vram_reserve_bytes});
  const bytes=f.artifacts.reduce((n,a)=>n+a.bytes,0);
  const diskBytes=f.operation==='preflight'&&f.checkpoint_sha256?f.footprint.adapter_bytes+MiB:bytes;
  const available={ram_bytes:ram,vram_bytes:vram,unified_memory:unified,heartbeat_age_ms:age??null,
    temperature_c:m.temperature_c??null,disk_bytes:m.fusion_cache_bytes??null,traffic_bytes:Math.min(availableBytes??Infinity,m.traffic_remaining??0)};
  let code=null;
  if(device?.state!=='active')code='DEVICE_NOT_APPROVED';
  else if(device.status?.drain)code='DEVICE_DRAINED';
  else if(!device.online)code='DEVICE_OFFLINE';
  else if(c.fusion_evaluation_v1!==true)code='UNSUPPORTED_PROTOCOL';
  else if(c.backend!==f.backend)code='BACKEND_INCOMPATIBLE';
  else if(!c.variants?.some(v=>v.files_digest===f.model_sha256&&v.variant_id===f.model_variant))code='MODEL_DIGEST_MISMATCH';
  else if(c.preflight_ok!==true)code='PREFLIGHT_REQUIRED';
  else if((c.preflight_max_length??0)<f.context)code='CONTEXT_UNSUPPORTED';
  else if(!same(c.runtime,f.memory_profile.runtime))code='RUNTIME_MISMATCH';
  else if(f.runtime_evidence&&(!c.fusion_reliable_v1||!same(c.runtime_check?.evidence,f.runtime_evidence)))code='RUNTIME_MISMATCH';
  else if(!same(f.evaluation_hardware,c.evaluation_hardware))code='RUNTIME_MISMATCH';
  else if(f.operation==='evaluate'&&f.evaluation_hardware&&!calibration)code='EVALUATION_PREFLIGHT_REQUIRED';
  else if(m.fusion_opt_in!==1)code='FUSION_DISABLED';
  else if(busy)code='DEVICE_BUSY';
  else if(!fresh(m.ram_sample_age_ms)||(f.backend==='cuda'&&!fresh(m.gpu_sample_age_ms)))code='TELEMETRY_STALE';
  else if(f.backend==='cuda'&&c.cuda_device_uuid&&!gpuBound)code='TELEMETRY_STALE';
  else if(f.backend==='cuda'&&!real(m.temperature_c))code='TEMPERATURE_UNAVAILABLE';
  else if(real(m.temperature_c)&&m.temperature_c>=(m.fusion_temp_limit??80))code='THERMAL_LIMIT';
  else if(device.status?.eligible!==true||!(m.fusion_duty_pct>0))code='RESOURCE_POLICY_BLOCKED';
  else if(fit.code)code=fit.code;
  else if(diskBytes>(available.disk_bytes??0))code='INSUFFICIENT_DISK';
  else if(bytes+64*1024>available.traffic_bytes)code='TRAFFIC_CAP';
  return {code,available,required:{...requirements,...fit,artifact_bytes:bytes,disk_bytes:diskBytes,calibration_id:calibration?hashJSON(calibration):null}};
}

export function evaluationProgress(f,input){
  const rows=input.rows??0;
  const pass=input.pass??null;
  const limit=(f.operation==='preflight'?2:f.expected_rows)*modes(f.evaluation_mode).length;
  if(!['DOWNLOADING','LOADING_MODEL','EVALUATING','PAUSED','DELIVERING'].includes(input.phase)||
    !(pass===null||modes(f.evaluation_mode).includes(pass))||!integer(rows)||rows>limit)
    fail('INVALID_SCHEMA','invalid evaluation progress');
  return {phase:input.phase,rows,pass,reason:typeof input.reason==='string'?input.reason.slice(0,100):null};
}

export function normalizeEvaluationReceipt(f,r){
  const status=r?.status;
  if(status!=='COMPLETE'||!['assignment_id','evaluation_id','device_id','model_sha256','checkpoint_sha256','validation_sha256',
    'dataset_manifest_sha256','backend','source_revision','quantization','evaluation_mode'].every(k=>r[k]===f[k])||
    !same(r.runtime,f.memory_profile.runtime))fail('INVALID_SCHEMA','evaluation receipt does not match the assignment');
  if(f.runtime_evidence){
    if(r.split!==evaluationSplit(f)||r.rows_sha256!==evaluationRowsHash(f))fail('INVALID_SCHEMA','evaluation receipt does not match the signed split');
    assertLoadedRuntime(r.runtime_evidence,f.runtime_evidence);
  }
  const expected=modes(f.evaluation_mode);
  if(!Array.isArray(r.passes)||r.passes.length!==expected.length)fail('INVALID_SCHEMA','evaluation passes are incomplete');
  const passes=r.passes.map((p,i)=>{
    if(p?.mode!==expected[i]||p.rows!==f.expected_rows||p.supervised_tokens!==f.expected_supervised_tokens)
      fail('TOKEN_MISMATCH','evaluation row or supervised token count differs from the assignment');
    if(p.finite_loss!==true||p.finite_logits===false||!real(p.sum_nll)||!Number.isFinite(Math.exp(p.sum_nll/p.supervised_tokens)))
      fail('NONFINITE','evaluation contains an invalid loss or logits');
    const correct=p.correct_tokens??null;
    if((correct!==null&&(!integer(correct)||correct>p.supervised_tokens))||
      !real(p.elapsed_ms)||!real(p.compute_ms)||p.compute_ms>p.elapsed_ms||![true,null,undefined].includes(p.finite_logits))
      fail('INVALID_SCHEMA','invalid evaluation pass measurements');
    const nll=p.sum_nll/p.supervised_tokens;
    return {mode:p.mode,rows:p.rows,supervised_tokens:p.supervised_tokens,sum_nll:p.sum_nll,nll,perplexity:Math.exp(nll),
      correct_tokens:correct,token_accuracy:correct===null?null:correct/p.supervised_tokens,elapsed_ms:p.elapsed_ms,
      compute_ms:p.compute_ms,finite_loss:true,finite_logits:p.finite_logits??null};
  });
  const compute=passes.reduce((n,p)=>n+p.compute_ms,0);
  if(!real(r.wall_ms)||!real(r.model_load_ms)||r.wall_ms<compute+r.model_load_ms||
    ![r.allocator_peak_bytes,r.process_peak_bytes].every(n=>n==null||integer(n,1))||
    !['normal','warning','unavailable'].includes(r.memory_pressure)||
    !Array.isArray(r.governor_events)||r.governor_events.length>128||r.governor_events.some(e=>
      !real(e?.at_ms)||e.at_ms>r.wall_ms||!['paused','resumed','throttled'].includes(e.kind)||
      typeof e.reason!=='string'||e.reason.length>100))fail('INVALID_SCHEMA','invalid evaluation telemetry');
  const ids=Object.fromEntries(['assignment_id','evaluation_id','device_id','model_sha256','checkpoint_sha256','validation_sha256',
    'dataset_manifest_sha256','backend','source_revision','quantization','evaluation_mode','runtime'].map(k=>[k,r[k]]));
  const tokens=totalTokens(f);
  return {...ids,...(f.runtime_evidence?{split:r.split,rows_sha256:r.rows_sha256,runtime_evidence:r.runtime_evidence}:{}),status,passes,actual_rows:f.expected_rows,supervised_tokens:tokens,
    wall_ms:r.wall_ms,model_load_ms:r.model_load_ms,compute_ms:compute,tokens_per_second:compute?1000*tokens/compute:null,
    end_to_end_tokens_per_second:r.wall_ms?1000*tokens/r.wall_ms:null,allocator_peak_bytes:r.allocator_peak_bytes??null,
    process_peak_bytes:r.process_peak_bytes??null,memory_pressure:r.memory_pressure,governor_events:r.governor_events,
    finite_loss:true,finite_logits:passes.every(p=>p.finite_logits===true)?true:null};
}
