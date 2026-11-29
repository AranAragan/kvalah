// Signed regional reductions bind exact assignments, a single expert/round and a
// verified checkpoint. Only the global reducer applies the outer optimizer.
import {hashJSON,isHex64,sha256} from '../protocol/hash.mjs';
import {validPublicKey,signJSON} from '../protocol/sign.mjs';
import {fail} from '../protocol/errors.mjs';
import {FORMAT,MAX_EXPERT_BYTES,verifyEnvelope} from './registry.mjs';
import {aggregateRegionalExperts,regionalExpertSums} from './aggregate.mjs';

const nameOK=id=>typeof id==='string'&&/^[\w.:-]{1,128}$/.test(id);
const expiry=24*60*60*1000;
const stableOrder=values=>[...values].sort((a,b)=>a<b?-1:a>b?1:0);
const expect=(test,message,code='INVALID_SCHEMA')=>{if(!test)fail(code,message);};
const modelIdentity=e=>({id:e.id,checkpoint:{hash:e.checkpoint.hash,frozen:e.checkpoint.frozen},
  schema_sha256:e.schema_sha256,tensors:e.tensors});

function tensorLayout(expert){
  const active=expert.tensors.filter(t=>t.trainable).sort((a,b)=>a.name<b.name?-1:a.name>b.name?1:0);
  const length=active.reduce((n,t)=>n+8*t.shape.reduce((product,x)=>product*x,1),0);
  expect(Number.isSafeInteger(length)&&length>0&&length<=2*MAX_EXPERT_BYTES,'regional tensor envelope exceeds the buffering limit');
  return {active,length};
}

export function encodeMeshFloats(expert,tensors){
  const {active,length}=tensorLayout(expert),bytes=Buffer.allocUnsafe(length);
  let offset=0;
  expect(Object.keys(tensors??{}).length===active.length,'incomplete regional tensor set','INVALID_TENSOR');
  for(const t of active){
    const data=tensors[t.name];
    expect(data instanceof Float64Array&&data.length===t.shape.reduce((a,b)=>a*b,1),'invalid regional tensor','INVALID_TENSOR');
    for(const value of data){
      expect(Number.isFinite(value),'invalid regional value','NONFINITE');
      bytes.writeDoubleLE(value,offset);
      offset+=8;
    }
  }
  return bytes;
}

export function decodeMeshFloats(expert,bytes,expected){
  const {active,length}=tensorLayout(expert);
  expect(Buffer.isBuffer(bytes)&&bytes.length===length&&isHex64(expected)&&sha256(bytes)===expected,
    'regional tensor payload differs from the signed digest','HASH_MISMATCH');
  let offset=0;
  return Object.fromEntries(active.map(t=>{
    const data=new Float64Array(t.shape.reduce((a,b)=>a*b,1));
    for(let i=0;i<data.length;i++){data[i]=bytes.readDoubleLE(offset);offset+=8;}
    return [t.name,data];
  }));
}

function validatePlan(plan,at){
  const {round,expert,assignments,regions,max_norm:maxNorm,expires}=plan;
  const ids=new Set(),devices=new Set(),groups=new Set();
  expect(plan.kind==='mesh-plan'&&Number.isSafeInteger(expires)&&expires>at&&expires<=at+expiry&&
    Array.isArray(assignments)&&assignments.length>0&&assignments.length<=4096&&Array.isArray(regions)&&regions.length>0&&regions.length<=16,
    'invalid or expired regional aggregation plan');
  expect(nameOK(round?.id)&&nameOK(expert?.id)&&isHex64(expert?.checkpoint?.hash)&&isHex64(expert?.checkpoint?.frozen)&&
    isHex64(expert?.schema_sha256)&&round.expert===expert.id&&round.parent===expert.checkpoint.hash&&
    round.schema===expert.schema_sha256&&round.frozen===expert.checkpoint.frozen&&
    Number.isFinite(maxNorm)&&maxNorm>0&&maxNorm<=1024,'regional plan does not match its expert lineage');
  tensorLayout(expert);
  for(const region of regions){
    expect(nameOK(region?.id)&&validPublicKey(region.publicKey)&&!groups.has(region.id),'invalid or duplicate regional signer');
    groups.add(region.id);
  }
  let total=0;
  for(const a of assignments){
    expect(nameOK(a?.id)&&nameOK(a.device)&&groups.has(a.group)&&!ids.has(a.id)&&!devices.has(a.device)&&
      Number.isSafeInteger(a.tokens)&&a.tokens>0,'invalid or duplicate authorized assignment');
    ids.add(a.id);devices.add(a.device);total+=a.tokens;
  }
  expect(Number.isSafeInteger(total),'regional supervised token budget overflows');
  return plan;
}

export function signMeshPlan(registry,{round,assignments,regions,max_norm=1024,ttl_ms=expiry},at=Date.now()){
  expect(Number.isSafeInteger(ttl_ms)&&ttl_ms>0&&ttl_ms<=expiry,'invalid mesh plan lifetime');
  const e=registry.get(round?.expert);
  expect(e.checkpoint,'mesh expert has no checkpoint','NOT_FOUND');
  const plan=validatePlan({kind:'mesh-plan',expert:modelIdentity(e),round,assignments,regions,max_norm,expires:at+ttl_ms},at);
  return registry.signed(plan);
}

export function collectMeshRegion({envelope,globalKey,regionalIdentity,region,base,updates},at=Date.now()){
  const plan=validatePlan(verifyEnvelope(envelope,globalKey),at);
  const authorized=plan.regions.find(r=>r.id===region&&r.publicKey===regionalIdentity?.publicKey);
  expect(authorized,'regional key is outside the signed plan','FORBIDDEN_SCOPE');
  const assignments=plan.assignments.filter(a=>a.group===region);
  const result=regionalExpertSums({expert:plan.expert,base,round:plan.round,assignments,updates,maxNorm:plan.max_norm},region);
  const bytes=encodeMeshFloats(plan.expert,result.sums);
  const manifest={format:FORMAT,kind:'mesh-regional-sums',plan_sha256:hashJSON(plan),region,updates:stableOrder(result.updates),
    tokens:result.tokens,sha256:sha256(bytes),bytes:bytes.length};
  return {envelope:{manifest,signature:signJSON(regionalIdentity.privateKey,manifest)},bytes};
}

export function mergeMeshRegions({envelope,globalKey,base,bundles,previousState=null},at=Date.now()){
  const plan=validatePlan(verifyEnvelope(envelope,globalKey),at);
  expect(Array.isArray(bundles)&&bundles.length>0&&bundles.length<=plan.regions.length,'invalid regional reports');
  const planDigest=hashJSON(plan);
  const partials=bundles.map(bundle=>{
    const region=plan.regions.find(r=>r.id===bundle.envelope?.manifest?.region);
    expect(region,'regional signer is not registered for this plan','FORBIDDEN_SCOPE');
    const m=verifyEnvelope(bundle.envelope,region.publicKey);
    expect(m.kind==='mesh-regional-sums'&&m.plan_sha256===planDigest&&m.bytes===bundle.bytes?.length,
      'regional results belong to another plan','STALE');
    return {region:region.id,tokens:m.tokens,updates:m.updates,sums:decodeMeshFloats(plan.expert,bundle.bytes,m.sha256)};
  });
  return aggregateRegionalExperts({expert:plan.expert,base,round:plan.round,assignments:plan.assignments,
    previousState,maxNorm:plan.max_norm},partials);
}
