import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import fs from 'node:fs';
import {performance} from 'node:perf_hooks';
import {fileURLToPath} from 'node:url';
import {createGovernor} from '../../../compute/governor/governor.mjs';
import {fusionEligibility} from '../../../compute/fusion/eligibility.mjs';
import {scheduleExperts} from '../../../compute/fusion/scheduler.mjs';
import {evaluateMargins, latencyMargin} from '../paired-benchmark.mjs';

const [probe,out]=process.argv.slice(2);
const nodeOnly=probe==='--node-trial';
assert.ok(nodeOnly||(probe&&out));
const at=2_000_000;
const capacity=8*2**30;
const model='a'.repeat(64);
const memory={width:64,layers:2,parameters:16384};
const expert={base:memory,layers:[0,1],rank:4,bytes:3072,
  tensors:[{name:'layers.0.q_proj.B',shape:[64,4],trainable:true}],
  training:{optimizer:'adamw'},runtimes:['cuda-nf4','torch-cpu']};
const task={train:{bytes:2048},result_bytes:3072};
const settings={expert,cfg:{maxLength:256,modelLayout:{vocab:512},weight:{bytes:3072}},task,compatible:(backend,hash)=>
  ['cuda','torch-cpu-test'].includes(backend)&&(hash===undefined||hash===model),at};
const source={id:'virtual',state:'active',online:true,heartbeat_age_ms:1000,status:{eligible:true},
  capabilities:{backend:'cuda',preflight_ok:true,preflight_max_length:256,variants:[{files_digest:model}]},
  metrics:{fusion_opt_in:1,fusion_duty_pct:25,fusion_temp_limit:80,temperature_c:70,fusion_transport_age_ms:2000,
    ram_sample_age_ms:90,gpu_sample_age_ms:90,ram_available_bytes:capacity,vram_free_bytes:capacity,
    fusion_cache_bytes:capacity,traffic_remaining:capacity}};
const scenario=[
  ['matching-cuda',{}],
  ['common-cpu',{capabilities:{backend:'torch-cpu-test'}}],
  ['pending',{state:'pending'}],
  ['drained',{status:{drain:true}}],
  ['no-heartbeat',{heartbeat_age_ms:null}],
  ['offline',{online:false,heartbeat_age_ms:31_000}],
  ['no-consent',{metrics:{fusion_opt_in:0}}],
  ['model-mismatch',{capabilities:{variants:[]}}],
  ['preflight',{capabilities:{preflight_ok:false}}],
  ['context',{capabilities:{preflight_max_length:64}}],
  ['old-sensor',{metrics:{gpu_sample_age_ms:20001}}],
  ['temperature-unavailable',{metrics:{temperature_c:null}}],
  ['temperature-limit',{metrics:{temperature_c:80}}],
  ['memory',{metrics:{vram_free_bytes:128}}],
  ['disk',{metrics:{fusion_cache_bytes:128}}],
  ['traffic',{metrics:{traffic_remaining:128}}],
  ['paused',{status:{eligible:false}}]
];
const samples=scenario.map(([name,patch])=>{
  const d={...source,...patch,status:{...source.status,...patch.status},
    metrics:{...source.metrics,...patch.metrics},capabilities:{...source.capabilities,...patch.capabilities}};
  const measured=fusionEligibility(d,settings);
  const req={workload:'training',backend:d.capabilities.backend,runtime:null,model,context:256,
    ram_bytes:measured.required.ram_bytes,vram_bytes:measured.required.vram_bytes,
    disk_bytes:measured.required.disk_bytes,traffic_bytes:measured.required.traffic_bytes,calibration:null};
  const view={approved:d.state==='active',drained:d.status.drain===true,consent:d.metrics.fusion_opt_in===1,
    allowed_workloads:['training'],heartbeat_at:d.heartbeat_age_ms===null?null:at-d.heartbeat_age_ms,
    transport_age_ms:d.metrics.fusion_transport_age_ms,backend:d.capabilities.backend,runtime:null,
    runtime_observed_at:null,model:d.capabilities.variants[0]?.files_digest??null,calibration_key:null,
    preflight_ok:d.capabilities.preflight_ok,preflight_context:d.capabilities.preflight_max_length,
    ram_sample_age_ms:d.metrics.ram_sample_age_ms,gpu_sample_age_ms:d.metrics.gpu_sample_age_ms,
    ram_available:d.metrics.ram_available_bytes,ram_reserve:0,vram_free:d.metrics.vram_free_bytes,
    vram_reserve:0,worker_limit:null,memory_pressure:'normal',temperature_c:d.metrics.temperature_c,
    temperature_limit_c:d.metrics.fusion_temp_limit,disk_available:d.metrics.fusion_cache_bytes,
    traffic_remaining:d.metrics.traffic_remaining,cpu_budget_pct:25,gpu_duty_pct:d.metrics.fusion_duty_pct,
    governor_allowed:d.status.eligible===true,busy:false};
  return {name,d,case:{requirement:req,view,at}};
});

const sensors={temperature_c:70,thermal_severe:false,on_battery:false,battery_pct:85,idle_s:1200,game:false,
  memory_pressure:'normal',ram_available_bytes:capacity,ram_observed_at:at,vram_total_bytes:capacity,
  vram_used_bytes:0,fullscreen:false,local_ai:false,metered:false};
const governor=[
  ['ready',{},{}],['disabled',{}, {enabled:false}],['local-pause',{}, {paused:true}],
  ['temperature',{temperature_c:85},{}],['thermal',{thermal_severe:true},{}],
  ['battery',{on_battery:true},{}],['unknown-power',{on_battery:null},{}],
  ['critical',{memory_pressure:'critical'},{}],['warning',{memory_pressure:'warning'},{}],
  ['stale-memory',{ram_observed_at:at-20_001},{}],['ram-reserve',{ram_available_bytes:512},{}],
  ['vram-reserve',{vram_used_bytes:capacity-1024},{}],['local-ai',{local_ai:true},{}],
  ['unknown-idle',{idle_s:null},{}],['active',{idle_s:1},{}],['game',{game:true},{}],
  ['unknown-game',{game:null},{}],['metered',{metered:true},{phase:'network'}],
  ['gpu-disabled',{}, {policy:{gpu_target_pct:0}}],['cpu-disabled',{}, {policy:{cpu_target_pct:0}}]
].map(([name,patch,override])=>({name,case:{policy:{},sensors:{...sensors,...patch},
  moment:{wall_ms:at,monotonic_ms:1000,day:1,minute:600},phase:'admission',enabled:true,paused:false,...override}}));

const deviceId=i=>'dev-'+i.toString(16).padStart(32,'0');
const placements=[1,3,16,64].map(count=>{
  const workers=Array.from({length:count},(_,i)=>({device:deviceId(i),group:'synthetic',runtime:'torch-cpu',
    remaining_traffic:capacity,free_disk:capacity,cached:i%3?[model]:[],resident:i%3?model:null,
    tokens_per_s:80+i%7,duty_pct:25,bytes_per_s:1e6,rtt_ms:3+i%5,cold_start_s:2.5,recent_failures:i%3}));
  const jobs=Array.from({length:count},(_,i)=>({id:'task-'+String(i).padStart(4,'0'),priority:i%5,enqueued_at:at,device:i%7===0?deviceId(i):null,
    excluded:[],group:'synthetic',runtimes:['torch-cpu'],backbone:model,tokens:i*15+300,artifacts:[[model,4*1024**2]]}));
  const devices=workers.map(w=>({id:w.device,group:w.group,runtime:w.runtime,remaining_traffic:w.remaining_traffic,free_disk:w.free_disk,
    cache:w.cached,resident:w.resident,tokens_per_s:w.tokens_per_s,bytes_per_s:w.bytes_per_s,rtt_ms:w.rtt_ms,
    cold_start_s:w.cold_start_s,recent_failures:w.recent_failures,state:'active',consent:true,last_seen:at,
    governor:{allowed:true,target_pct:w.duty_pct},free_ram:capacity,free_vram:capacity,temp_c:70,max_temp_c:80}));
  const nodeJobs=jobs.map(j=>({...j,expert:'bench',ram:4096,vram:0,artifacts:j.artifacts.map(([sha256,bytes])=>({sha256,bytes}))}));
  return {case:{workers,jobs,at},devices,nodeJobs};
});

function summarize(series){
  const samples=[...series].sort((a,b)=>a-b);
  const at=q=>samples[Math.ceil((samples.length-1)*q)];
  return {count:samples.length,p50_ns:at(.5),p95_ns:at(.95),p99_ns:at(.99)};
}
function ns(start){return (performance.now()-start)*1e6;}
function nodeGovernor(c){
  const s=c.sensors;
  const g=createGovernor({now:()=>at,mono:()=>c.moment.monotonic_ms,dayKey:()=> '2026-12-02',
    policy:{...c.policy}});
  g.setEnabled(c.enabled);g.setManualPause(c.paused);
  g.setBroker('synthetic-other-workload',s.local_ai);
  g.setSensors({...s,thermal_state:s.thermal_severe?'serious':'nominal',
    gpu:{temperature_c:s.temperature_c,memory_total_bytes:s.vram_total_bytes,memory_used_bytes:s.vram_used_bytes}});
  return g;
}
const repeats=1000, warmup=32, pairs=20;
const corpus={governor:governor.map(x=>x.case),admission:samples.map(x=>x.case),placement:placements.map(x=>x.case),repeats,warmup};
function nodeTrial(){
  const timings={governor:[],admission:[],scheduling:[]};
  const bySize=Object.fromEntries(placements.map(p=>[p.devices.length,[]]));
  const outcome={governor:[],admission:[],placements:[]};
  const cpu=process.cpuUsage();
  for(let i=0;i<repeats+warmup;i++){
    const measured=i>=warmup;
    for(const test of governor){
      const gov=nodeGovernor(test.case);
      const start=performance.now();
      const value=gov.decide({phase:test.case.phase});
      if(measured)timings.governor.push(ns(start));
      if(i===0)outcome.governor.push({run:value.run,reason:value.reason});
    }
    for(const test of samples){
      const start=performance.now();
      const {code}=fusionEligibility(test.d,settings);
      if(measured)timings.admission.push(ns(start));
      if(i===0)outcome.admission.push(code);
    }
    for(const test of placements){
      const start=performance.now();
      const {assigned}=scheduleExperts(test.nodeJobs,test.devices,{now:at});
      const elapsed=ns(start);
      if(measured){
        timings.scheduling.push(elapsed);
        bySize[test.devices.length].push(elapsed);
      }
      if(i===0)outcome.placements.push(assigned.map(({expert:_,...a})=>a));
    }
  }
  return {...outcome,cpu_us:process.cpuUsage(cpu),peak_rss_bytes:process.resourceUsage().maxRSS*1024,
    samples:{...Object.fromEntries(Object.entries(timings).map(([k,v])=>[k,summarize(v)])),
      scheduling_by_size:Object.fromEntries(Object.entries(bySize).map(([k,v])=>[k,summarize(v)]))}};
}
if(nodeOnly){
  console.log(JSON.stringify(nodeTrial()));
  process.exit(0);
}
function rustTrial(){
  const child=spawnSync(probe,[],{input:JSON.stringify(corpus)+'\n',encoding:'utf8',timeout:40000,maxBuffer:4*1024**2,windowsHide:true});
  assert.equal(child.status,0,child.stderr||child.error?.message);
  return JSON.parse(child.stdout);
}
function isolatedNodeTrial(){
  const child=spawnSync(process.execPath,[fileURLToPath(import.meta.url),'--node-trial'],
    {encoding:'utf8',timeout:40000,maxBuffer:4*1024**2,windowsHide:true});
  assert.equal(child.status,0,child.stderr||child.error?.message);
  return JSON.parse(child.stdout);
}
function compare(pairs,select){
  return Object.fromEntries([['p95_ns',1.10],['p99_ns',1.15]].map(([field,factor])=>[field,
    evaluateMargins(pairs.map(pair=>latencyMargin(
      select(pair.rust.samples)[field]/1e6,select(pair.node.samples)[field]/1e6,factor)))]));
}
const result={status:'RUNNING',source:process.env.KVALAH_CANDIDATE_SHA??null,
  performance_status:'INCONCLUSIVE',oracle:'Node Governor, fusionEligibility common subset, scheduleExperts',
  protocol:{repeats,warmup,pairs,order:'alternating',bootstrap_seed:20261204,bootstrap_draws:20000},
  governor_cases:governor.map(t=>t.name),admission_cases:samples.map(t=>t.name),pairs:[]};
try{
  for(let i=0;i<pairs;i++){
    const samples=i%2?{rust:rustTrial(),node:isolatedNodeTrial()}:{node:isolatedNodeTrial(),rust:rustTrial()};
    result.pairs.push(samples);
    assert.deepEqual(samples.rust.governor,samples.node.governor);
    assert.deepEqual(samples.rust.admission,samples.node.admission);
    assert.deepEqual(samples.rust.placements,samples.node.placements);
    assert.equal(samples.rust.duplicate_assignments,0);
    for(const size of [1,3,16,64]){
      assert.equal(samples.rust.samples.scheduling_by_size[size].count,repeats);
      assert.equal(samples.node.samples.scheduling_by_size[size].count,repeats);
    }
    console.log(`B04 ${i+1}/${pairs}`);
  }
  result.performance={
    governor:compare(result.pairs,source=>source.governor),
    admission:compare(result.pairs,source=>source.admission),
    ...Object.fromEntries([1,3,16,64].map(size=>[`scheduling_${size}`,
      compare(result.pairs,source=>source.scheduling_by_size[size])])),
  };
  const verdicts=Object.values(result.performance).flatMap(Object.values).map(item=>item.status);
  result.performance_status=verdicts.every(status=>status==='PASS')?'PASS':
    verdicts.some(status=>status==='FAIL')?'FAIL':'INCONCLUSIVE';
  result.status='PASS';
}catch(error){result.status='FAIL';result.error=error.stack;process.exitCode=1;}
fs.writeFileSync(out,JSON.stringify(result,null,2)+'\n');
console.log(JSON.stringify({status:result.status,pairs:result.pairs.length,error:result.error}));
