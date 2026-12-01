import path from 'node:path';
import {hashJSON,isHex64} from '../protocol/hash.mjs';
import {fail} from '../protocol/errors.mjs';
import {runtimeIdentity} from './unified-memory.mjs';

export const FUSION_SIDECAR_PROTOCOL=1;
export const FUSION_SIDECAR_VERSION='0.4.0';

export function runtimeEvidence(input){
  if(input?.protocol!==FUSION_SIDECAR_PROTOCOL||!isHex64(input.fingerprint)||
    !['cuda','mlx','torch-cpu-test','mock'].includes(input.backend))return null;
  const runtime=runtimeIdentity(input.runtime);
  if(runtime?.sidecar!==FUSION_SIDECAR_VERSION||input.backend==='cuda'&&!runtime.torch||input.backend==='mlx'&&!runtime.mlx)return null;
  return {protocol:input.protocol,backend:input.backend,fingerprint:input.fingerprint,runtime};
}

export function checkedRuntimeProbe(probe,{python,backend,appVersion}){
  const normalize=value=>{
    if(typeof value!=='string'||!path.isAbsolute(value))return null;
    const normalized=path.normalize(value);
    return process.platform==='win32'?normalized.toLowerCase():normalized;
  };
  if(probe?.backend_ok!==true||!normalize(python)||normalize(probe.executable)!==normalize(python)||
    !isHex64(probe.package_sha256)||!normalize(probe.prefix))return null;
  return runtimeEvidence({protocol:probe.fusion_protocol,backend,
    fingerprint:hashJSON({python:normalize(python),prefix:normalize(probe.prefix),package:probe.package_sha256,
      transformers:probe.transformers??null,mlx_lm:probe.mlx_lm??null,mlx_vlm:probe.mlx_vlm??null,precision:probe.precision??null}),
    runtime:{...probe,os:probe.platform,kvalah:appVersion,mlx:probe.mlx==='?'?null:probe.mlx}});
}

export function assertLoadedRuntime(actual,expected){
  const a=runtimeEvidence(actual),e=runtimeEvidence(expected);
  if(!a||!e||hashJSON(a)!==hashJSON(e))fail('RUNTIME_MISMATCH','loaded compute sidecar differs from the verified assignment runtime');
  return a;
}

export function runtimeCheck(value){
  const evidence=runtimeEvidence(value?.evidence);
  if(!evidence||!Number.isSafeInteger(value.checked_at)||value.checked_at<=0||value.app_version!==evidence.runtime.kvalah)return null;
  return {checked_at:value.checked_at,app_version:value.app_version,evidence};
}
