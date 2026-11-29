import {argv,runLog} from '../common.mjs';

// One-step analytical sensitivity. All timing/bytes below are explicit parameters.
// The loss multiplier is a simple independent operation-retry model, not TCP.
export function serial(s){
  const device_ms=s.fractions.reduce((a,f,i)=>a+1000*f/s.standalone_tps[i],0);
  const switches=s.crossings;
  const rate_B_ms=s.mbps*125;
  const network_ms=(s.sequential_rpc*s.rtt_ms+s.activation_bytes/rate_B_ms)/(1-s.loss_pct/100);
  const total_ms=device_ms+network_ms+switches*s.marshal_ms+s.rpc_fixed_ms+s.kv_ms-s.overlap_ms;
  return {device_ms,network_ms,total_ms,generation_tps:1000/total_ms,
    speedup_vs_slowest:(1000/Math.min(...s.standalone_tps))/total_ms,
    speedup_vs_fastest:(1000/Math.max(...s.standalone_tps))/total_ms};
}
export function bounds(s){
  const slow_ms=1000/Math.min(...s.standalone_tps);
  const nonNetwork=serial({...s,activation_bytes:0,rtt_ms:0}).total_ms;
  const share=(slow_ms-nonNetwork)*(1-s.loss_pct/100);
  const kbpsDenom=share-s.sequential_rpc*s.rtt_ms;
  const noLatency=share-(s.activation_bytes/(s.mbps*125));
  return {rtt_break_even_ms:noLatency>0&&s.sequential_rpc>0?noLatency/s.sequential_rpc:null,
    bandwidth_break_even_mbps:kbpsDenom>0?s.activation_bytes/(125*kbpsDenom):null};
}
if(process.argv[1]?.endsWith('network/model.mjs')||process.argv[1]?.endsWith('network\\model.mjs')){
  const s={standalone_tps:[25,60,37.5],fractions:[1/3,1/3,1/3],crossings:2,sequential_rpc:2,rtt_ms:2,
    mbps:1000,loss_pct:0,activation_bytes:32768,marshal_ms:0.25,rpc_fixed_ms:0.5,kv_ms:0.3,overlap_ms:0};
  const factors={rtt_ms:[0.5,1,2,5,10,20,50,100,200],mbps:[10,50,100,1000,2500,10000],
    loss_pct:[0,0.1,0.5,1,3,5],jitter_p95_ms:[0,0.25,0.5,1,2,5,10,20]};
  const log=runLog('network-simulated',{area:'network-model',classification:'SIMULATED',calibrated:false});
  for(const [factor,values] of Object.entries(factors))for(const value of values){
    const cfg=factor==='jitter_p95_ms'?{...s,rtt_ms:s.rtt_ms+value}:{...s,[factor]:value};
    log.add({factor,value,...cfg,...serial(cfg),...bounds(cfg)});
  }
  for(const rtt_ms of [2,10,50])for(const mbps of [50,100,1000]){
    const cfg={...s,rtt_ms,mbps};
    log.add({factor:'rtt_x_bandwidth',value:rtt_ms,...cfg,...serial(cfg),...bounds(cfg)});
  }
  log.finish();
}
