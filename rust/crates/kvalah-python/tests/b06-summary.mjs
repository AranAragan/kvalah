import assert from 'node:assert/strict';
import { readFileSync,writeFileSync } from 'node:fs';

const [input, output] = process.argv.slice(2);
const {cases} = JSON.parse(readFileSync(input));
const quantile=(xs,q)=>xs.slice().sort((a,b)=>a-b)[Math.max(0,Math.ceil(xs.length*q)-1)];
let seed=0x42533036;
function sample(n){seed=(Math.imul(1664525,seed)+1013904223)>>>0;return Math.floor(n*seed/4294967296);}

// Resample whole matched process pairs. Samples within a live process are correlated.
function gate(pairs,metric,q,ratio,floor=0) {
  const measured=pairs.map(pair=>['node','rust'].map(engine=>metric(pair[engine])));
  const calc=selected=>{
    const [node,rust]=[0,1].map(col=>quantile(selected.map(row=>row[col]),q));
    const allowedDelta=floor>0 && node<1 ? floor : node*(ratio-1);
    return {node,rust,ratio:node>0?rust/node:null,excess:rust-node-allowedDelta};
  };
  const point=calc(measured);
  const boot=Array.from({length:2000},()=>calc(Array.from({length:pairs.length},()=>measured[sample(pairs.length)])));
  const lo=quantile(boot.map(x=>x.excess),.025), hi=quantile(boot.map(x=>x.excess),.975);
  return {...point,max_ratio:ratio,minimum_delta:floor,gate_excess_ci95:[lo,hi],status:hi<=0?'PASS':lo>0?'FAIL':'INCONCLUSIVE'};
}
const micro=cases.filter(c=>c.kind==='mock'), full=cases.filter(c=>c.kind==='real');
assert(micro.length>=5 && micro.every(x=>x.rust.release_ms.length>=1000 && x.node.release_ms.length>=1000));
assert(full.length>=20);
const result={units:'ms for latency/startup, microseconds for CPU, bytes for peak RSS, excess measured in native units',
  method:'paired process bootstrap, resampled by pair with 2000 draws; micro latency uses median across per-process percentiles; 1 ms floor only for short control latency',
  cpu_scope:'steady-state micro sequence only; parent process CPU, Python excluded; peak_rss is process lifetime high-water mark',
  mock_pairs:micro.length,real_pairs:full.length,
  mock_release_p95:gate(micro,r=>quantile(r.release_ms,.95),.50,1.10,1),
  mock_release_p99:gate(micro,r=>quantile(r.release_ms,.99),.50,1.15,1),
  mock_parent_cpu:gate(micro,r=>r.parent_cpu_us,.50,1.10),
  mock_parent_rss:gate(micro,r=>r.parent_peak_rss_bytes,.50,1.10),
  real_probe_cold_ready_p95:gate(full,r=>r.ready_ms,.95,1.10),
  real_parent_rss:gate(full,r=>r.parent_peak_rss_bytes,.50,1.10),
};
if(output)writeFileSync(output,JSON.stringify(result,null,2)+'\n');
else console.log(JSON.stringify(result,null,2));

