import {fail} from '../protocol/errors.mjs';

const whole=(n,min=0,max=10**13)=>Number.isSafeInteger(n)&&n>=min&&n<=max;
const object=v=>v&&typeof v==='object'&&!Array.isArray(v);
const precision={fp32:4,bf16:2,fp16:2,int4:.5};

// Offline sizing. Layer execution counts are upper bounds supplied by the plan,
// and device-specific admissions still require measured allocations and reserves.
export function estimateFusionScale(input){
  if(!object(input))fail('INVALID_SCHEMA','invalid scaling plan');
  const {text_parameters,vision_parameters=0,expert_groups=[],engram_groups=[],router=0,loop=0,mhc=0,
    backbone_dtype='bf16',expert_dtype='fp32',engram_dtype='fp32',optimizer='adamw',
    int4_metadata_bytes_per_group=null,replicas=1,runtime=null}=input;
  if(!whole(text_parameters,1)||![vision_parameters,router,loop,mhc].every(n=>whole(n))||
    ![backbone_dtype,expert_dtype,engram_dtype].every(dtype=>Object.hasOwn(precision,dtype))||!['sgd','adamw'].includes(optimizer)||
    !whole(replicas,1,16)||!Array.isArray(expert_groups)||expert_groups.length>128||!Array.isArray(engram_groups)||engram_groups.length>128||
    !(int4_metadata_bytes_per_group===null||whole(int4_metadata_bytes_per_group,1,64)))fail('INVALID_SCHEMA','invalid scaling plan configuration');
  const expert=expert_groups.reduce((sum,g)=>{
    if(!object(g))fail('INVALID_SCHEMA','invalid FFN group');
    const {width,inner,layers,instances,active,passes=1,training_mode='full'}=g;
    if(![width,inner].every(n=>whole(n,1,32768))||!whole(layers,1,1024)||!whole(instances,1,4096)||!whole(active,0,instances)||
      !whole(passes,1,4)||!['full','down','frozen'].includes(training_mode))fail('INVALID_SCHEMA','invalid FFN scale group');
    const matrix=width*inner*layers;
    return {unique:sum.unique+matrix*instances*3,executed:sum.executed+matrix*active*passes*3,
      trainable:sum.trainable+matrix*instances*({full:3,down:1,frozen:0})[training_mode]};
  },{unique:0,executed:0,trainable:0});
  const memory=engram_groups.reduce((sum,g)=>{
    if(!object(g))fail('INVALID_SCHEMA','invalid Engram group');
    const {heads,buckets,dimension,width,insertions=1,passes=1,trained_rows=null}=g;
    if(!whole(heads,1,64)||!whole(buckets,2,2**30)||!whole(dimension,1,4096)||!whole(width,1,32768)||!whole(insertions,1,1024)||
      !whole(passes,1,4)||!(trained_rows===null||whole(trained_rows,0,heads*buckets*insertions)))fail('INVALID_SCHEMA','invalid Engram scale group');
    const table=heads*buckets*dimension*insertions,projections=(2*heads*dimension*width+1)*insertions;
    return {table:sum.table+table,projections:sum.projections+projections,
      trained:sum.trained===null||trained_rows===null?null:sum.trained+trained_rows*dimension,
      accessed:sum.accessed+heads*dimension*insertions*passes,executed:sum.executed+projections*passes};
  },{table:0,projections:0,trained:0,accessed:0,executed:0});
  const extra=router+loop+mhc,unique=text_parameters+vision_parameters+expert.unique+memory.table+memory.projections+extra;
  const dense=expert.trainable+memory.projections+extra,sparse=memory.table;
  if(!whole(unique,1))fail('INVALID_SCHEMA','total parameter count exceeds the estimator bound');
  const parts=[[text_parameters+vision_parameters,backbone_dtype],[expert.unique,expert_dtype],[memory.table,engram_dtype],[memory.projections+extra,'fp32']];
  const raw=parts.reduce((sum,[n,dtype])=>sum+Math.ceil(n*precision[dtype]),0);
  const blocks=parts.reduce((sum,[n,dtype])=>sum+(dtype==='int4'?Math.ceil(n/64):0),0);
  const metadata=blocks?(int4_metadata_bytes_per_group===null?null:blocks*int4_metadata_bytes_per_group):0;
  const weights=metadata===null?null:raw+metadata;
  const denseOptimizer=optimizer==='adamw'?8*dense:0;
  const sparseOptimizer=optimizer==='sgd'?0:memory.trained===null?null:8*memory.trained;
  let buffers=null;
  if(runtime!==null){
    if(!object(runtime))fail('INVALID_SCHEMA','invalid runtime buffer assumptions');
    const {context,batch,hidden_width,kv_width,logical_layers,boundaries=0,activation_bytes=2}=runtime;
    if(!whole(context,1,1048576)||!whole(batch,1,1024)||![hidden_width,kv_width].every(n=>whole(n,1,32768))||
      !whole(logical_layers,1,4096)||!whole(boundaries,0,1024)||![2,4].includes(activation_bytes))fail('INVALID_SCHEMA','invalid runtime buffer assumptions');
    const tokens=context*batch;
    buffers={kv_bytes:2*tokens*kv_width*logical_layers*activation_bytes,hidden_batch_bytes:tokens*hidden_width*activation_bytes,
      forward_boundary_bytes:tokens*hidden_width*activation_bytes*boundaries};
    if(Object.values(buffers).some(n=>!Number.isSafeInteger(n)))fail('INVALID_SCHEMA','runtime buffer size overflow');
    buffers.forward_backward_boundary_bytes=2*buffers.forward_boundary_bytes;
    if(!Number.isSafeInteger(buffers.forward_backward_boundary_bytes))fail('INVALID_SCHEMA','pipeline buffer size overflow');
  }
  return {schema:1,classification:'ESTIMATED',parameters:{unique,text:text_parameters,vision:vision_parameters,ffn:expert.unique,
    engram_rows:memory.table,engram_projections:memory.projections,router,loop,mhc,dense_trainable:dense,sparse_trainable:sparse},
    per_token:{ffn_executed:expert.executed,engram_lookup:memory.accessed,engram_projection_executed:memory.executed},
    bytes:{weights_raw:raw,quant_metadata:metadata,weights,replicated_weights:weights===null?null:weights*replicas,
      dense_gradients_fp32:4*dense,dense_optimizer:denseOptimizer,sparse_optimizer:sparseOptimizer,
      sparse_optimizer_full_table:optimizer==='adamw'?8*sparse:0},buffers};
}
