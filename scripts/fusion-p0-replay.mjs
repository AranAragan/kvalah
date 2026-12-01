// Reproduce the pinned Language Expert experiment in a separate output directory.
import fs from 'node:fs';
import path from 'node:path';
import {execFile} from 'node:child_process';
import {promisify} from 'node:util';
import {DatabaseSync} from 'node:sqlite';
import {setTimeout as delay} from 'node:timers/promises';
import {decode,encode} from '../compute/protocol/safetensors.mjs';
import {sha256} from '../compute/protocol/hash.mjs';
import {hashFile} from '../compute/fusion/stream.mjs';
import {validateTensors} from '../compute/fusion/registry.mjs';
import {memorySample,startNvidia,startWindowsGameSensor} from '../compute/governor/sensors.mjs';
import {createGovernor} from '../compute/governor/governor.mjs';
import {unifiedBudgetFromSensors} from '../compute/fusion/unified-memory.mjs';
import {startSidecar} from '../compute/worker/sidecar.mjs';

const BASE='fca8e8a495d7f20bf5eb9e390b4168beb4e1ca25cc683bded51a8378334359f4';
const VERSIONS=[BASE,'6031ff3ea47270013f0ff5c9c180a7e35a395d222816cfd74bc54808d9d8de41',
  '7c7188240c851bf9be335d7f972bb710f276f36526594eb582a7bf6670203263'];
const CASES={'PARITY-01':{backend:'cuda',gpu:'2070',lr:.001},'PARITY-02':{backend:'cuda',gpu:'5070',lr:.001},
  'PARITY-03':{backend:'mlx',lr:.001},'PARITY-04':{backend:'mlx',lr:.0001},'PARITY-05':{backend:'mlx',lr:.00001}};
const read=file=>JSON.parse(fs.readFileSync(file,'utf8').replace(/^\uFEFF/,''));
const write=(file,value)=>fs.writeFileSync(file,JSON.stringify(value,null,2)+'\n',{flag:'wx'});
const assert=(ok,message)=>{if(!ok)throw Error(message);};
const blob=(root,hash)=>path.join(root,'artifacts',hash.slice(0,2),hash);
const validDigest=hash=>typeof hash==='string'&&/^[a-f0-9]{64}$/.test(hash);

function exportBundle(state,out){
  const root=path.join(state,'fusion'),db=new DatabaseSync(path.join(root,'fusion.sqlite'),{readOnly:true});
  try{
    db.exec('BEGIN');
    const source=db.prepare('SELECT expert,version FROM checkpoints WHERE hash=? AND version=2').get(BASE);
    assert(source,'historical Language Expert v2 is missing');
    const spec=JSON.parse(db.prepare('SELECT spec FROM experts WHERE id=?').get(source.expert).spec);
    const history=db.prepare('SELECT version,hash,frozen,parent FROM checkpoints WHERE expert=? AND version BETWEEN 2 AND 5 ORDER BY version').all(source.expert);
    assert(history.length===4&&history.every(row=>row.frozen===history[0].frozen),'historical Fusion lineage changed');
    assert(history[0].hash===BASE&&history.slice(1).every(row=>row.parent===BASE)&&history[1].hash===VERSIONS[1]&&
      history[2].hash===VERSIONS[1]&&history[3].hash===VERSIONS[2],'historical checkpoint hashes differ');
    const attempts=db.prepare(`SELECT r.id,r.config,l.manifest FROM runs r JOIN leases l ON l.run=r.id
      WHERE r.expert=? AND r.checkpoint IN (?,?) AND l.state='committed' ORDER BY r.rowid`).all(source.expert,VERSIONS[1],VERSIONS[2])
      .filter(item=>JSON.parse(item.manifest).manifest.parent===BASE);
    assert(attempts.length>=3,'historical comparison attempts from v2 are missing');
    const config=JSON.parse(attempts[0].config),assignment=JSON.parse(attempts[0].manifest).manifest;
    const train=assignment.artifacts.find(x=>x.kind==='train')?.sha256,validation=config.validation;
    assert(validDigest(train)&&validDigest(validation),'missing pinned data artifacts');
    for(const attempt of attempts){
      const task=JSON.parse(attempt.manifest).manifest,cfg=JSON.parse(attempt.config);
      assert(task.parent===BASE&&task.expected_tokens===425&&task.max_length===256&&task.artifacts.some(x=>x.kind==='train'&&x.sha256===train)&&
        cfg.validation===validation&&cfg.position?.epoch===0&&cfg.position?.index===4&&task.training.local_steps===4&&
        task.training.optimizer==='adamw'&&task.training.lr===.001&&task.training.grad_accum===1&&task.training.clip===1,'comparison inputs differ');
    }
    fs.mkdirSync(out,{mode:0o700});
    for(const [hash,name] of [[train,'train.json'],[validation,'validation.json'],...VERSIONS.map(hash=>[hash,hash+'.safetensors'])]){
      const input=blob(root,hash),destination=path.join(out,name);
      assert(hashFile(input)===hash,'artifact hash mismatch: '+name);
      fs.copyFileSync(input,destination,fs.constants.COPYFILE_EXCL);
    }
    const trainCount=read(path.join(out,'train.json')).rows.reduce((sum,r)=>sum+r.target_mask.slice(1).filter(Boolean).length,0);
    const valCount=read(path.join(out,'validation.json')).rows.reduce((sum,r)=>sum+r.target_mask.slice(1).filter(Boolean).length,0);
    assert(trainCount===425&&valCount===46231,'pinned supervised token counts differ');
    write(path.join(out,'manifest.json'),{source,history,expert:spec,train,validation,train_tokens:trainCount,validation_tokens:valCount,
      position:{epoch:0,index:4},max_length:256,training:assignment.training,variants:[{backend:config.backend,digest:config.modelDigest},...(config.modelVariants??[])]});
    return {directory:out,parent:BASE,train,validation,train_tokens:trainCount,validation_tokens:valCount};
  }finally{db.close();}
}

const exec=promisify(execFile);
async function readAcPower(){
  try{
    if(process.platform==='win32'){
      const {stdout}=await exec('powershell.exe',['-NoProfile','-NonInteractive','-Command',
        'Add-Type -AssemblyName System.Windows.Forms; [Windows.Forms.SystemInformation]::PowerStatus.PowerLineStatus'],{timeout:3000,windowsHide:true});
      return {'Online':false,'Offline':true}[stdout.trim()]??null;
    }
    if(process.platform==='darwin'){
      const {stdout}=await exec('/usr/bin/pmset',['-g','batt'],{timeout:1000});
      const source=/Now drawing from '([^']+)'/.exec(stdout)?.[1];
      return source==='AC Power'?false:source==='Battery Power'?true:null;
    }
  }catch{return null;}
  return null;
}

function requireIdleQueue(state){
  for(const [file,table,column,statuses] of [['coordinator/db/coordinator.sqlite','experiments','state',['RUNNING','AGGREGATING','STOPPING']],
    ['fusion/fusion.sqlite','runs','status',['RUNNING','AGGREGATING','EVALUATING']]]){
    const p=path.join(state,file);
    if(!fs.existsSync(p))continue;
    const db=new DatabaseSync(p,{readOnly:true});
    try{assert(!db.prepare(`SELECT 1 FROM ${table} WHERE ${column} IN (${statuses.map(()=>'?').join(',')}) LIMIT 1`).get(...statuses),
      'A Compute experiment is active on the local Coordinator');}finally{db.close();}
  }
}

async function runBundle(state,bundle,out,caseId,additional=[]){
  const cfg=read(path.join(bundle,'manifest.json')),st=read(path.join(state,'state.json'));
  const evaluationOnly=caseId==='CROSS-EVAL';
  const selected=evaluationOnly?{backend:st.runtime?.backend,gpu:st.runtime?.backend==='cuda'||undefined}:CASES[caseId];
  assert(selected&&selected.backend===st.runtime?.backend&&st.runtime.probe?.backend_ok,'case needs the verified local backend');
  assert(st.model?.architecture_ok&&cfg.variants.some(v=>v.backend===selected.backend&&v.digest===st.model.files_digest),'pinned model variant is unavailable');
  if(typeof selected.gpu==='string')assert(st.runtime.probe.gpu?.includes(selected.gpu),'selected comparison requires RTX '+selected.gpu);
  for(const [hash,name] of [[cfg.train,'train.json'],[cfg.validation,'validation.json'],...VERSIONS.map(h=>[h,h+'.safetensors'])])
    assert(validDigest(hash)&&hashFile(path.join(bundle,name))===hash,'replay input changed: '+name);
  assert(!evaluationOnly||additional.length>0,'cross-evaluation needs at least one checkpoint file');
  const external=new Map(additional.map(file=>{
    const hash=hashFile(file);
    validateTensors(fs.readFileSync(file),cfg.expert.tensors);
    return [hash,path.resolve(file)];
  }));
  requireIdleQueue(state);
  fs.mkdirSync(out,{mode:0o700});
  const budgetDir=path.join(out,'governor');fs.mkdirSync(budgetDir);
  const budgetFile=path.join(state,'governor','budget.json');
  if(fs.existsSync(budgetFile))fs.copyFileSync(budgetFile,path.join(budgetDir,'budget.json'));
  const gov=createGovernor({stateDir:budgetDir,policy:st.policy});gov.setEnabled(true);gov.setManualPause(st.manual_pause===true);
  const log=path.join(out,'events.jsonl');
  const emit=e=>fs.appendFileSync(log,JSON.stringify({at:new Date().toISOString(),...e})+'\n');
  let sensorsPending;
  const sample=()=>sensorsPending??=Promise.all([memorySample(),readAcPower()]).then(([mem,on_battery])=>gov.setSensors({...mem,on_battery}))
    .finally(()=>{sensorsPending=null;});
  const stops=[startNvidia(gpu=>gov.setSensors({gpu})),startWindowsGameSensor(g=>gov.setSensors(g))];
  const timer=setInterval(()=>{void sample().catch(error=>emit({type:'sensor_error',code:error.code??'ERROR'}));},2000);
  let sc,watchdog,last=0,pause=0,phase=null,live=true,blocked=null;
  try{
    await sample();
    for(let i=0;selected.gpu&&!gov.sensors.gpu&&i<12;i++)await delay(250);
    const permit=()=>{
      const verdict=gov.decide({phase:'preflight'}),s=gov.sensors;
      if(!verdict.run)return verdict.reason;
      if(selected.gpu&&(!Number.isFinite(s.gpu?.temperature_c)||!s.gpu.memory_total_bytes))return 'sensor_unavailable_gpu';
      if(!selected.gpu){
        const budget=unifiedBudgetFromSensors(s,st.policy);
        if(!budget||budget.pressure!=='normal'||s.ram_available_bytes<budget.reserve_bytes)return 'unified_memory';
        if(!last&&budget.budget_bytes<st.model.total_bytes)return 'BLOCKED_INSUFFICIENT_UNIFIED_MEMORY';
      }
      return null;
    };
    const before=permit();assert(!before,'Governor blocked the replay: '+before);
    const shared={backend:selected.backend,model_files_digest:st.model.files_digest,max_length:cfg.max_length,expert:{key:cfg.expert.key,
      kind:cfg.expert.kind,layers:cfg.expert.layers,rank:cfg.expert.rank,alpha:cfg.expert.alpha}};
    const createSidecar=()=>startSidecar({python:st.runtime.python,threads:gov.cpuThreads(gov.sensors.logical_cpus),onLog:line=>emit({type:'sidecar_log',line}),
      onEvent:event=>{
        emit({...event,phase});
        if(event.type==='permit_request')void (async()=>{
          const end=performance.now();
          if(last){gov.account({wallMs:end-last,gpuMs:end-last});pause=gov.afterStep(end-last,{startedMono:last,endedMono:end});}
          if(pause>0&&Number.isFinite(pause))await delay(pause);
          if(!live||!sc.running)return;
          blocked=permit();last=performance.now();
          if(blocked)emit({type:'admission_blocked',phase,reason:blocked,ram_available_bytes:gov.sensors.ram_available_bytes??null,
            gpu_available_bytes:gov.sensors.gpu?.memory_free_bytes??null,pressure:gov.sensors.memory_pressure??null});
          sc.send({cmd:blocked?'stop':'permit',id:event.id,reason:blocked});
        })().catch(()=>sc.kill());
      }});
    watchdog=setInterval(()=>{
      try{requireIdleQueue(state);}catch{blocked='competing_compute_experiment';live=false;sc.kill();return;}
      if(gov.sensors.memory_pressure==='critical'){blocked='memory_pressure';live=false;sc.kill();}
    },2000);
    let training=null;
    const device=st.runtime.probe.gpu??st.runtime.probe.machine;
    if(!evaluationOnly){
      phase='train';sc=createSidecar();
      const weights=path.join(bundle,BASE+'.safetensors'),update=path.join(out,'update.safetensors');
      const started=performance.now();
      const trained=await sc.call('fusion_train',{...shared,retain_model:true,checkpoint_sha256:BASE,rows_sha256:cfg.train,
        training:{...cfg.training,lr:selected.lr},expected_supervised_tokens:cfg.train_tokens,
        paths:{model_dir:st.model.model_dir,rows:path.join(bundle,'train.json'),checkpoint:weights,result:update}}).promise;
      const train_ms=performance.now()-started;
      assert(trained.frozen_unchanged&&trained.supervised_tokens===cfg.train_tokens&&trained.steps===4&&trained.sha256===hashFile(update),'replay training contract failed');
      const parent=decode(fs.readFileSync(weights)).tensors,delta=decode(fs.readFileSync(update)).tensors;
      validateTensors(fs.readFileSync(update),cfg.expert.tensors.filter(t=>t.trainable));
      const bytes=encode({...parent,...delta});
      const candidate=sha256(bytes),file=path.join(out,candidate+'.safetensors');
      const candidateTensors=validateTensors(bytes,cfg.expert.tensors);
      const frozenNames=cfg.expert.tensors.filter(t=>!t.trainable).map(t=>t.name);
      const frozenPart=tensors=>encode(Object.fromEntries(frozenNames.map(name=>[name,tensors[name]])));
      assert(frozenPart(candidateTensors).equals(frozenPart(parent)),'candidate Frozen A differs from the parent');
      fs.writeFileSync(file,bytes,{flag:'wx'});
      external.set(candidate,file);
      training={case:caseId,device,backend:selected.backend,model_sha256:st.model.files_digest,candidate_sha256:candidate,parent_sha256:BASE,
        train_sha256:cfg.train,validation_sha256:cfg.validation,position:cfg.position,optimizer_state:'reset_per_job',
        training:{...cfg.training,lr:selected.lr},train_tokens:trained.supervised_tokens,training_steps:trained.steps,
        frozen_unchanged:trained.frozen_unchanged,train_ms,peak_bytes:trained.peak_reserved_bytes??trained.mlx_peak_bytes??null};
      write(path.join(out,'training.json'),training);
      await sc.stop(10000);sc=null;
    }
    const evaluations=[];
    phase='validation';
    const checkpoints=evaluationOnly?external:new Map([...VERSIONS.map(h=>[h,path.join(bundle,h+'.safetensors')]),...external]);
    for(const [digest,checkpoint] of checkpoints){
      last=0;pause=0;sc=createSidecar();
      const at=performance.now();
      const result=await sc.call('fusion_evaluate',{...shared,retain_model:false,checkpoint_sha256:digest,rows_sha256:cfg.validation,
        paths:{model_dir:st.model.model_dir,rows:path.join(bundle,'validation.json'),checkpoint}}).promise;
      assert(result.candidate.tokens===cfg.validation_tokens&&result.control.tokens===cfg.validation_tokens,'Validation token budget changed');
      const e={checkpoint_sha256:digest,tokens:result.candidate.tokens,nll:result.candidate.nll_sum/result.candidate.tokens,
        control_nll:result.control.nll_sum/result.control.tokens,accuracy:result.candidate.correct/result.candidate.tokens,elapsed_ms:performance.now()-at};
      evaluations.push(e);emit({type:'evaluation',...e});
      await sc.stop(10000);sc=null;
    }
    const report={case:caseId,device,backend:selected.backend,model_sha256:st.model.files_digest,validation_sha256:cfg.validation,...training,evaluations};
    write(path.join(out,'report.json'),report);return report;
  }catch(error){
    write(path.join(out,'blocked.json'),{case:caseId,error:error.code??null,reason:blocked??error.message});
    throw error;
  }finally{
    live=false;clearInterval(timer);clearInterval(watchdog);for(const stop of stops)stop();
    if(sc)await sc.stop(10000).catch(()=>sc.kill());
    gov.save();
  }
}

const [command,stateDir,bundleDir,outDir,caseId,...files]=process.argv.slice(2);
assert(stateDir&&bundleDir&&['export','run','evaluate'].includes(command)&&
  (command==='export'||outDir&&caseId),'usage: fusion-p0-replay.mjs export <compute-state> <bundle> | run <compute-state> <bundle> <out> <case> | evaluate <compute-state> <bundle> <out> <checkpoint>...');
const state=path.resolve(stateDir),bundle=path.resolve(bundleDir);
const result=command==='export'?exportBundle(state,bundle):await runBundle(state,bundle,path.resolve(outDir),
  command==='evaluate'?'CROSS-EVAL':caseId,command==='evaluate'?[caseId,...files]:files);
console.log(JSON.stringify(result,null,2));
