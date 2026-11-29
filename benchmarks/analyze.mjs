import fs from 'node:fs';
import path from 'node:path';
import {argv,hash,root,stats,writeCsv} from './common.mjs';

const directory=path.resolve(String(argv.results||path.join(root,'benchmarks','results')));
const datasets=Object.fromEntries(fs.readdirSync(directory).filter(f=>f.endsWith('.jsonl')).map(f=>{
  const raw=fs.readFileSync(path.join(directory,f),'utf8');
  return [f.slice(0,-6),{sha256:hash(raw),rows:raw.split(/\r?\n/).filter(Boolean).map(JSON.parse)}];
}));
if(argv['rebuild-csv'])for(const [name,d] of Object.entries(datasets))writeCsv(path.join(directory,name+'.csv'),d.rows);
const rows=name=>datasets[name]?.rows||[];
const keys=(list,key)=>new Set(list.map(r=>r[key])).size;
const grouped=(list,field,fn)=>Object.fromEntries(Object.entries(Object.groupBy(list,field)).map(([k,v])=>[k,fn(v)]));
const many=(list,fields)=>Object.fromEntries(fields.map(f=>[f,stats(list.map(r=>r[f]))]));
const pass=list=>({n:list.length,scenarios:keys(list,'scenario'),accepted:list.filter(r=>r.accepted).length});
const measured=list=>list.filter(r=>r.classification==='MEASURED');
const grading=list=>({...pass(list),success_pct:list.length?100*list.filter(r=>r.accepted).length/list.length:null});
const sum=(list,fn)=>list.every(r=>Number.isFinite(fn(r)))?list.reduce((a,r)=>a+fn(r),0):null;
const percent=(a,b)=>Number.isFinite(a)&&a>0&&Number.isFinite(b)?100*(a-b)/a:null;
const local=name=>{
  const data=rows(name),attempted=data.filter(r=>r.scenario),real=measured(attempted);
  const calls=real.flatMap(r=>r.calls||[]),telemetry=data.filter(r=>r.metric==='host_telemetry'),groups=Object.values(Object.groupBy(real,r=>r.scenario));
  return {...grading(real),scenario_pass_all:groups.filter(g=>g.every(r=>r.accepted)).length,
    scenario_pass_at_least_once:groups.filter(g=>g.some(r=>r.accepted)).length,
    repeats_per_scenario:[...new Set(groups.map(g=>g.length))].sort(),skipped:attempted.length-real.length,
    by_category:grouped(real,r=>r.category,grading),
    ...many(real,['elapsed_ms','ttft_ms','ram_free_bytes']),
    ...many(calls,['context_bytes','input_tokens','output_tokens','decode_ms','prompt_ms']),
    total_api_input_tokens:sum(calls,r=>r.input_tokens),total_api_output_tokens:sum(calls,r=>r.output_tokens),
    calls_with_missing_usage:calls.filter(r=>!Number.isFinite(r.input_tokens)||!Number.isFinite(r.output_tokens)).length,
    context_truncated:real.filter(r=>r.context_truncated).length,
    ...many(telemetry.flatMap(r=>r.gpu||[]),['vram_used_mib','gpu_util_pct'])};
};
const projection=rows('hybrid-optimized-projection').filter(r=>r.metric==='experimental_projection');
const originalBytes=sum(projection,r=>r.original_bytes),projectedBytes=sum(projection,r=>r.output_bytes);
const cloud=Object.values(datasets).flatMap(d=>d.rows).filter(r=>r.arm==='cloud-only'||r.arm==='hybrid');
const complete=measured(cloud).filter(r=>r.cloud?.requests>0&&Number.isFinite(r.cloud.input)&&Number.isFinite(r.cloud.output));
const plans=Object.values(Object.groupBy(complete,r=>[r.run_id,r.scenario,r.repeat].join('/')));
const pairs=plans.filter(g=>g.length===2&&g[0].arm!==g[1].arm).map(g=>{
  const [a,b]=g[0].arm==='cloud-only'?g:[g[1],g[0]];
  return {scenario:a.scenario,category:a.category,repeat:a.repeat,
    token_savings_pct:percent(a.cloud.input+a.cloud.output,b.cloud.input+b.cloud.output),
    cost_savings_pct:percent(a.cloud.cost_usd,b.cloud.cost_usd),speedup:b.elapsed_ms>0?a.elapsed_ms/b.elapsed_ms:null,
    cloud_only_cost_usd:a.cloud.cost_usd,hybrid_cost_usd:b.cloud.cost_usd,cloud_only_accepted:a.accepted,hybrid_accepted:b.accepted,
    cloud_input:a.cloud.input,hybrid_input:b.cloud.input,cloud_output:a.cloud.output,hybrid_output:b.cloud.output};
});
const comparable=(arm,accepted)=>{
  const count=pairs.filter(p=>p[accepted]).length,total=sum(pairs,p=>p[arm]);
  return count&&total!==null?total/count:null;
};
const bench=list=>grouped(measured(list),r=>r.nominal_context,g=>many(g.filter(r=>r.phase==='resident_model'),
  ['prompt_tokens','output_tokens','prompt_tps','generation_tps','ttft_ms','elapsed_ms','runner_vram_bytes','load_ms']));
const loop=rows('network-loopback'),sim=rows('network-simulated');
const varyingPrompt=['msi-ollama-gpu-uncached','msi-ollama-gpu-long','msi-ollama-gpu-8192'].flatMap(rows);
const result={
  datasets:Object.fromEntries(Object.entries(datasets).map(([f,d])=>[f,{sha256:d.sha256,n:d.rows.length}])),
  plan:{n:rows('hybrid-task-plan').length,by_category:grouped(rows('hybrid-task-plan'),r=>r.category,g=>g.length)},
  local_expanded:local('hybrid-local-expanded'),local_pilot:local('hybrid-local-3b'),
  local_batched:local('hybrid-local-batched'),
  deterministic:{...grading(measured(rows('hybrid-deterministic'))),...many(rows('hybrid-deterministic'),['elapsed_ms','output_bytes'])},
  projection:{...grading(projection),original_bytes:originalBytes,projected_bytes:projectedBytes,savings_pct:percent(originalBytes,projectedBytes)},
  cloud:{pairs:pairs.length,...many(pairs,['token_savings_pct','cost_savings_pct','speedup']),
    cloud_only_cost_per_success:comparable('cloud_only_cost_usd','cloud_only_accepted'),
    hybrid_cost_per_success:comparable('hybrid_cost_usd','hybrid_accepted')},
  inference:{gpu:bench(varyingPrompt),cpu:bench(rows('msi-ollama-cpu-uncached')),
    output_caps:grouped(measured(rows('msi-ollama-gpu-output')),r=>r.max_output,g=>
      many(g,['output_tokens','generation_tps','ttft_ms','elapsed_ms'])),
    repeated_prompt_gpu:bench(rows('msi-ollama-gpu')),
    first_load:measured([...rows('msi-ollama-gpu-uncached'),...rows('msi-ollama-cpu-uncached')]).filter(r=>r.phase==='cold_model_load')
      .map(({placement_requested,load_ms,ttft_ms,runner_bytes,runner_vram_bytes})=>({placement_requested,load_ms,ttft_ms,runner_bytes,runner_vram_bytes}))},
  loopback:{echo:loop.find(r=>r.metric==='echo_summary'),new_tcp:stats(loop.filter(r=>r.metric==='echo'&&!r.reused_socket).map(r=>r.tcp_connect_ms)),
    tls:many(loop.filter(r=>r.metric==='fresh_tls'),['tcp_connect_ms','tls_handshake_ms','total_ms']),
    transfer:grouped(loop.filter(r=>Number.isFinite(r.mbps)),r=>r.metric+'_'+r.bytes,g=>many(g,['mbps']))},
  simulation:{base:sim.find(r=>r.factor==='rtt_ms'&&r.value===2),rtt:sim.filter(r=>r.factor==='rtt_ms').map(({value,generation_tps})=>({value,generation_tps}))}
};
if(argv.verify){
  for(const [name,d] of Object.entries(datasets)){
    if(!d.rows.length||!d.rows.every(r=>['MEASURED','SIMULATED','ESTIMATED','NOT TESTED'].includes(r.classification)&&r.commit&&r.run_id))
      throw Error('Invalid or empty result '+name);
    if(!fs.existsSync(path.join(directory,name+'.csv')))throw Error('Missing CSV for '+name);
  }
  if(result.plan.n<50||keys(rows('hybrid-task-plan'),'scenario')!==result.plan.n)throw Error('Invalid fixture coverage');
  if([result.local_pilot,result.local_expanded,result.local_batched].some(s=>s.calls_with_missing_usage))
    throw Error('Published Local Only trial has incomplete API usage');
  if(projection.some(r=>r.output_bytes>r.original_bytes))throw Error('Projection unexpectedly grew');
}
fs.writeFileSync(path.join(directory,'summary.json'),JSON.stringify(result,null,2)+'\n');
if(pairs.length)writeCsv(path.join(directory,'paired-metrics.csv'),pairs);
console.log(path.join(directory,'summary.json'));
