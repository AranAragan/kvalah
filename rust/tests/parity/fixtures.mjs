import { createPrivateKey, createPublicKey } from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { BUILD, ORACLE, TREE, loadOracle } from './oracle.mjs';

const dir = new URL('../fixtures/', import.meta.url);
const file = name => fileURLToPath(new URL(name, dir));
const b64 = data => Buffer.from(data).toString('base64');
const asJson = value => b64(JSON.stringify(value));
const digest = 'a1'.repeat(32);
const other = '12'.repeat(32);
const device = 'dev-0123456789abcdef0123456789abcdef';
const session = '0123456789abcdef0123456789abcdef';
const assignment = '11111111-1111-4111-8111-111111111111';
const evalId = '22222222-2222-4222-8222-222222222222';
const timestamp = 1796120000000;
const runtime = { os:'win32', os_version:'11', python:'3.12.10', sidecar:'0.4.0', kvalah:'0.10.0-fusion.1.dev.8', mlx:null, torch:'2.11.0+cu128' };
const evidence = { protocol:1, backend:'cuda', fingerprint:other, runtime };
const artifact = { kind:'validation', bytes:7, sha256:digest, chunk_bytes:262144, parts:[{ bytes:7, sha256:digest }] };
const request = { method:'post', body_b64:b64('{\r\n"x": "русский 🙂", "n": 1} \n'), timestamp, nonce:session, device_id:device };
const floats = values => Buffer.from(new Float32Array(values).buffer);
const list = [];
const add = (id, op, data, compare = 'structured', signed = false) => list.push({ id, op, compare, signed, ...data });
const canonical = (id, text) => add(id, 'canonical', { data_b64:b64(text) }, 'bytes', true);
const dto = (id, schema, data, compare = 'structured', fields = {}) => add(id, 'dto', { schema, data_b64:asJson(data), ...fields }, compare);
canonical('canonical.recursive', '{"z":[3,{"β":7,"a":null},[],{}],"A":false,"b":{},"10":1,"2":2}');
canonical('canonical.utf16', '{"":"BMP","😀":"astral","а":"Кириллица","\\ud800":"hi","\\udc00":"lo","\\uffff":"end"}');
canonical('canonical.escapes', '["\\uDBFF\\uDFFF","\\uD800x\\uDC00","\\u2028","\\u2029","\\u0000","\\u000b","\\n\\t\\r\\b\\f\\\\\\"","\\/","/"]');
canonical('canonical.binary64', '[9007199254740991,9007199254740992,9007199254740993,-0,1e-7,1e-6,1e20,1e21,1e308,1e400,-1e400,5e-324,-1e-400,2.2250738585072014e-308,1000000000000000100]');
canonical('canonical.duplicate', '{"x":0,"a":false,"\\u0078":1,"nested":{"z":0,"z":true}}');
canonical('canonical.empty-null', '[{"empty":[]},{"empty":{}},{},{"n":null},null]');
canonical('canonical.nesting', '['.repeat(75) + 'null' + ']'.repeat(75));
canonical('canonical.bad-number', '[01,1e+]');
canonical('canonical.trailing', '{"a":1}false');
canonical('canonical.lone-invalid-utf8', Buffer.from([34, 0xed, 0xa0, 0x80, 34]));
let seed = 1001n;
const f64 = Buffer.alloc(8);
const decimals = [];
for (let i = 0; i < 512; i++) {
  seed = (seed * 6364136223846793005n + 1442695040888963407n) & ((1n << 64n) - 1n);
  f64.writeBigUInt64LE(seed);
  const value = f64.readDoubleLE();
  if (Number.isFinite(value)) decimals.push(String(value));
}
canonical('canonical.binary64-seeded', '[' + decimals.join(',') + ']');
add('canonical.hash', 'canonical_hash', { data_b64:b64('{"z": 2,"a":"Кириллица"}') }, 'hash', true);
add('sha.empty', 'sha256', { data_b64:'' }, 'hash', true);
add('sha.binary', 'sha256', { data_b64:b64(Buffer.from(Array.from({ length:256 }, (_, i) => i))) }, 'hash', true);
add('sha.multiblock', 'sha256', { data_b64:b64(Buffer.alloc(65539, 0xc9)) }, 'hash', true);
for (const [i,target] of [
  '/v2/updates/%2F/parts/0?z=1&z=&a&b=&q=%25%20+',
  '/v2/./unused/%2e%2e/тест/😀?ключ=да&x=%2f',
  '/v2//devices/session?',
  '/v2/tasks/left%2Fright?name=O\'Neil&retained=%ff',
  'https://fixture.test/a/../v2/health/live?z=1&first=&item=2#fragment',
  ' /v2/pair/start?bare&bare= \t',
].entries()) {
    add('uri.'+i,'target',{ target },'structured',true);
    add('kc2.'+i,'kc2',{...request,target},'bytes',true);
}
add('kc2.empty-body','kc2',{...request,method:'get',target:'/v2/health/live',body_b64:''},'bytes',true);
add('errors.all','errors',{},'error_status');

const sampleTensor = [
  { name:'tiny.B', shape:[2], data_b64:b64(floats([0.25,-0])) },
  { name:'tiny.A', shape:[1,2], data_b64:b64(floats([1,-2.5])) },
];
add('tensor.write-legacy','tensor_write',{layout:'legacy',tensors:sampleTensor,metadata:null},'bytes',true);
add('tensor.write-legacy-metadata','tensor_write',{layout:'legacy',tensors:sampleTensor,metadata:[['рус','данные🙂'],['9','numeric'],['λ','unicode']]},'bytes',true);
add('tensor.write-legacy-empty','tensor_write',{layout:'legacy',tensors:[],metadata:[]},'bytes',true);
add('tensor.write-legacy-unicode-name','tensor_write',{layout:'legacy',tensors:[{ name:'λ.имя.A', shape:[1], data_b64:b64(floats([0.5])) }],metadata:null},'bytes',true);
add('tensor.write-fusion','tensor_write',{layout:'fusion',tensors:sampleTensor,metadata:null},'bytes',true);
const large = [
  { name:'stage.12.A', shape:[65539], zero_words:65539 },
  { name:'stage.12.B', shape:[1,2], data_b64:b64(floats([0.125,-0.25])) },
];
add('tensor.write-fusion-cross-block','tensor_write',{layout:'fusion',tensors:large,metadata:null,digest_only:true},'hash',true);
const headerBytes = (header, body) => {
  const raw = Buffer.from(JSON.stringify(header));
  const len = Buffer.alloc(8);
  len.writeBigUInt64LE(BigInt(raw.length));
  return b64(Buffer.concat([len,raw,body]));
};
add('tensor.reject-truncated','tensor_header',{data_b64:b64(Buffer.alloc(4))},'error_status');
add('tensor.reject-overlap','tensor_header',{data_b64:headerBytes({a:{dtype:'F32',shape:[1],data_offsets:[0,4]},b:{dtype:'F32',shape:[1],data_offsets:[0,4]}},Buffer.alloc(8))},'error_status');
add('tensor.reject-gap','tensor_header',{data_b64:headerBytes({a:{dtype:'F32',shape:[1],data_offsets:[4,8]}},Buffer.alloc(8))},'error_status');
add('tensor.reject-range','tensor_header',{data_b64:headerBytes({a:{dtype:'F32',shape:[1],data_offsets:[0,8]}},Buffer.alloc(4))},'error_status');
add('tensor.reject-dtype','tensor_header',{data_b64:headerBytes({a:{dtype:'I32',shape:[1],data_offsets:[0,4]}},Buffer.alloc(4))},'error_status');
add('tensor.reject-shape','tensor_header',{data_b64:headerBytes({a:{dtype:'F32',shape:[9007199254740991,9007199254740991],data_offsets:[0,4]}},Buffer.alloc(4))},'error_status');
add('tensor.reject-metadata','tensor_header',{data_b64:headerBytes({__metadata__:{n:1}},Buffer.alloc(0))},'error_status');
add('tensor.reject-nonfinite','tensor_verify',{layout:'legacy',schema:null,
  data_b64:headerBytes({'tiny.A':{dtype:'F32',shape:[1],data_offsets:[0,4]}},floats([NaN]))},'error_status');

const capabilities = { backend:'cuda',runtime,app_build:BUILD, runtime_check:null,
  variants:[{profile_id:'fixture',variant_id:'cuda-nf4',files_digest:other}],fusion_evaluation_v1:true,preflight_ready:true };
dto('dto.health','health',{ok:true,server_time:timestamp,protocol_version:'2.0',features:['chunked-update-v1','fusion-evaluation-v1']});
dto('dto.session','session',{session_id:session,state:'active',server_time:timestamp,heartbeat_s:10});
dto('dto.error','error',{error:{code:'SESSION_REQUIRED',message:'new session required',correlation_id:'fixture-id',details:null}});
dto('dto.runtime','runtime_evidence',evidence);
dto('dto.runtime-reject-sidecar','runtime_evidence',{...evidence,runtime:{...runtime,sidecar:'0.3.0'}},'error_status');
dto('dto.runtime-normalize','runtime_evidence',{...evidence,runtime:{...runtime,mlx:'a'.repeat(101),os_version:'\u0001'}});
dto('dto.capabilities','capabilities',capabilities);
dto('dto.heartbeat','heartbeat',{session_id:session,status:{state:'IDLE',eligible:true,pause_reason:null},capabilities,metrics:{vram_free_bytes:7340032}});
dto('dto.heartbeat-absent','heartbeat',{session_id:session,capabilities:null});
dto('dto.artifact','artifact',artifact);
dto('dto.artifact-bad-part','artifact',{...artifact,parts:[{bytes:4,sha256:digest}]},'error_status');
dto('dto.dataset','dataset', {
    dataset_id:'sft-fixture', revision:'1', license:'CC0-1.0', source:'synthetic', provenance:'fixture',
    preprocessing_version:'fixture', profile_id:'fixture', max_length:256, tokenizer_hash:digest, chat_template_hash:other,
    tokenizer_options:{training_mode:'finetuning',prefix_mode:'serving'}, split_seed:73,
    split_counts:{train:1,validation:1,test:1},
    tokens_by_split:{train:{processed:16,supervised:4},validation:{processed:17,supervised:6},test:{processed:19,supervised:7}},
    shards:{train:[{sha256:digest,rows:1}],validation:[{sha256:other,rows:1}],test:[{sha256:'5a'.repeat(32),rows:1}]},
    split_fingerprint:digest, group_audit:{disjoint:true}, synthetic:true,status:'SMOKE_ONLY',
});
dto('dto.cursor','cursor',{epoch:0,index:4});
dto('dto.compute-assignment','compute_assignment',{ manifest: {
    protocol_version:'2.0', task_type:'ffa_lora_sft', task_id:'task-'+assignment,lease_id:'lease-fixture',
    experiment_id:'experiment-fixture', round:0, round_attempt:1, device_id:device,
    base_adapter_hash:other,frozen_A_hash:digest,schema_hash:other,dataset_shard_hash:digest,
    expected_supervised_tokens:4,lease_expires_at:timestamp+10000,round_deadline_at:timestamp+20000,model_files_digest:null,
    max_length:256,optimizer:{name:'adamw',lr:0.001},mask_checksum:digest,
},signature:'fixture-envelope'});
dto('dto.fusion-assignment','fusion_assignment',{manifest:{
    id:assignment,device,parent:other,artifacts:[{...artifact,kind:'train'}],runtime_evidence:evidence,round_contract_sha256:null,
    training:{local_steps:4,lr:0.0001,grad_accum:1},frozen:digest,
},signature:'fixture-envelope'});
dto('dto.contract','contract',{
    id:assignment+':1',allowed_workers:[device],parent:other,parent_version:1,dataset_sha256:digest,context:256,
    cursor:{epoch:0,index:4},next_cursor:{epoch:0,index:8},quorum:1,train_tokens:4,aggregation:'fedavg',
    missing_result:{policy:'wait_for_named_workers_then_reject',timeout_ms:7200000},
    acceptance:{require_all_slots:true,exact_tokens:true,frozen_tensors:'unchanged',metric:'validation_nll',
      min_relative_improvement:0.01,max_relative_perplexity_growth:null},
    slots:[{slot:0,device_id:device,backend:'cuda',model_variant:'cuda-nf4',model_sha256:digest,runtime:evidence,
      train_indices:[4,5,6,7],train_sha256:other,tokens:4,steps:4,parameter_mask:null}],
});
const governor = {kind:'paused',reason:'manual_pause',at_ms:3.25};
dto('dto.governor','governor_event',governor);
dto('dto.training-receipt','training_receipt',{record:{
    format:'kvalah-fusion-training-receipt/1',assignment_id:assignment,device_id:device,parent_sha256:other,
    train_sha256:digest,round_contract_sha256:null,update_sha256:digest,supervised_tokens:4,steps:4,status:'UPDATE_READY',
    frozen_unchanged:true,metrics:{compute_ms:5.25},governor_events:[governor],runtime:evidence,
},signature:'fixture-envelope'});
dto('dto.evaluation-assignment','evaluation_assignment',{manifest:{
    format:'kvalah-fusion/1',kind:'evaluation-only',protocol_version:1,operation:'evaluate',assignment_id:assignment,
    evaluation_id:evalId,device_id:device,backend:'cuda',model_sha256:other,evaluation_mode:'bare',
    dataset_manifest_sha256:other,checkpoint_sha256:null,adapter_schema:null,validation_sha256:digest,split:'validation',
    rows_sha256:digest,runtime_evidence:evidence,context:256,expected_rows:1,expected_supervised_tokens:4,
    memory_profile:{purpose:'fusion-evaluation',runtime},memory_requirements:{ram_bytes:1024,vram_bytes:2048},
    artifacts:[artifact],lease_expires_at:timestamp+10000,expiration:timestamp+20000,
},signature:'fixture-envelope'});
dto('dto.evaluation-receipt','evaluation_receipt',{record:{
    assignment_id:assignment,evaluation_id:evalId,device_id:device,status:'COMPLETE',
    passes:[{mode:'bare',rows:1,supervised_tokens:4,nll:1.25}],model_sha256:other,checkpoint_sha256:null,runtime_evidence:evidence,
},signature:'fixture-envelope'});
dto('dto.memory-calibration','memory_calibration',{record:{
    version:1,method:'fusion-evaluation-cold-warm-v1',profile:{purpose:'fusion-evaluation',runtime,device_id:device},
    recorded_at:timestamp,expires_at:timestamp+1000,samples:['cold','warm'].map(residency=>({
      residency,system_available_start_bytes:1000,system_available_min_bytes:800,allocator_peak_bytes:200,
      process_peak_bytes:500,process_baseline_bytes:250,memory_pressure:'unavailable',
    })),assignment_id:assignment,
},signature:'fixture-envelope'});
dto('dto.step','step',{step:1,loss:2.23333333333,supervised_tokens:4,grad_norm_before_clip:1.3},'numeric',{numeric_paths:{'/loss':0.0001}});
dto('dto.desktop','desktop_rpc',{type:'request',id:1,method:'GET',route:'state',body:{},cancellable:false,stream:false});
dto('dto.desktop-response','desktop_rpc',{type:'response',id:1,ok:true,data:null});
for (const value of [
    {type:'hello',protocol:1,token:'synthetic',client:'fixture',scope:'device',workspace:null},
    {type:'call',id:0,method:'lease',args:{}},
    {type:'cancel',id:'fixture-call'},
    {type:'result',id:3,ok:true,result:null},
    {type:'welcome',protocol:1,pid:1,model:null,workspace:false,limits:{}},
]) dto('dto.offload-'+value.type,'offload',value);
dto('dto.offload-reject-null-args','offload',{type:'call',id:0,method:'lease',args:null},'error_status');
dto('dto.offload-reject-unknown','offload',{type:'hello',protocol:1,token:'synthetic',extra:1},'error_status');
dto('dto.sidecar-command','sidecar_command',{cmd:'tokenize',id:'c1',model_dir:'fixture',rows:[{text:'Ёж 🙂'}]});
dto('dto.sidecar-fusion-text','sidecar_message',{type:'fusion_text',id:'c2',text:'Привет, hello 🙂',generated_tokens:4});
dto('dto.sidecar-error','sidecar_message',{type:'error',code:'INVALID_SCHEMA',message:'command must be a JSON object'});
dto('dto.sidecar-trace','sidecar_trace',[
    {type:'permit_request',id:'c1',step:1},{type:'permit_request',id:'c2',step:1},
    {type:'step',id:'c1',step:1,loss:1.25,supervised_tokens:2},{type:'result',id:'c2',data:null},
],'semantic_events',{event_lane:'id'});
dto('dto.renew-diagnostics','renew_diagnostics',{assignment_id:assignment,status:null,code:'UNAVAILABLE',source:'transport',errno:'ECONNRESET',stage:'read'});
for (const [id, args] of Object.entries({
    timeout:{status:null,errno:'ETIMEDOUT',code:'UNAVAILABLE',source:'transport'},
    rate:{status:429,code:'RATE_LIMITED',source:'http'},
    unavailable:{status:503,code:'UNAVAILABLE',source:'http'},
    unknown:{status:503,code:'UNAVAILABLE',source:'local'},
    bad_signature:{status:401,code:'BAD_SIGNATURE',source:'http'},
    lease:{status:410,code:'LEASE_EXPIRED',source:'http'},
})) add('renew.'+id,'renew',{data_b64:asJson(args)});

const keySeed = Buffer.from('9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60','hex'); // public RFC 8032 test seed
const privateDer = Buffer.concat([Buffer.from('302e020100300506032b657004220420','hex'), keySeed]);
const key = createPublicKey(createPrivateKey({key:privateDer,type:'pkcs8',format:'der'})).export({type:'spki',format:'der'}).toString('base64');
const [root, mode] = process.argv.slice(2);
if (mode !== 'generate' || !root) throw Error('usage: node fixtures.mjs ORACLE_ROOT generate');
const oracle = await loadOracle(root);
const message = {s:'подпись 🙂',nested:{z:1,a:2},records:[false,null]};
const canonicalSignature = oracle.sign.signJSON(privateDer.toString('base64'), message);
const rfcSignature = oracle.sign.signBytes(privateDer.toString('base64'), Buffer.alloc(0));
add('signature.rfc8032','ed25519',{key,signature:rfcSignature,data_b64:'',canonical:false},'structured',true);
add('signature.envelope','ed25519',{key,signature:canonicalSignature,data_b64:asJson(message),canonical:true},'structured',true);
add('signature.changed-message','ed25519',{key,signature:canonicalSignature,data_b64:asJson({...message,s:'другой текст'}),canonical:true},'error_status',true);
const written = oracle.observations(list.filter(c=>c.op==='tensor_write'));
const legacy = written.find(o=>o.id==='tensor.write-legacy-metadata').outcome.value.bytes_b64;
const streamed = written.find(o=>o.id==='tensor.write-fusion').outcome.value.bytes_b64;
add('tensor.read-legacy-header','tensor_header',{data_b64:legacy},'structured');
add('tensor.verify-legacy','tensor_verify',{layout:'legacy',schema:null,data_b64:legacy},'structured',true);
add('tensor.verify-fusion','tensor_verify',{layout:'fusion',schema:sampleTensor.map(t=>({name:t.name,dtype:'F32',shape:t.shape,trainable:t.name.endsWith('.B')})),data_b64:streamed},'structured',true);
const cases = list;
const output = JSON.stringify(cases, null, 2)+'\n';
writeFileSync(file('cases.json'), output);
writeFileSync(file('golden.json'),JSON.stringify({
    version:1,oracle_commit:ORACLE,oracle_tree:TREE,oracle_build:BUILD,cases_sha256:oracle.hash.sha256(output),
    observations:oracle.observations(cases),
},null,2)+'\n');
console.log(JSON.stringify({cases:cases.length,oracle:ORACLE,cases_sha256:oracle.hash.sha256(output)}));
