import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { aggregateExpert, aggregateRegionalExperts, regionalExpertSums } from '../../../compute/fusion/aggregate.mjs';
import { aggregateTensorFiles, verifyTensorFile } from '../../../compute/fusion/tensor-file.mjs';
import { canonicalJSON, hashJSON, sha256 } from '../../../compute/protocol/hash.mjs';
import { newKeyPair, signJSON } from '../../../compute/protocol/sign.mjs';
import { signMeshPlan, collectMeshRegion, mergeMeshRegions } from '../../../compute/fusion/mesh.mjs';
import { FORMAT } from '../../../compute/fusion/registry.mjs';
import { decode, encode } from '../../../compute/protocol/safetensors.mjs';
import { fedavg } from '../../../compute/protocol/aggregate.mjs';
import { canonicalAdapter } from '../../../compute/protocol/canonical.mjs';
import { frozenAHash, getProfile, onlyB } from '../../../compute/protocol/schema.mjs';

const [executable, destination] = process.argv.slice(2);
const temporary = fs.realpathSync.native(os.tmpdir());
const root = fs.mkdtempSync(path.join(temporary, 'kvalah-rust06-reducers-'));
const cases = [];
const elapsed = start => performance.now() - start;
function observeNode(run) {
  const start = performance.now(), cpu = process.cpuUsage();
  const value = run();
  const {user,system} = process.cpuUsage(cpu);
  return {value, metrics:{wall_ms:elapsed(start),cpu_us:user+system,
    cumulative_peak_rss_bytes:process.resourceUsage().maxRSS*1024}};
}
const bytes = name => fs.readFileSync(path.join(root, name));
const file = (name, data) => {
  const target = path.join(root, name);
  fs.writeFileSync(target, data);
  return { path:target, sha256:sha256(data) };
};
const output = name => path.join(root, `${name}.safetensors`);
const run = job => {
  const start = performance.now();
  const response = execFileSync(path.resolve(executable), [], {input:canonicalJSON(job)+'\n',encoding:'utf8',timeout:30000,windowsHide:true});
  return { ...JSON.parse(response), rust_wall_ms:elapsed(start) };
};
const shape = [2,2];
const weights = data => ({shape, data: new Float32Array(data)});
const a = 'layers.0.ffn.A';
const b = 'layers.0.ffn.B';
const c = 'layers.1.ffn.B';
const schema = [a,b,c].map(name=>({name,shape,dtype:'F32',trainable:name!==a}));
const base = encode({[a]:weights([-0,0,.125,1]),[b]:weights([.5,1,-1,.1]),[c]:weights([-.02,.25,.1,0])});
const init = file('base.safetensors',base);
const frozen = verifyTensorFile(init.path,schema).frozen;
const expert = {id:'fixture',tensors:schema,schema_sha256:hashJSON(schema),checkpoint:{hash:init.sha256,frozen}};
const assignments = [
  {id:'r3',device:'fixture-3',tokens:19,group:'\u{10000}'},
  {id:'r1',device:'fixture-1',tokens:12,group:'\uefff'},
  {id:'r2',device:'fixture-2',tokens:7,group:'\u{10000}'},
];

function prepare(name, algorithm, config, roundBase, previous, suffix) {
  const baseArtifact = file(`${name}-input.safetensors`,roundBase);
  const definition = {...expert,checkpoint:{...expert.checkpoint,hash:baseArtifact.sha256}};
  const round = {id:name,expert:expert.id,schema:expert.schema_sha256,parent:baseArtifact.sha256,frozen,algorithm,config,min_devices:3};
  const newRows = assignments.map((value,i) => {
    const payload = encode({[b]:weights([i*.05,.9+.01*i,-.5-suffix*.002,i*.025]),[c]:weights([i*.03,.21+i*.02,.01+suffix*.002,.11])});
    const identity = {id:value.id,device:value.device,round:round.id,expert:expert.id,parent:round.parent,schema:round.schema,
      frozen,config:hashJSON({algorithm,config}),tokens:value.tokens,payload_sha256:sha256(payload)};
    return { identity, payload, path:file(`${name}-${value.id}.safetensors`,payload).path };
  });
  const options = { expert:definition,round,base:roundBase,previousState:previous,assignments,
    updates:newRows.map(row=>({...row.identity,payload:row.payload})),maxNorm:1024 };
  const request = { expert:definition,round,base:baseArtifact.path,previous:state(previous),assignments,max_norm:1024 };
  const updates = newRows.map(({identity,path})=>({identity,path}));
  return { options,request,updates };
}

function state(value) {
  if (!value) return null;
  const serialize = tensors => Object.fromEntries(Object.entries(tensors).map(([key,items])=>[key,Array.from(items)]));
  return {...value,moments:serialize(value.moments),squares:serialize(value.squares)};
}

function compareExpert(name, prepared) {
  const {value:oracle,metrics:node} = observeNode(()=>aggregateExpert(prepared.options));
  const observed = run({op:'expert',request:prepared.request,updates:prepared.updates,output:output(name)});
  assert.equal(observed.status,'PASS',observed.message);
  assert.equal(observed.sha256,sha256(oracle.payload),name);
  assert.deepEqual(fs.readFileSync(output(name)),oracle.payload);
  assert.deepEqual(observed.state,state(oracle.state));
  assert.deepEqual(observed.metrics,oracle.metrics);
  cases.push({name,status:'PASS',sha256:observed.sha256,node_wall_ms:node.wall_ms,rust_wall_ms:observed.rust_wall_ms,
    process_metrics:{node,rust_with_staging:observed.process_metrics}});
  return oracle;
}

function regions() {
  const name = 'regional-fedadam';
  const {options,request,updates} = prepare(name,'fedadam',{lr:.1,beta1:.9,beta2:.99,eps:.001},base,null,2);
  const groups = [...new Set(assignments.map(r=>r.group))];
  const partials = [];
  const oracleParts = [];
  for (const region of groups) {
    const local = assignments.filter(a=>a.group===region);
    const ids = new Set(local.map(v=>v.id));
    const node = regionalExpertSums({...options,assignments:local,updates:options.updates.filter(u=>ids.has(u.id))},region);
    const rust = run({op:'regional_sums',request:{...request,assignments:local},updates:updates.filter(u=>ids.has(u.identity.id)),region});
    assert.equal(rust.status,'PASS',rust.message);
    assert.deepEqual(rust.partial,{region,tokens:node.tokens,updates:node.updates,
      sums:Object.fromEntries(Object.entries(node.sums).map(([key,data])=>[key,Array.from(data)]))});
    partials.push(rust.partial);
    oracleParts.push({region,...node});
  }
  const {value:node,metrics:nodeUsage} = observeNode(()=>aggregateRegionalExperts(options,oracleParts));
  const rust = run({op:'reduce_regions',request,partials:partials.toReversed(),output:output(name)});
  assert.equal(rust.status,'PASS',rust.message);
  assert.deepEqual(fs.readFileSync(output(name)),node.payload);
  assert.deepEqual(rust.state,state(node.state));
  assert.deepEqual(rust.metrics,node.metrics);
  cases.push({name,status:'PASS',sha256:rust.sha256,rust_wall_ms:rust.rust_wall_ms,node_wall_ms:nodeUsage.wall_ms,
    process_metrics:{node:nodeUsage,rust_with_staging:rust.process_metrics}});
  rejects('duplicate-region','CONFLICT',{op:'reduce_regions',request,partials:[partials[0],...partials]});
  rejects('wrong-regional-token-weight','TOKEN_MISMATCH',{op:'reduce_regions',request,
    partials:[{...partials[0],tokens:partials[0].tokens+1},...partials.slice(1)]});
}

function streamed() {
  const updates = [
    {id:'a',device:'d0',tokens:5,mask:[b],file:file('mask-a.safetensors',encode({[b]:weights([.6,.3,-.13,.22])}))},
    {id:'b',device:'d1',tokens:9,mask:[c],file:file('mask-b.safetensors',encode({[c]:weights([.07,-.26,1,.3])}))},
    {id:'c',device:'d2',tokens:12,mask:[b,c],file:file('mask-c.safetensors',encode({[b]:weights([.9,.13,-.23,.62]),[c]:weights([.16,.14,.9,.72])}))},
  ];
  const request = {op:'file',base:init,updates:updates.toReversed(),schema,frozen,min_devices:3,max_norm:1024,required_coverage:[b,c]};
  const start = performance.now();
  const node = aggregateTensorFiles({base:init.path,updates:updates.map(item=>({...item,file:item.file.path})),
    output:output('masked-oracle'),schema,minDevices:3,requiredCoverage:[b,c]});
  const nodeWall = elapsed(start);
  const rust = run({...request,output:output('masked')});
  assert.equal(rust.status,'PASS',rust.message);
  assert.deepEqual(fs.readFileSync(output('masked')),fs.readFileSync(output('masked-oracle')));
  assert.equal(rust.reduction.total,26);
  assert.equal(rust.sha256,node.sha256);
  assert.equal(rust.reduction.frozen,frozen);
  cases.push({name:'masked-file',status:'PASS',sha256:rust.sha256,node_wall_ms:nodeWall,rust_wall_ms:rust.rust_wall_ms,io:rust.reduction.io});
  // One exactly representable change of +1.0. The inclusive bound must
  // admit equality, and multiplying the squared limit by four must be caught.
  const unit = file('unit-delta.safetensors',encode({
    [b]:weights([1.5,1,-1,.1]), [c]:weights([-.02,.25,.1,0])
  }));
  const edge = {...request,updates:[{...updates[2],file:unit}],min_devices:1,max_norm:1};
  const exact = run({...edge,output:output('norm-at-limit')});
  assert.equal(exact.status,'PASS',exact.message);
  cases.push({name:'norm-at-limit',status:'PASS',sha256:exact.sha256});
  rejects('norm-above-limit','UPDATE_NORM_LIMIT',{...edge,max_norm:0.75});
  rejects('wrong-frozen','FROZEN_A_CHANGED',{...request,frozen:'0'.repeat(64)});
  rejects('wrong-mask','INVALID_SCHEMA',{...request,updates:[{...updates[0],mask:[a]},...updates.slice(1)]});
  rejects('missing-contributor','INVALID_SCHEMA',{...request,updates:[updates[0]],min_devices:1});
  rejects('quorum','INVALID_SCHEMA',{...request,updates:updates.slice(1)});
  rejects('duplicate-worker','CONFLICT',{...request,updates:[{...updates[0],device:updates[1].device},...updates.slice(1)]});
  rejects('wrong-checksum','HASH_MISMATCH',{...request,updates:[{...updates[0],file:{...updates[0].file,sha256:'0'.repeat(64)}},...updates.slice(1)]});
  const nan = bytes('mask-a.safetensors');
  nan.writeUInt32LE(0x7fc00000,nan.length-4);
  rejects('non-finite','NONFINITE',{...request,updates:[{...updates[0],file:file('nan.safetensors',nan)},...updates.slice(1)]});
}

function compute() {
  process.env.KVALAH_COMPUTE_TEST='1';
  const profile = getProfile('tiny-test-ffa-r4');
  const parent = canonicalAdapter(profile,1234);
  const updates = [9,1,7].map((n,i)=>{
    const b = onlyB(parent);
    const tensors = Object.fromEntries(Object.entries(b).map(([name,t])=>[name,{shape:t.shape,data:new Float32Array(t.data).fill((i-2)*.25)}]));
    return { id:`task-${n}`,weight:n,tensors,device:`device-${i}`, file:file(`compute-${i}.safetensors`,encode(tensors)) };
  });
  for (const order of ['sorted','given']) {
    const start = performance.now();
    const node=fedavg(parent,updates,profile,{order});
    const published=encode(node.tensors,{kind:'kvalah-ffa-adapter',profile:profile.id,round:'1'});
    const nodeWall = elapsed(start);
    const rust=run({op:'compute',base:file('compute-base.safetensors',encode(parent)),
      updates:updates.map(({id,weight,device,file})=>({id,tokens:weight,device,file})),
      round:{profile:profile.id,frozen:frozenAHash(parent),round:1,order},output:output(`compute-${order}`)});
    assert.equal(rust.status,'PASS',rust.message);
    assert.deepEqual(decode(published).metadata,decode(fs.readFileSync(output(`compute-${order}`))).metadata);
    assert.deepEqual(published,fs.readFileSync(output(`compute-${order}`)));
    assert.deepEqual(rust.reduction.order,node.order);
    cases.push({name:`compute-${order}`,status:'PASS',sha256:rust.sha256,node_wall_ms:nodeWall,rust_wall_ms:rust.rust_wall_ms,io:rust.reduction.io});
  }
}

function signedMesh() {
  const {request,options,updates}=prepare('signed-mesh','fedadam',{lr:.1,beta1:.9,beta2:.99,eps:.001},base,null,1);
  const global=newKeyPair(), at=1_000_000;
  const authorized=assignments.map((a,i)=>({...a,group:i===1?'east':'west'}));
  const regions=[...new Set(authorized.map(a=>a.group))].map(id=>({id,identity:newKeyPair()}));
  const registry={get:()=>options.expert,signed(value){
    const manifest={format:FORMAT,...value};
    return {manifest,signature:signJSON(global.privateKey,manifest)};
  }};
  const envelope=signMeshPlan(registry,{round:options.round,assignments:authorized,
    regions:regions.map(r=>({id:r.id,publicKey:r.identity.publicKey})),max_norm:options.maxNorm,ttl_ms:60_000},at);
  const transport={plan:envelope,at,global_key:global.publicKey,base:request.base};
  const paths=[], bundles=[];
  for(const {id,identity} of regions) {
    const localIds=new Set(authorized.filter(a=>a.group===id).map(a=>a.id));
    const ref=collectMeshRegion({envelope,globalKey:global.publicKey,regionalIdentity:identity,region:id,base,
      updates:options.updates.filter(u=>localIds.has(u.id))},at);
    const dest=output('mesh-'+id);
    const job={op:'mesh_collect',request:transport,region:id,public_key:identity.publicKey,fixture_signer:identity.privateKey,
      updates:updates.filter(u=>localIds.has(u.identity.id))};
    const rust=run({...job,output:dest});
    assert.equal(rust.status,'PASS',rust.message);
    assert.deepEqual(rust.envelope,ref.envelope);
    assert.deepEqual(fs.readFileSync(dest),ref.bytes);
    paths.push({envelope:ref.envelope,path:dest});
    bundles.push({envelope:rust.envelope,bytes:fs.readFileSync(dest)});
    if(paths.length===1) rejects('mesh-outside-signer','FORBIDDEN_SCOPE',{...job,public_key:global.publicKey});
  }
  const ref=mergeMeshRegions({envelope,globalKey:global.publicKey,base,bundles},at);
  const job={op:'mesh_merge',request:transport,bundles:paths.toReversed()};
  const merged=run({...job,output:output('mesh-global')});
  assert.equal(merged.status,'PASS',merged.message);
  assert.deepEqual(fs.readFileSync(output('mesh-global')),ref.payload);
  assert.deepEqual(merged.state,state(ref.state));
  assert.deepEqual(merged.metrics,ref.metrics);
  cases.push({name:'signed-mesh-cross-runtime',status:'PASS',regions:paths.length,sha256:merged.sha256});
  rejects('mesh-expired-plan','INVALID_SCHEMA',{...job,request:{...transport,at:at+60_000}});
  const altered=Buffer.from(bundles[0].bytes);
  altered[0]^=1;
  rejects('mesh-digest-mismatch','HASH_MISMATCH',{...job,bundles:[{...paths[0],path:file('bad-regional-payload',altered).path}]});
}

function rejects(name, code, job) {
  const result = run({...job,output:output(name)});
  assert.equal(result.status,'REJECTED',name);
  assert.equal(result.code,code,name);
  assert.equal(fs.existsSync(output(name)),false,name);
  cases.push({name,status:'PASS',observed_error:code});
}

try {
  compute();
  streamed();
  for (const algorithm of ['fedavg','fedavgm','fedadam','fedyogi','fedprox','diloco']) {
    const config = {lr:.075,beta1:.89,beta2:.995,eps:.0001,...(algorithm==='fedprox'?{mu:.2}:{})};
    const first = compareExpert(`${algorithm}-first`,prepare(`${algorithm}-first`,algorithm,config,base,null,1));
    compareExpert(`${algorithm}-continued`,prepare(`${algorithm}-continued`,algorithm,config,first.payload,first.state,2));
  }
  regions();
  signedMesh();
  const {request,updates}=prepare('reject','fedyogi',{},base,null,1);
  rejects('wrong-parent','CONFLICT',{op:'expert',request:{...request,round:{...request.round,parent:'0'.repeat(64)}},updates});
  rejects('wrong-update-schema','CONFLICT',{op:'expert',request,updates:[{...updates[0],identity:{...updates[0].identity,schema:'0'.repeat(64)}},...updates.slice(1)]});
  rejects('wrong-token-weight','CONFLICT',{op:'expert',request,updates:[{...updates[0],identity:{...updates[0].identity,tokens:1}},...updates.slice(1)]});
  const result={status:'PASS',source:process.env.KVALAH_CANDIDATE_SHA??null,scope:'synthetic local Node/Rust reduction',cases};
  fs.writeFileSync(destination,JSON.stringify(result,null,2)+'\n');
  console.log(JSON.stringify({status:result.status,cases:cases.length}));
} finally {
  if(path.dirname(root)===temporary&&fs.realpathSync.native(root)===root)fs.rmSync(root,{recursive:true,force:true,maxRetries:4});
}
