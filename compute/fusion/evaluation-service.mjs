import {createHash} from 'node:crypto';
import {canonicalJSON,hashJSON,isHex64,sha256} from '../protocol/hash.mjs';
import {fail} from '../protocol/errors.mjs';
import {PINNED} from '../registry.mjs';
import {researchProvenance} from '../mlx-conversion.mjs';
import {indexStoredFile} from './stream.mjs';
import {detectBase} from './builder.mjs';
import {EVALUATION_MAX_ROWS,EVALUATION_MODES,evaluationProfile} from './evaluation-protocol.mjs';
import {runtimeCheck} from './runtime-evidence.mjs';

const MAX_VALIDATION_BYTES=16*1024**2;
const tokenizerNames=['tokenizer.json','tokenizer_config.json','special_tokens_map.json','chat_template.jinja','chat_template.json','tekken.json','tokenizer.model'];

function sourceTokenizer(files){
  const hash=createHash('sha256');
  let found=false;
  for(const name of tokenizerNames){
    const file=files?.find(f=>f.path===name);
    if(file&&isHex64(file.sha256)){
      hash.update(name+'\0');hash.update(Buffer.from(file.sha256,'hex'));found=true;
    }
  }
  return found?hash.digest('hex'):null;
}

function candidateSpec(expert){
  const inner=expert.tensors.find(t=>t.name.endsWith('.gate.weight'));
  return {sha256:expert.schema_sha256,tensors:expert.tensors,spec:{key:expert.key,kind:expert.kind,layers:expert.layers,
    rank:expert.rank,alpha:expert.alpha,intermediate:inner?.shape[0]??null,training_mode:inner?.trainable===false?'down':'full'}};
}

export function createEvaluationService({coord,registry,queue,readDatasetSplit,localEvaluator,requireRuntime=false}){
  function inputs(){
    const devices=coord.listDevices().filter(d=>d.state==='active'&&['cuda','mlx'].includes(d.capabilities?.backend));
    const datasets=coord.listDatasets().filter(d=>d.group_audited&&d.license&&d.split_counts?.validation>0);
    const checkpoints=registry.list().flatMap(e=>{
      const dataset=datasets.find(d=>d.manifest_hash===e.dataset_sha256);
      if(!dataset)return [];
      return registry.versions(e.id).map(v=>({expert_id:e.id,expert_name:e.name,version:v.version,sha256:v.hash,
        provenance:v.assessment?.passed?'validated':'stored',dataset_id:dataset.id}));
    });
    const variants=coord.variants().filter(v=>isHex64(v.files_digest)&&researchProvenance(v));
    return {devices:devices.map(d=>({id:d.id,alias:d.alias,backend:d.capabilities.backend,online:d.online,
      supported:d.capabilities.fusion_evaluation_v1===true&&(!requireRuntime||d.capabilities.fusion_reliable_v1===true&&!!runtimeCheck(d.capabilities.runtime_check)),variants:d.capabilities.variants})),datasets,checkpoints,
      models:variants.map(v=>({profile_id:v.profile_id,variant_id:v.variant_id,sha256:v.files_digest}))};
  }

  function makeConfig(input,{store=false}={}){
    const {device_id,backend,evaluation_mode,dataset_id,expert_id,version}=input;
    const operation=input.operation??'evaluate',split=input.split??'validation';
    if(!Object.hasOwn(EVALUATION_MODES,evaluation_mode)||!['cuda','mlx'].includes(backend)||!['preflight','evaluate'].includes(operation)||!['validation','test'].includes(split))
      fail('INVALID_SCHEMA','choose the backend and evaluation mode');
    const device=coord.listDevices().find(d=>d.id===device_id&&d.state==='active');
    if(!device)fail('NOT_FOUND','choose an approved physical Worker');
    if(device.capabilities?.fusion_evaluation_v1!==true)fail('UNSUPPORTED_PROTOCOL','Worker needs a Remote Evaluation compatible version');
    const runtime=runtimeCheck(device.capabilities.runtime_check)?.evidence;
    if((requireRuntime||split==='test')&&(!device.capabilities.fusion_reliable_v1||runtime?.backend!==backend))
      fail('RUNTIME_MISMATCH','remote evaluation requires the verified Worker runtime');
    const dataset=coord.listDatasets().find(d=>d.id===dataset_id&&d.group_audited&&d.license);
    if(!dataset)fail('DATASET_REQUIRED','choose a licensed dataset with audited Validation');
    const manifest=coord.datasetManifest(dataset_id);
    const manifestRaw=Buffer.from(canonicalJSON(manifest));
    if(!manifest.group_audit||sha256(manifestRaw)!==dataset.manifest_hash)fail('DATASET_INVALID','registered dataset manifest has changed');
    const count=manifest.split_counts?.[split];
    if(!Number.isSafeInteger(count)||count<1||count>EVALUATION_MAX_ROWS)fail('DATASET_INVALID','requested split row count is unsupported');
    const source=PINNED[manifest.profile_id]?.['cuda-nf4'];
    if(!source)fail('MODEL_UNVERIFIED','dataset profile has no pinned official Fusion model');
    const model_variant=backend==='mlx'?'mlx-4bit':'cuda-nf4';
    const advertised=device.capabilities.variants?.find(v=>v.profile_id===manifest.profile_id&&v.variant_id===model_variant);
    const model_sha256=advertised?.files_digest;
    const variants=coord.variants().filter(v=>v.profile_id===manifest.profile_id&&researchProvenance(v));
    const model=variants.find(v=>v.files_digest===model_sha256&&v.variant_id===model_variant);
    const official=variants.find(v=>v.variant_id==='cuda-nf4'&&v.manifest?.pinned?.source_revision===source.source_revision&&
      v.manifest?.pinned?.source_repo===source.source_repo&&v.manifest?.provenance_check?.verified===true);
    if(!model||!official)fail('MODEL_UNVERIFIED','the Worker model and its official BF16 source must have verified provenance');
    const attestation=model.manifest.local_conversion;
    const source_revision=source.source_revision;
    const expert=evaluation_mode==='bare'?null:registry.get(expert_id,Number.isSafeInteger(version)&&version>=1?version:-1);
    if(expert&&(expert.dataset_sha256!==dataset.manifest_hash||expert.base.backbone_sha256!==official.files_digest||
      expert.base.revision!==source_revision||expert.base.tokenizer_sha256!==manifest.tokenizer_hash))
      fail('DATASET_INVALID','checkpoint, official base and pinned Validation do not match');
    const local=localEvaluator();
    const sourceFiles=attestation?.source?.files??variants.find(v=>v.variant_id==='mlx-4bit')?.manifest.local_conversion?.source?.files;
    const localBase=!expert&&!sourceFiles&&local?.files_digest===official.files_digest?
      detectBase({...local,architecture_ok:true}):null;
    const auditTokenizer=expert?.base.tokenizer_sha256??sourceTokenizer(sourceFiles)??localBase?.tokenizer_sha256;
    if(auditTokenizer!==manifest.tokenizer_hash)fail('DATASET_INVALID','Validation was tokenized with a different tokenizer');
    const dimensions=official.manifest.architecture;
    const width=dimensions?.hidden_size??expert?.base.width??localBase?.width;
    const intermediate=dimensions?.intermediate_size??localBase?.intermediate;
    const vocab=dimensions?.vocab_size??localBase?.vocab;
    const bf16=official.manifest.total_bytes;
    const model_bytes=backend==='mlx'?attestation?.conversion.output_files.reduce((n,file)=>n+file.size,0):
      Math.ceil((bf16??(expert?.base.parameters??localBase?.parameters)*2)*.43);
    if(![width,intermediate,vocab,model_bytes].every(n=>Number.isSafeInteger(n)&&n>0))
      fail('MODEL_UNVERIFIED','verified model layout or size is unavailable');

    const rows=readDatasetSplit(manifest,split,0,count+1).map(r=>({input_ids:r.input_ids,target_mask:r.target_mask}));
    const tokens=rows.reduce((n,row)=>n+row.target_mask.slice(1).filter(Boolean).length,0);
    if(rows.length!==count||!tokens||tokens!==manifest.tokens_by_split?.[split]?.supervised)
      fail('TOKEN_MISMATCH','requested split differs from its registered manifest');
    const rowsRaw=Buffer.from(canonicalJSON({split,rows}));
    if(rowsRaw.length>MAX_VALIDATION_BYTES||manifestRaw.length>MAX_VALIDATION_BYTES)fail('TOO_LARGE','evaluation exceeds the transfer limit');
    const rows_sha256=sha256(rowsRaw),checkpoint_sha256=expert?.checkpoint.hash??null;
    const artifacts=[];
    if(operation==='evaluate'){
      const index=(bytes,kind,digest)=>{
        if(!store)return {kind,bytes:bytes.length,sha256:digest};
        registry.cas.put(bytes);
        return {kind,...indexStoredFile(registry.cas.file(digest),{maxBytes:MAX_VALIDATION_BYTES})};
      };
      artifacts.push(index(rowsRaw,split,rows_sha256),index(manifestRaw,'manifest',dataset.manifest_hash));
      if(expert){
        const layout=registry.weightLayout(checkpoint_sha256)??indexStoredFile(registry.weightFile(checkpoint_sha256));
        if(layout.sha256!==checkpoint_sha256)fail('HASH_MISMATCH','stored checkpoint failed SHA-256 validation');
        artifacts.push({kind:'checkpoint',...layout});
      }
    }
    const f={operation,device_id,backend,model_variant,model_sha256,source_revision,source_repo:source.source_repo,
      quantization:backend==='mlx'?'mlx-affine-4bit-g64':'cuda-nf4',model_provenance:{model_sha256,source_revision,
        official_source_verified:true,official_model_sha256:official.files_digest,source_repo:source.source_repo,
        conversion:backend==='mlx'?'local_attestation':'runtime_quantization',
        attestation_sha256:attestation?.conversion.manifest_sha256??null},evaluation_mode,dataset_id,expert_id:expert?.id??null,
      expert_version:expert?.version??null,dataset_manifest_sha256:dataset.manifest_hash,checkpoint_sha256,
      ...(split==='validation'?{validation_sha256:rows_sha256}:{}),...(runtime?{split,rows_sha256,runtime_evidence:runtime}:{}),
      expected_rows:rows.length,expected_supervised_tokens:tokens,context:manifest.max_length,adapter_schema:expert?candidateSpec(expert):null,
      footprint:{model_bytes,width,intermediate,vocab,adapter_bytes:expert?.bytes??0},artifacts};
    if(f.backend==='cuda'&&device.capabilities.evaluation_hardware)f.evaluation_hardware=device.capabilities.evaluation_hardware;
    return {...f,memory_profile:evaluationProfile(f,device.capabilities.runtime)};
  }

  return {inputs,preview(input){const f=makeConfig(input);return {admission:queue.preview(f),contract:f};},
    start:input=>queue.start(makeConfig(input,{store:true}))};
}
