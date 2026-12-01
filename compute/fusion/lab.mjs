import path from 'node:path';
import {openFusion,validateBase,normalizeExpert,compositionStats} from './registry.mjs';
import {fail} from '../protocol/errors.mjs';
import {buildExpert} from './builder.mjs';

export function estimateComposition({base,experts=[],loop={},top_k=1,context=256,kv_width=null}){
  base=validateBase(base);
  if(!loop||typeof loop!=='object'||Array.isArray(loop))fail('INVALID_SCHEMA','invalid Loop estimate');
  const {start=0,end=0,passes=1}=loop,repeated={start,end,passes};
  if(!Array.isArray(experts)||experts.length>4096||experts.some(e=>!e||typeof e!=='object'||Array.isArray(e))||
    ![1,2,4].includes(top_k)||!Number.isInteger(context)||context<1||context>1048576||
    ![1,2,3,4].includes(repeated.passes)||![repeated.start,repeated.end].every(Number.isInteger)||repeated.start<0||repeated.end>base.layers||
    repeated.end<repeated.start||(repeated.passes>1&&repeated.end===repeated.start)||
    (kv_width!==null&&(!Number.isInteger(kv_width)||kv_width<1||kv_width>base.width*8)))fail('INVALID_SCHEMA','invalid architecture estimate');
  // Planning can represent full FFN shapes above the current transport cap without allocating tensors.
  const specs=experts.map((e,id)=>{
    if(e.kind!=='ffn')return {...normalizeExpert({...e,base}),id};
    if(!Number.isInteger(e.intermediate)||e.intermediate<1||e.intermediate>131072||!Array.isArray(e.layers)||!e.layers.length||
      !e.layers.every(i=>Number.isInteger(i)&&i>=0&&i<base.layers))fail('INVALID_SCHEMA','invalid FFN estimate');
    const {training_mode:mode=e.training??'full'}=e;
    if(!['full','down'].includes(mode)||e.training===null)fail('INVALID_SCHEMA','invalid FFN training mode');
    const width=base.width,inner=e.intermediate;
    const tensors=[...new Set(e.layers)].flatMap(i=>[
      {name:`layers.${i}.gate`,shape:[inner,width],trainable:mode==='full'},
      {name:`layers.${i}.up`,shape:[inner,width],trainable:mode==='full'},
      {name:`layers.${i}.down`,shape:[width,inner],trainable:true}
    ]);
    return {id,tensors};
  });
  const counts=compositionStats(base,specs,repeated,top_k);
  return {...counts,classification:'ESTIMATED',fp16_checkpoint_bytes:2*counts.parameters,
    gradient_bytes:counts.fp32_trainable_bytes,hidden_state_bytes:2*base.width*context,
    fp16_kv_bytes:kv_width===null?null:4*kv_width*context*counts.logical_layers};
}

export function createFusionLab(root,{inputs=()=>({model:null,datasets:[]})}={}){
  let registry;
  const open=()=>registry??=openFusion(path.resolve(root));
  function state(){
    const r=open();
    return {experts:r.list().map(e=>{
      const accepted=r.trainingBase(e.id);
      return {...e,accepted_version:accepted.checkpoint?.assessment?.passed?accepted.version:null};
    }),models:r.compositions(),active:r.active()?.hash??null,public_key:r.publicKey};
  }
  return {
    close:()=>registry?.close(),
    publishedModels:()=>open().compositions().filter(m=>m.status==='PUBLISHED').map(m=>({
      name:'fusion:'+m.hash,label:'Expert Fusion · '+m.hash.slice(0,12),fusion:true
    })),
    async handle(method,route,input){
      if(method==='GET'&&route==='state')return {...state(),builder:await inputs(),research_capabilities:[
        {id:'bounded-ffn',version:1,mode:'cpu_reference',available_for_training:false},
        {id:'engram',version:1,mode:'cpu_reference',available_for_training:false},
        {id:'mhc',version:1,mode:'cpu_reference',available_for_training:false}
      ]};
      if(method!=='POST')fail('NOT_FOUND','unknown Fusion operation');
      if(route==='estimate'||route==='expert/create'){
        const {model,datasets}=await inputs();
        if(!model||model.id!==input.model_id)fail('MODEL_REQUIRED','select the detected model');
        if(route==='expert/create')return open().create(buildExpert(input,model,datasets.find(d=>d.id===input.dataset_id)));
        const {context=Math.min(model.context,256),count=0,training_mode='full'}=input;
        if(!Number.isInteger(count)||count<0||count>4096)fail('INVALID_SCHEMA','invalid number of FFN modules');
        if(!['full','down'].includes(training_mode))fail('INVALID_SCHEMA','invalid FFN training mode');
        if(context>model.context)fail('INVALID_SCHEMA','context exceeds the detected model limit');
        const base={revision:model.source_revision??('local-'+model.id.slice(0,12)),backbone_sha256:model.id,tokenizer_sha256:model.tokenizer_sha256,
          architecture_sha256:model.architecture_sha256,layers:model.layers,width:model.width,parameters:model.parameters};
        return estimateComposition({base,experts:Array.from({length:count},()=>({kind:'ffn',intermediate:input.intermediate,layers:input.layers,training_mode})),
          top_k:input.top_k,loop:input.loop,context,kv_width:model.kv_width});
      }
      if(route==='expert/clone')return open().clone(input.id,input.version,input);
      if(route==='expert/history')return {versions:open().versions(input.id)};
      if(route==='expert/compare')return open().compareVersions(input.id,input.left,input.right);
      if(route==='expert/export'){
        if(typeof input.dir!=='string'||!path.isAbsolute(input.dir))fail('INVALID_SCHEMA','choose a checkpoint export directory');
        const expert=open().get(input.id,input.version);
        if(!expert.checkpoint)fail('NOT_FOUND','choose a stored Fusion checkpoint');
        return open().writeExpertBundle(expert.id,expert.version,path.join(input.dir,`kvalah-${expert.key}-v${expert.version}-${expert.checkpoint.hash.slice(0,12)}`));
      }
      if(route==='expert/archive')return open().change(input.id,input.from,'ARCHIVED');
      if(route==='models/assemble')return open().assemble(input);
      if(route==='models/publish')return open().publish(input.hash);
      if(route==='models/rollback')return open().rollback(input.hash);
      fail('NOT_FOUND','unknown Fusion operation');
    }
  };
}
