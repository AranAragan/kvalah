// OS sensor adapters (spec §10). Missing sensors report null — never a made-up value — and the Governor
// pauses fail-safe where the policy depends on them. No screen capture, input logging or app names.
import {execFile,spawn} from 'node:child_process';
import os from 'node:os';
import {promisify} from 'node:util';
export function parseNvidiaLine(line){
  const f=line.split(',').map(s=>s.trim());if(f.length<6)return null;
  const n=v=>v&&Number.isFinite(Number(v))?Number(v):null;
  const bytes=v=>n(v)===null?null:n(v)*2**20;
  return {name:f[0].slice(0,60),utilization_pct:n(f[1]),memory_used_bytes:bytes(f[2]),memory_total_bytes:bytes(f[3]),temperature_c:n(f[4]),power_w:n(f[5]),memory_free_bytes:bytes(f[6]),source:'nvidia-smi'};
}
export function normalizeCudaUuid(value){
  if(typeof value!=='string')return null;
  const uuid=value.toLowerCase().replace(/^gpu-/,'');
  return /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(uuid)?uuid:null;
}
export function selectNvidiaSample(csv,selectedUuid=null){
  const selected=normalizeCudaUuid(selectedUuid);
  if(selectedUuid!==null&&!selected)return null;
  const rows=csv.trim().split(/\r?\n/).filter(Boolean);
  const devices=rows.map(row=>{
    const comma=row.indexOf(',');
    if(comma<0)return null;
    const uuid=normalizeCudaUuid(row.slice(0,comma).trim());
    const sample=parseNvidiaLine(row.slice(comma+1));
    return uuid&&sample?{...sample,cuda_device_uuid:uuid}:null;
  });
  const candidates=selected?devices.filter(d=>d?.cuda_device_uuid===selected):devices;
  return candidates.length===1?candidates[0]:null;
}

// Read an entire snapshot so a disappeared UUID clears its sample on the next poll.
export function startNvidia(onSample,{periodMs=2000,selectedUuid=()=>null}={}){
  const stop=new AbortController();
  let next;
  async function sample(){
    const selected=selectedUuid();
    let gpu=null;
    try{
      const {stdout}=await exec('nvidia-smi',['--query-gpu=uuid,name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,memory.free',
        '--format=csv,noheader,nounits'],{windowsHide:true,timeout:periodMs,maxBuffer:64*1024,signal:stop.signal});
      gpu=selectNvidiaSample(stdout,selected);
    }catch{}
    if(stop.signal.aborted)return;
    onSample(selected===selectedUuid()?gpu:null);
    next=setTimeout(sample,periodMs);
    next.unref?.();
  }
  void sample();
  return ()=>{clearTimeout(next);stop.abort();};
}
// Windows: SHQueryUserNotificationState tells whether a full-screen Direct3D app (game) or presentation is
// running. A small PowerShell loop prints only the numeric state.
const PS=`$ErrorActionPreference='Stop';Add-Type -Namespace K -Name Q -MemberDefinition '[DllImport("shell32.dll")] public static extern int SHQueryUserNotificationState(out int s);';while($true){$s=0;[void][K.Q]::SHQueryUserNotificationState([ref]$s);[Console]::Out.WriteLine($s);[Console]::Out.Flush();Start-Sleep -Seconds 2}`;
export function parseNotificationState(n){return {game:n===3,fullscreen:n===2||n===3||n===4,source:'SHQueryUserNotificationState'};}
export function startWindowsGameSensor(onSample){
  if(process.platform!=='win32'){onSample({game:null,fullscreen:null});return ()=>{};}
  let child;
  try{child=spawn('powershell.exe',['-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-Command',PS],{windowsHide:true,stdio:['ignore','pipe','ignore']});}
  catch{onSample({game:null,fullscreen:null});return ()=>{};}
  let buf='';
  child.on('error',()=>onSample({game:null,fullscreen:null}));
  child.stdout.on('data',d=>{buf+=d;let i;while((i=buf.indexOf('\n'))>=0){const v=Number(buf.slice(0,i).trim());buf=buf.slice(i+1);if(Number.isInteger(v))onSample(parseNotificationState(v));}});
  child.on('exit',()=>onSample({game:null,fullscreen:null}));
  return ()=>{try{child.kill();}catch{}};
}
const exec=promisify(execFile);
const darwinPressure=new Map([['1','normal'],['2','warning'],['4','critical']]);
async function readDarwinSensor(file,args){
  const {stdout}=await exec(file,args,{encoding:'utf8',timeout:500,maxBuffer:8192,env:{LC_ALL:'C'}});
  return stdout;
}

function darwinPages(output,total){
  const pageSize=Number(output.match(/\(page size of (\d+) bytes\)/)?.[1]);
  if(![4096,16384].includes(pageSize))return null;
  const counts=Object.fromEntries(Array.from(output.matchAll(/^(Pages free|Pages speculative|File-backed pages|Swapins|Swapouts):[ \t]+(\d+)\.[ \t]*\r?$/gm),
    ([,field,pages])=>[field,Number(pages)]));
  const speculative=counts['Pages speculative'];
  // vm_stat prints speculative pages separately. Mach's free_count already includes them.
  const free=(counts['Pages free']+speculative)*pageSize;
  // File-backed pages may include speculative pages. Credit only the non-overlapping lower bound.
  const reclaimable=Math.max(0,counts['File-backed pages']-speculative)*pageSize;
  if(!Number.isSafeInteger(total)||!Number.isSafeInteger(free)||!Number.isSafeInteger(reclaimable)||free+reclaimable>total)return null;
  const swapped=key=>Number.isSafeInteger(counts[key]*pageSize)?counts[key]*pageSize:null;
  return {free,reclaimable,swap_in_bytes:swapped('Swapins'),swap_out_bytes:swapped('Swapouts')};
}

export async function memorySample({platform=process.platform,system=os,read=readDarwinSensor}={}){
  const native=()=>({ram_free_bytes:system.freemem(),ram_total_bytes:system.totalmem(),logical_cpus:system.availableParallelism?.()||system.cpus().length});
  if(platform!=='darwin')return native();
  const [vm,pressure]=await Promise.allSettled([
    read('/usr/bin/vm_stat',[]),
    read('/usr/sbin/sysctl',['-n','kern.memorystatus_vm_pressure_level'])
  ]);
  const sample=native();
  // The sysctl returns the dispatch flags (1/2/4), not the kernel's internal enum.
  const memory_pressure=darwinPressure.get(String(pressure.value??'').trim())??null;
  const pages=typeof vm.value==='string'?darwinPages(vm.value,sample.ram_total_bytes):null;
  const pressureSample={memory_pressure,swap_in_bytes:pages?.swap_in_bytes??null,swap_out_bytes:pages?.swap_out_bytes??null};
  if(!pages||memory_pressure!=='normal')return {...sample,...pressureSample,ram_available_bytes:sample.ram_free_bytes,ram_reclaimable_bytes:null,ram_source:'os.freemem'};
  return {...sample,...pressureSample,ram_free_bytes:pages.free,ram_available_bytes:pages.free+pages.reclaimable,
    ram_reclaimable_bytes:pages.reclaimable,ram_source:'vm_stat'};
}
