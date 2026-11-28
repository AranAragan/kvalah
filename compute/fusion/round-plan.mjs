import {fail} from '../protocol/errors.mjs';
import {canonicalJSON} from '../protocol/hash.mjs';
import {putArtifact} from './provision.mjs';

const MAX_SHARD=16*1024**2;
const positive=(n,max)=>Number.isSafeInteger(n)&&n>0&&n<=max;

export function trainingPlan({rounds=1,epochs=1,tokenBudget=Number.MAX_SAFE_INTEGER,sampling='sequential',adaptive=false,partition='full'}={}){
  if(!positive(rounds,10000)||!positive(epochs,1000)||!positive(tokenBudget,Number.MAX_SAFE_INTEGER)||sampling!=='sequential'||typeof adaptive!=='boolean'||!['full','layers'].includes(partition))
    fail('INVALID_SCHEMA','invalid Fusion round, epoch, token budget or sampling policy');
  return {rounds,epochs,tokenBudget,sampling,adaptive,partition};
}

// A round uses equally many complete local optimizer steps on each worker. A too-short
// epoch tail is dropped explicitly. No round mixes records from different epochs.
export function planRound({plan,position,trainCount,quorum,maxLength,expert,read,cas,stepCaps=null}){
  const {local_steps,grad_accum}=expert.training;
  const stride=quorum*grad_accum;
  let {epoch,index}=position;
  if(trainCount-index<stride){epoch++;index=0;}
  if(epoch>=plan.endEpoch||trainCount<stride||plan.tokens>=plan.tokenBudget)return null;
  const rowsPerWorker=Math.max(grad_accum,Math.floor(1024**2/(maxLength*8)));
  const stepLimit=Math.min(local_steps,Math.floor(rowsPerWorker/grad_accum));
  const capacities=Array.from({length:quorum},(_,i)=>Math.min(stepLimit,stepCaps?.[i]??stepLimit));
  const limit=Math.min(capacities.reduce((a,b)=>a+b,0),Math.floor((trainCount-index)/grad_accum),Math.floor((plan.tokenBudget-plan.tokens)/grad_accum));
  if(limit<quorum)return null;
  const rows=read(index,limit*grad_accum);
  if(!Array.isArray(rows)||rows.length!==limit*grad_accum)fail('DATASET_INVALID','Fusion Train manifest row count changed');
  const tokens=rows.map(r=>{
    if(!Array.isArray(r.input_ids)||r.input_ids.length<2||r.input_ids.length>maxLength||!Array.isArray(r.target_mask)||
      r.input_ids.length!==r.target_mask.length||r.target_mask[0]||!r.target_mask.every(v=>v===0||v===1||typeof v==='boolean'))
      fail('DATASET_INVALID','invalid Fusion training row');
    const n=r.target_mask.slice(1).filter(Boolean).length;
    if(!n)fail('DATASET_INVALID','Fusion Train row does not contain supervised tokens');
    return n;
  });
  let used=0,steps=0;
  const batch=stepCaps?1:quorum;
  for(;steps+batch<=limit;steps+=batch){
    const start=steps*grad_accum,n=tokens.slice(start,start+batch*grad_accum).reduce((a,b)=>a+b,0);
    if(used+n>plan.tokenBudget-plan.tokens)break;
    used+=n;
  }
  if(steps<quorum)return null;
  const allocations=capacities.map(()=>0);
  let assigned=0;
  while(assigned<steps){
    for(const [slot,cap] of capacities.entries())if(assigned<steps&&allocations[slot]<cap){allocations[slot]++;assigned++;}
  }
  let start=0;
  const tasks=Array.from({length:quorum},(_,slot)=>{
    const localSteps=allocations[slot],per=localSteps*grad_accum;
    const shard=rows.slice(start,start+per).map(r=>({input_ids:r.input_ids,target_mask:r.target_mask}));
    const data=Buffer.from(canonicalJSON({split:'train',rows:shard}));
    if(data.length>MAX_SHARD)fail('TOO_LARGE','Fusion Train shard is too large');
    const task={slot,tokens:tokens.slice(start,start+per).reduce((a,b)=>a+b,0),steps:localSteps,
      train:putArtifact(cas,'train',data,expert.dataset_sha256)};
    start+=per;
    return task;
  });
  const end=index+steps*grad_accum;
  const next=end===trainCount?{epoch:epoch+1,index:0}:{epoch,index:end};
  return {position:{epoch,index},next,tasks,tokens:used};
}

// Keep the data and optimizer fixed. Use the previous committed attempt's wall
// time per optimizer step to size the next assignment against the lease window.
export function adaptiveStepCap(maxSteps,{wallMs,steps,leaseMs}){
  if(!Number.isFinite(wallMs)||wallMs<=0||!Number.isSafeInteger(steps)||steps<1)return maxSteps;
  return Math.max(1,Math.min(maxSteps,Math.floor(leaseMs*.5*steps/wallMs)));
}

export function partitionExpertLayers(expert,slots){
  const byLayer=new Map();
  for(const tensor of expert.tensors.filter(t=>t.trainable)){
    const layer=Number(tensor.name.split('.')[1]);
    const group=byLayer.get(layer)??{layer,bytes:0,names:[]};
    group.names.push(tensor.name);
    group.bytes+=tensor.shape.reduce((a,b)=>a*b,4);
    byLayer.set(layer,group);
  }
  if(slots<2||byLayer.size<slots)fail('INVALID_SCHEMA','layer partition requires at least one trainable layer per device');
  const assignment=Array.from({length:slots},(_,slot)=>({slot,bytes:0,names:[]}));
  for(const layer of [...byLayer.values()].sort((a,b)=>b.bytes-a.bytes||a.layer-b.layer)){
    const target=[...assignment].sort((a,b)=>a.bytes-b.bytes||a.slot-b.slot)[0];
    target.names.push(...layer.names);target.bytes+=layer.bytes;
  }
  return assignment.map(item=>({parameter_mask:item.names.sort(),result_bytes:item.bytes}));
}
