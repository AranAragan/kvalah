import fs from 'node:fs';
import {argv,runLog,stats} from '../common.mjs';

if(!argv.single||!argv.distributed)throw Error('Use --single <jsonl> --distributed <jsonl>');
const load=file=>fs.readFileSync(String(file),'utf8').split(/\r?\n/).filter(Boolean).map(JSON.parse);
const measurements=list=>list.filter(r=>r.classification==='MEASURED'&&r.metric==='completion'&&r.accepted);
const asKey=r=>JSON.stringify([r.model_sha256,r.prompt_sha256,r.seed,r.request_tokens,r.concurrency,r.cache_state,r.repeat,r.request]);
const fullKey=r=>JSON.stringify([r.model_sha256,r.prompt_sha256,r.seed,r.request_tokens,r.concurrency,r.cache_state,r.repeat]);
const control=load(argv.single),remote=load(argv.distributed);
const left=new Map(measurements(control).filter(r=>r.rpc_workers===0).map(r=>[asKey(r),r]));
const log=runLog('inference-comparison',{area:'distributed-comparison'});
const matched=[],ratio=(a,b)=>Number.isFinite(a)&&Number.isFinite(b)&&b>0?a/b:null;
for(const r of measurements(remote).filter(r=>r.rpc_workers>0)){
  const a=left.get(asKey(r));
  if(!a)continue;
  const item={classification:'MEASURED',metric:'matched_request',model_sha256:r.model_sha256,single:a.config,distributed:r.config,
    cache_state:r.cache_state,context:r.prompt_tokens,output:r.output_tokens,concurrency:r.concurrency,repeat:r.repeat,request:r.request,
    content_identical:a.content_sha256===r.content_sha256,
    token_identical:a.token_sha256&&r.token_sha256?a.token_sha256===r.token_sha256:null,
    decode_speedup:ratio(r.generation_tps,a.generation_tps),response_speedup:ratio(a.elapsed_ms,r.elapsed_ms)};
  log.add(item);matched.push(item);
}
const matchedControlBatches=new Map(control.filter(r=>r.classification==='MEASURED'&&r.metric==='batch'&&r.rpc_workers===0&&
  r.accepted_requests===r.concurrency).map(r=>[fullKey(r),r]));
for(const r of remote.filter(r=>r.classification==='MEASURED'&&r.metric==='batch'&&r.rpc_workers>0&&r.accepted_requests===r.concurrency)){
  const a=matchedControlBatches.get(fullKey(r));
  if(a)log.add({classification:'MEASURED',metric:'matched_batch',single:a.config,distributed:r.config,
    cache_state:r.cache_state,context:r.prompt_tokens,concurrency:r.concurrency,repeat:r.repeat,
    throughput_speedup:ratio(r.aggregate_decode_tokens_per_s,a.aggregate_decode_tokens_per_s)});
}
if(!matched.length){
  log.add({classification:'NOT TESTED',reason:'No accepted single and distributed requests matched by model, token IDs, seed and configuration'});
  process.exitCode=1;
}else{
  for(const group of Object.values(Object.groupBy(matched,r=>JSON.stringify([r.single,r.distributed,r.cache_state,r.context,r.output,r.concurrency])))){
    const {single,distributed,cache_state,context,output,concurrency}=group[0];
    log.add({classification:'MEASURED',metric:'matched_summary',single,distributed,cache_state,context,output,concurrency,
      decode_speedup:stats(group.map(r=>r.decode_speedup)),response_speedup:stats(group.map(r=>r.response_speedup)),
      content_equal:group.filter(r=>r.content_identical).length,token_equal:group.filter(r=>r.token_identical===true).length,
      token_pairs:group.filter(r=>r.token_identical!==null).length});
  }
}
log.finish();
