import {hashJSON,isHex64} from '../protocol/hash.mjs';
import {fail} from '../protocol/errors.mjs';

const MiB=1024**2;
export const UNIFIED_MEMORY_VERSION=1;
export const MLX_MEMORY_METHOD='darwin-task-vm-info-v1';
export const MLX_MEMORY_QUANTIZATION='mlx-affine-4bit-g64';
export const CALIBRATION_MAX_AGE_MS=7*24*3600*1000;
const bytes=n=>Number.isSafeInteger(n)&&n>=0;
const pressures=new Set(['normal','warning','critical']);
const shortText=v=>typeof v==='string'&&v.length>0&&v.length<=100&&!/[\x00-\x1f]/.test(v);

export const unifiedReserve=policy=>Math.max(768*MiB,Math.ceil(policy.min_free_ram_gib*1024**3));

export function unifiedBudget({available,reserve,total,pressure,source}){
  if(!bytes(available)||!bytes(reserve)||!bytes(total)||!total||available>total||!pressures.has(pressure)||
    !['vm_stat','os.freemem'].includes(source))return null;
  return {version:UNIFIED_MEMORY_VERSION,available_bytes:available,reserve_bytes:reserve,
    budget_bytes:Math.max(0,available-reserve),total_bytes:total,pressure,source};
}

export function unifiedBudgetFromSensors(s,policy){
  return unifiedBudget({available:s.ram_available_bytes,reserve:unifiedReserve(policy),total:s.ram_total_bytes,
    pressure:s.memory_pressure,source:s.ram_source});
}

export function runtimeIdentity(r){
  if(!r||typeof r!=='object')return null;
  const obj=Object.fromEntries(['os','os_version','python','mlx','torch','sidecar','kvalah'].map(k=>[k,shortText(r[k])?r[k]:null]));
  return obj.os&&obj.python&&obj.sidecar&&obj.kvalah?obj:null;
}

export function mlxMemoryProfile({device,digest,precision,runtime,runtime_fingerprint,variant,revision,architecture,schema,quantization,context,training,mask}){
  const rt=runtimeIdentity(runtime);
  if(!shortText(device)||!rt?.mlx||rt.os!=='darwin'||!rt.os_version||!isHex64(digest)||!isHex64(architecture)||!isHex64(schema)||
    !shortText(precision)||variant!=='mlx-4bit'||!shortText(revision)||quantization!==MLX_MEMORY_QUANTIZATION||
    !Number.isSafeInteger(context)||context<2||context>8192||!training||
    !['adamw','sgd'].includes(training.optimizer)||!Number.isFinite(training.lr)||training.lr<=0||training.lr>1||
    !Number.isFinite(training.clip)||training.clip<=0||training.clip>100||!Number.isSafeInteger(training.local_steps)||
    training.local_steps<1||training.local_steps>10000||!Number.isSafeInteger(training.grad_accum)||
    training.grad_accum<1||training.grad_accum>128||!(mask==null||Array.isArray(mask)&&mask.length>0&&mask.length<=4096&&
      mask.every(v=>shortText(v))&&new Set(mask).size===mask.length))return null;
  return {device,backend:'mlx',digest,precision,runtime:rt,variant,revision,architecture,schema,quantization,context,
    training:{optimizer:training.optimizer,lr:training.lr,clip:training.clip,local_steps:training.local_steps,grad_accum:training.grad_accum,
      ...(training.optimizer==='adamw'?{betas:[0.9,0.999],eps:1e-8,weight_decay:0.01,bias_correction:true}:null)},
    mask:mask==null?null:[...mask].sort(),...(isHex64(runtime_fingerprint)?{runtime_fingerprint}:{})};
}

export function verifyMlxCalibration(input,device,at){
  const profile=mlxMemoryProfile(input?.profile??{}),recorded=input?.recorded_at,expires=input?.expires_at;
  if(input?.version!==UNIFIED_MEMORY_VERSION||input.method!==MLX_MEMORY_METHOD||!profile||profile.device!==device||
    !bytes(recorded)||!bytes(expires)||recorded>at+2000||expires<=at||expires<=recorded||expires-recorded>CALIBRATION_MAX_AGE_MS||
    !Array.isArray(input.samples)||input.samples.length!==2)fail('INVALID_SCHEMA','invalid MLX memory calibration');
  const samples=input.samples.map((s,i)=>{
    const required=['baseline_footprint_bytes','model_loaded_footprint_bytes','installed_footprint_bytes','peak_footprint_bytes',
      'additional_peak_bytes','mlx_baseline_active_bytes','mlx_active_bytes','mlx_cache_bytes','mlx_peak_bytes',
      'system_available_start_bytes','system_available_min_bytes'];
    if(s?.residency!==['cold','warm'][i]||s.pressure!=='normal'||!required.every(k=>bytes(s[k]))||
      !s.baseline_footprint_bytes||s.peak_footprint_bytes<Math.max(s.baseline_footprint_bytes,s.model_loaded_footprint_bytes,s.installed_footprint_bytes)||
      s.system_available_min_bytes>s.system_available_start_bytes||!s.mlx_peak_bytes||
      s.additional_peak_bytes<Math.max(s.peak_footprint_bytes-s.baseline_footprint_bytes,
        s.mlx_peak_bytes-s.mlx_baseline_active_bytes,s.system_available_start_bytes-s.system_available_min_bytes))
      fail('INVALID_SCHEMA','invalid MLX cold/warm memory sample');
    return {residency:s.residency,pressure:s.pressure,...Object.fromEntries(required.map(k=>[k,s[k]]))};
  });
  const record={version:UNIFIED_MEMORY_VERSION,method:MLX_MEMORY_METHOD,profile,recorded_at:recorded,expires_at:expires,samples};
  return {id:hashJSON(record),profile_key:hashJSON(profile),record};
}

export function unifiedRequirements(estimated,calibration){
  const samples=calibration?.method===MLX_MEMORY_METHOD?calibration.samples:null;
  const load=s=>{
    const margin=Math.max(512*MiB,Math.ceil(.20*s.peak_footprint_bytes));
    const floor=estimated.weights+estimated.gradients+estimated.optimizer;
    const processBytes=s.residency==='cold'?s.peak_footprint_bytes:0;
    return {additional_bytes:Math.max(s.additional_peak_bytes,floor,processBytes),margin_bytes:margin,
      working_set_bytes:Math.max(s.peak_footprint_bytes,s.mlx_peak_bytes)+margin};
  };
  const cold=samples?load(samples[0]):{additional_bytes:estimated.ram,margin_bytes:0,working_set_bytes:estimated.ram};
  return {version:UNIFIED_MEMORY_VERSION,cold,warm:samples?load(samples[1]):null};
}

export function assessUnifiedMemory(requirements,budget,{warm=false,workerLimit=null}={}){
  const plan=warm&&requirements?.warm?requirements.warm:requirements?.cold;
  if(requirements?.version!==UNIFIED_MEMORY_VERSION||!plan||
    ![plan.additional_bytes,plan.margin_bytes,plan.working_set_bytes].every(bytes)||!bytes(plan.additional_bytes+plan.margin_bytes)||
    (workerLimit!==null&&!bytes(workerLimit)))return {code:'TELEMETRY_STALE'};
  const required=plan.additional_bytes+plan.margin_bytes;
  const details={required_bytes:required,calibration_margin_bytes:plan.margin_bytes,working_set_bytes:plan.working_set_bytes,
    residency:plan===requirements.warm?'warm':'cold'};
  if(!budget)return {code:'TELEMETRY_STALE',...details};
  if(budget.pressure!=='normal')return {code:'RESOURCE_POLICY_BLOCKED',...details};
  if(required>budget.budget_bytes)return {code:'INSUFFICIENT_RAM',...details};
  const workingSetLimit=Math.min(workerLimit??Infinity,budget.total_bytes-budget.reserve_bytes);
  if(plan.working_set_bytes>workingSetLimit)return {code:'RESOURCE_POLICY_BLOCKED',...details};
  return {code:null,...details};
}
