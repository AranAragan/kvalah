import {DatabaseSync} from 'node:sqlite';
// Coordinator service: owns the coordinator state machine, the HTTPS server, the periodic tick, the
// trusted evaluator and administrator operations (dataset import, model registration, pairing, reports).
// Used by the desktop compute host and by the headless CLI. Admin methods are only reachable in-process.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
import {randomUUID} from 'node:crypto';
import {createCoordinator} from './coordinator.mjs';
import {createApi} from './api.mjs';
import {coordinatorCertificate} from './tls.mjs';
import {pairingString} from '../worker/client.mjs';
import {startSidecar as defaultSidecar} from '../worker/sidecar.mjs';
import {parseJSONL,buildDataset} from '../datasets/engine.mjs';
import {getProfile} from '../protocol/schema.mjs';
import {fail,ComputeError} from '../protocol/errors.mjs';
import {canonicalJSON,hashJSON,sha256} from '../protocol/hash.mjs';
import {exportReport} from '../report.mjs';
import {PINNED,verifyAgainstHub} from '../registry.mjs';
import {researchProvenance,verifyLocalConversion} from '../mlx-conversion.mjs';
import {MAX_FILE_EXPERT_BYTES,normalizeExpert,openFusion,verifyEnvelope} from '../fusion/registry.mjs';
import {createGrantStore} from '../fusion/provision.mjs';
import {createFusionQueue} from '../fusion/queue.mjs';
import {createRenewJournal} from '../fusion/renew-diagnostics.mjs';
import {assertLoadedRuntime,checkedRuntimeProbe} from '../fusion/runtime-evidence.mjs';
import {createEvaluationQueue} from '../fusion/evaluation-queue.mjs';
import {createEvaluationService} from '../fusion/evaluation-service.mjs';
import {createDiskUploads} from '../fusion/upload.mjs';
import {detectBase,selectExpertConfiguration} from '../fusion/builder.mjs';
import {fusionEligibility} from '../fusion/eligibility.mjs';
import {compositionJobs} from '../fusion/composition-jobs.mjs';
import {registeredStoragePeer,storageSources} from '../fusion/storage-peer.mjs';
export const DEFAULT_PORT=8765;
export const FIXTURE=fileURLToPath(new URL('../fixtures/smoke-sft-v1.jsonl',import.meta.url));
const isPrivateV4=ip=>/^(10\.|192\.168\.|172\.(1[6-9]|2\d|3[01])\.|127\.|169\.254\.)/.test(ip);
export function lanAddresses(){
  const out=[];
  for(const [name,list] of Object.entries(os.networkInterfaces()))for(const a of list||[])if(a.family==='IPv4'&&!a.internal)out.push({interface:name,address:a.address,private:isPrivateV4(a.address)});
  return out;
}
export function createCoordinatorService({dir,startSidecar=defaultSidecar,evaluator=()=>null,canRunHeavy=()=>({run:true}),log=()=>{},now=Date.now,tickMs=1000,
  fusionQuotaBytes=12*1024**3,verifiedCalibration}){
  fs.mkdirSync(dir,{recursive:true});
  let server=null,timer=null,bind=null,cert=null,evalBusy=false,closed=false,fusionRegistry=null,fusionQueue=null,fusionJobs=null,fusionUploads=null,fusionEvalBusy=false,fusionRetryAt=0;
  let compositionTask=null,compositionRetryAt=0;
  let evaluationQueue=null,evaluationService=null;
  const fusionDir=path.join(dir,'..','fusion');
  function claimFusion(dev,body){
    if(!fs.existsSync(path.join(fusionDir,'production-work'))||evaluationQueue?.active(dev))return {task:null};
    const result=managed().claim(dev,body);
    if(!result.task||body.storage_downloads!==true)return result;
    try{
      const catalog=path.join(fusionDir,'storage-peers.json');
      if(!fs.existsSync(catalog)||fs.statSync(catalog).size>128*1024)return result;
      const peers=JSON.parse(fs.readFileSync(catalog,'utf8'));
      if(!Array.isArray(peers)||peers.length>32)return result;
      const trusted=peers.map(registeredStoragePeer),task=result.task.manifest;
      return {...result,storage:storageSources(fusionRegistry,trusted,{device:dev,publicKey:coord.authDevice(dev).public_key,
        task,artifact:task.artifacts.find(a=>a.kind==='expert'),at:now()})};
    }catch(error){
      log('Fusion storage catalog unavailable: '+(error.code??'INVALID_SCHEMA'));
      return result;
    }
  }
  function managed(){
    if(fusionQueue)return fusionQueue;
    fusionRegistry??=openFusion(fusionDir);
    fusionQueue=createFusionQueue(fusionRegistry,{now,devices:()=>coord.listDevices(),authDevice:coord.authDevice,verifiedCalibration,readTrain:(id,digest,offset,count)=>{
      const m=coord.datasetManifest(id);
      if(hashJSON(m)!==digest||!m.group_audit)fail('DATASET_INVALID','pinned Fusion Train manifest has changed');
      return readDatasetSplit(m,'train',offset,count);
    }});
    fusionJobs=compositionJobs(fusionRegistry,now);
    return fusionQueue;
  }
  function remoteEvaluation(){
    if(evaluationQueue)return evaluationQueue;
    fusionRegistry??=openFusion(fusionDir);
    const fusionHasLeases=()=>!!fusionRegistry.db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='leases'").get();
    evaluationQueue=createEvaluationQueue(fusionRegistry,{now,devices:()=>coord.listDevices(),authDevice:coord.authDevice,trainingBusy:device=>
      (fusionHasLeases()&&!!fusionRegistry.db.prepare("SELECT 1 FROM leases WHERE device=? AND state='leased' AND expiry>?").get(device,now()))||
      !!coord.db.prepare("SELECT 1 FROM tasks WHERE device_id=? AND state='leased' AND lease_expires_at>?").get(device,now())});
    evaluationService=createEvaluationService({coord,registry:fusionRegistry,queue:evaluationQueue,readDatasetSplit,localEvaluator:evaluator,requireRuntime:true});
    return evaluationQueue;
  }
  function workUploads(){
    return fusionUploads??=createDiskUploads(path.join(fusionDir,'uploads'),{quotaBytes:fusionQuotaBytes,maxArtifact:MAX_FILE_EXPERT_BYTES+1024**2,
      now,authorize:(...args)=>managed().limits(...args),seal:(...args)=>managed().result(...args)});
  }
  const work=path.join(dir,'work');fs.mkdirSync(work,{recursive:true});
  async function withSidecar(rt,fn,{heavy=false,allowed=()=>true,signal,onEvent=()=>{}}={}){
    if(!rt?.python)fail('RUNTIME_REQUIRED','configure a Python compute runtime on this coordinator first');
    const sc=startSidecar({python:rt.python,threads:rt.threads??Math.max(1,Math.floor((os.availableParallelism?.()||2)/4)),extraEnv:rt.extraEnv,onLog:l=>log('[sidecar] '+l),
      onEvent:event=>{
        if(event.type!=='permit_request'){onEvent(event);return;}
        const g=heavy?canRunHeavy():{run:true};
        const active=allowed()&&!closed;
        sc.send({cmd:g.run&&active?'permit':'stop',id:event.id,reason:active?g.reason:'operation stopped'});
      }});
    const abort=()=>{void sc.stop(2000).catch(()=>sc.kill());};
    signal?.addEventListener('abort',abort,{once:true});
    try{
      if(signal?.aborted)fail('STOPPED','composition operation stopped');
      return await fn(sc);
    }finally{signal?.removeEventListener('abort',abort);await sc.stop(10000).catch(()=>sc.kill());}
  }
  // Trusted evaluation on the coordinator's own runtime (spec §7.2). Waits for the governor (never competes
  // with the local AI or a game), and is NOT RUN when no runtime/model is configured.
  async function evaluate({experiment,checkpoint,modelSnapshot,split='validation'}){
    if(split!=='validation'&&split!=='test')fail('INVALID_SCHEMA','unsupported evaluation split');
    const rt=evaluator();
    if(!rt?.python||(!rt.model_dir&&rt.backend!=='mock'))return {status:'NOT RUN',reason:'no trusted evaluator runtime/model configured'};
    const p=getProfile(experiment.profile_id);
    const variant=modelSnapshot?.find(v=>v.variant_id===rt.variant_id);
    if(!p.test_only&&(!variant?.files_digest||variant.files_digest!==rt.files_digest))return {status:'NOT RUN',reason:'trusted evaluator model does not match the experiment snapshot'};
    for(let waited=0;evalBusy&&!closed&&waited<30;waited++)await new Promise(r=>setTimeout(r,1000));
    if(closed||evalBusy||fusionEvalBusy)return {status:'NOT RUN',reason:'evaluator is unavailable'};
    const decision=canRunHeavy();
    if(!decision.run)return {status:'NOT RUN',reason:'governor paused evaluation: '+decision.reason};
    evalBusy=true;
    try{
      const m=coord.datasetManifest(experiment.dataset_id);
      const rows=[];for(const s of m.shards[split]||[])rows.push(...JSON.parse(coord.cas.get(s.sha256).toString('utf8')).rows);
      if(!rows.length)return {status:'NOT RUN',reason:'dataset has no '+split+' rows'};
      const d=fs.mkdtempSync(path.join(work,'eval-'));
      try{
        fs.writeFileSync(path.join(d,'adapter.safetensors'),checkpoint);fs.writeFileSync(path.join(d,'rows.json'),JSON.stringify({rows}));
        const t0=now();
        const r=await withSidecar(rt,sc=>sc.call('evaluate',{adapter_path:path.join(d,'adapter.safetensors'),rows_path:path.join(d,'rows.json'),model_dir:rt.model_dir||'',backend:rt.backend,
          model_files_digest:variant?.files_digest,task:{layers:p.layers,targets:p.targets,rank:p.rank,alpha:p.alpha,profile:p.id,max_length:experiment.max_length}}).promise,{heavy:true});
        return {...r,status:'DONE',split,backend:rt.backend,variant_id:rt.variant_id||null,provenance:variant?.provenance||null,eval_ms:now()-t0};
      }finally{fs.rmSync(d,{recursive:true,force:true});}
    }finally{evalBusy=false;}
  }
  const coord=createCoordinator({dir,now,evaluate,log});
  async function runFusionEvaluation(){
    if(!fusionQueue||fusionEvalBusy||evalBusy||closed||now()<fusionRetryAt||!canRunHeavy().run)return;
    const item=fusionQueue.nextEvaluation(),rt=evaluator();
    if(!item||!rt?.python||rt.files_digest!==item.config.modelDigest)return;
    fusionEvalBusy=true;
    let d;
    try{
      d=fs.mkdtempSync(path.join(work,'fusion-eval-'));
      const ck=path.join(d,'candidate.safetensors'),rows=path.join(d,'validation.json'),e=item.expert;
      fs.copyFileSync(fusionRegistry.weightFile(item.checkpoint),ck);fs.writeFileSync(rows,fusionRegistry.cas.get(item.config.validation));
      const spec={key:e.key,kind:e.kind,layers:e.layers,rank:e.rank,alpha:e.alpha,
        intermediate:e.tensors.find(t=>t.name.endsWith('.gate.weight'))?.shape[0]??null,
        training_mode:e.tensors.find(t=>t.name.endsWith('.gate.weight'))?.trainable===false?'down':'full'};
      const result=await withSidecar(rt,sc=>sc.call('fusion_evaluate',{backend:rt.backend,model_files_digest:rt.files_digest,expert:spec,
        checkpoint_sha256:item.checkpoint,rows_sha256:item.config.validation,max_length:item.config.maxLength,
        paths:{model_dir:rt.model_dir,rows,checkpoint:ck}}).promise,{heavy:true,allowed:()=>Boolean(server)&&fusionQueue.evaluating(item.id,item.evaluation)});
      if(!closed&&fusionQueue.evaluating(item.id,item.evaluation)){
        const completed=fusionQueue.finishEvaluation(item.id,result,item.evaluation);
        if(completed.status==='VALIDATED')queueExpertExpansion(fusionRegistry.get(e.id));
      }
    }catch(e){
      fusionRetryAt=now()+15000;
      if(!closed&&server&&e.code!=='STOPPED'&&fusionQueue.evaluating(item.id,item.evaluation))fusionQueue.failEvaluation(item.id,item.evaluation,e.code);
      log('Fusion evaluation: '+e.message);
    }
    finally{
      try{if(d)fs.rmSync(d,{recursive:true,force:true});}finally{fusionEvalBusy=false;}
    }
  }
  async function start({bindIp,port=DEFAULT_PORT,allowPublic=false}){
    if(server)return info();
    const addrs=lanAddresses().map(a=>a.address).concat(['127.0.0.1']);
    if(!addrs.includes(bindIp))fail('INVALID_SCHEMA','choose one of this computer\'s addresses: '+addrs.join(', '));
    if(!isPrivateV4(bindIp)&&!allowPublic)fail('FORBIDDEN_SCOPE','the coordinator binds to private LAN addresses only');
    cert=coordinatorCertificate(path.join(dir,'tls'),[...new Set([bindIp,'127.0.0.1'])]);
    const grantMarker=path.join(fusionDir,'serve-grants');
    let fusion=null;
    // Artifact serving is separately enabled by the local administrator and private-LAN only.
    if(isPrivateV4(bindIp)&&fs.existsSync(grantMarker)){
      fusionRegistry??=openFusion(fusionDir);
      const grants=createGrantStore(fusionRegistry,path.join(fusionDir,'grants'));
      const check=()=>{if(!fs.existsSync(grantMarker))fail('FORBIDDEN_SCOPE','Fusion grants are disabled');};
      fusion={manifest(dev){check();return grants.manifest(dev);},chunk(dev,id,hash){check();return grants.chunk(dev,id,hash);},
        result(dev,id,hash,tokens,bytes){check();return grants.result(dev,id,hash,tokens,bytes);}};
    }
    const fusionWork=isPrivateV4(bindIp)?{
      claim:claimFusion,
      calibration:(...args)=>managed().registerCalibration(...args),
      renew:(...args)=>managed().renew(...args),chunk:(...args)=>managed().chunk(...args),
      release:(...args)=>managed().release(...args),
      status:(...args)=>managed().resultStatus(...args),
      begin:(...args)=>workUploads().begin(...args),put:(...args)=>workUploads().put(...args),complete:(...args)=>workUploads().complete(...args)
    }:null;
    if(fusionWork&&fs.existsSync(path.join(fusionDir,'production-work')))managed();
    const fusionEvaluation=fusionWork?remoteEvaluation():null;
    function profileBoundaryOther(device){
      const dbPath=path.join(fusionDir,'fusion.sqlite');
      const opened=!fusionRegistry&&fs.existsSync(dbPath)?new DatabaseSync(dbPath,{readOnly:true}):null;
      const database=fusionRegistry?.db??opened;
      const blocked=[];
      try{
        const table=name=>database?.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?").get(name);
        if(table('leases')&&database.prepare("SELECT 1 FROM leases WHERE device=? AND state IN ('leased','accepted') LIMIT 1").get(device))
          blocked.push('fusion_lease');
        if(table('fusion_evaluation_leases_v1')&&database.prepare("SELECT 1 FROM fusion_evaluation_leases_v1 WHERE device=? AND status='LEASED' LIMIT 1").get(device))
          blocked.push('evaluation_lease');
        if(/^[a-zA-Z0-9_-]{1,128}$/.test(device)&&fs.existsSync(path.join(fusionDir,'grants',device+'.json')))
          blocked.push('legacy_fusion_grant');
        return blocked;
      }finally{opened?.close();}
    }
    const srv=createApi(coord,{cert:cert.cert,key:cert.key,now,log,fusion,fusionWork,fusionEvaluation,profileBoundaryOther,
      renewLog:createRenewJournal(path.join(dir,'fusion-renew.jsonl')),connectionLog:createRenewJournal(path.join(dir,'worker-connection.jsonl'))});
    await new Promise((resolve,reject)=>{srv.once('error',reject);srv.listen(port,bindIp,()=>{srv.off('error',reject);resolve();});}).catch(e=>{
      fail('UNAVAILABLE',e.code==='EADDRINUSE'?`port ${port} is already in use on ${bindIp}`:'cannot listen: '+e.message);});
    server=srv;bind={ip:bindIp,port:srv.address().port};
    timer=setInterval(()=>{try{
      coord.tick();
      fusionQueue?.tick();
      fusionEvaluation?.tick();
      void runFusionEvaluation().catch(e=>log('Fusion evaluation: '+e.message));
      if(!compositionTask&&!fusionEvalBusy){
        compositionTask=runCompositionJob().catch(e=>log('Fusion composition: '+e.message)).finally(()=>{compositionTask=null;});
      }
    }catch(e){log('tick error '+e.message);}},tickMs);timer.unref?.();
    coord.db.prepare('insert into audit_log(ts,actor,action,details) values(?,?,?,?)').run(now(),'admin','coordinator.start',JSON.stringify(bind));
    return info();
  }
  async function stop(){
    clearInterval(timer);timer=null;
    if(server){
      const active=server;
      await new Promise(resolve=>{active.close(resolve);active.closeAllConnections();});
      if(server===active)server=null;
    }
    return info();
  }
  const endpoint=()=>bind?`https://${bind.ip}:${bind.port}`:null;
  function info(){return {running:!!server,endpoint:endpoint(),fingerprint:cert?.fingerprint||null,project_id:coord.projectId,addresses:lanAddresses(),bind_ip:bind?.ip||null,port:bind?.port||DEFAULT_PORT};}
  function createPairing(o={}){
    if(!server)fail('UNAVAILABLE','start the coordinator first');
    const p=coord.createPairing(o);
    return {...p,pairing:pairingString({endpoint:endpoint(),fingerprint:cert.fingerprint,code:p.code})};
  }
  async function verifyModel({python,model_dir,backend,extraEnv}){
    return withSidecar({python,extraEnv},sc=>sc.call('verify_model',{model_dir}).promise);
  }
  async function registerModel({profile_id,variant_id,model:verified,provenance_check}){
    const pin=PINNED[profile_id]?.[variant_id]||null;
    const prov=provenance_check?.verified===true&&pin&&provenance_check.repo===pin.source_repo&&provenance_check.revision===pin.source_revision&&variant_id!=='mlx-4bit'?'verified':'unverified';
    return coord.registerVariant({profile_id,variant_id,files_digest:verified?.files_digest||null,provenance:prov,
      manifest:{pinned:pin,architecture:verified?.architecture||null,architecture_fingerprint:verified?.architecture_fingerprint||null,total_bytes:verified?.total_bytes||null,quantization:verified?.quantization||null,provenance_check:provenance_check||null}});
  }
  async function checkProvenance({profile_id,variant_id,model,model_dir}){
    const pin=PINNED[profile_id]?.[variant_id];if(!pin)fail('NOT_FOUND','no pinned source revision for this variant');
    return verifyAgainstHub({repo:pin.source_repo,revision:pin.source_revision,files:model.files,modelDir:model_dir});
  }
  let importingConversion=false;
  async function importMlxConversion(input){
    if(importingConversion)fail('CONFLICT','a local conversion verification is already in progress');
    const checkResources=phase=>{
      if(closed)fail('STOPPED','coordinator stopped');
      const decision=canRunHeavy(phase);
      if(!decision.run)fail('PAUSED','the resource policy paused conversion verification: '+decision.reason);
    };
    importingConversion=true;
    try{
      let proof;
      try{proof=await verifyLocalConversion(input,{now,checkResources});}
      catch(err){if(err instanceof ComputeError)throw err;fail('CONVERSION_INVALID','could not read the local conversion files');}
      checkResources();
      const {profile_id,variant_id,files_digest}=proof;
      const result=coord.registerVariant({profile_id,variant_id,files_digest,conversion:proof,
        manifest:{architecture:proof.conversion.architecture,quantization:proof.conversion.quantization}});
      return {...result,files_digest,source:proof.source.status,conversion:proof.conversion.status};
    }finally{importingConversion=false;}
  }
  // Dataset import: validation → dedup → PII/secret/licence filters → group-aware split → tokenization with
  // the coordinator's pinned tokenizer → mask validation → immutable shards + manifest.
  async function importDataset({file,fixture=false,dataset_id,revision='1',profile_id,max_length=256,seed=1,source,provenance,runtime}){
    const g=canRunHeavy();
    if(!g.run)fail('PAUSED','the resource policy does not allow tokenization now: '+g.reason);
    if(!fixture&&(typeof file!=='string'||!path.isAbsolute(file)||!fs.existsSync(file)))fail('NOT_FOUND','choose an existing JSONL file');
    // Default id: the fixture name, or the file name reduced to the allowed alphabet.
    dataset_id=String(dataset_id||(fixture?'smoke-sft-v1':path.basename(file).replace(/\.jsonl?$/i,'').toLowerCase().replace(/[^a-z0-9._-]+/g,'-').replace(/^[^a-z0-9]+/,'').slice(0,64)||'dataset'));
    const text=fs.readFileSync(fixture?FIXTURE:file,'utf8');
    const {rows,rejected}=parseJSONL(text);
    const p=getProfile(profile_id);
    const rt=runtime||evaluator();
    if(!rt?.python)fail('RUNTIME_REQUIRED','tokenization needs the coordinator Python runtime and the model tokenizer');
    if(!rt.model_dir)fail('MODEL_REQUIRED','choose the local model folder (its tokenizer is used for all rows)');
    const d=fs.mkdtempSync(path.join(work,'tok-'));
    try{
      const pin=PINNED[p.id]?.[rt.variant_id??(rt.backend==='mlx'?'mlx-4bit':'cuda-nf4')];
      const identity=pin&&await verifyModel(rt);
      const encoding=pin?{tokenizer_identity:{version:'kvalah-tokenization/2',revision:pin.source_revision,files_digest:identity.files_digest,
        backend:identity.files.some(f=>f.path==='tekken.json')?'mistral_common':'transformers_fast'}}:{};
      const built=await withSidecar(rt,async sc=>buildDataset({rows,datasetId:dataset_id,revision,profileId:p.id,maxLength:max_length,seed,source:fixture?'Kvalah synthetic smoke fixture (CC0-1.0)':source,provenance:fixture?'bundled synthetic fixture compute/fixtures/smoke-sft-v1.jsonl':provenance,
        tokenizer:async(list,ml)=>{const inp=path.join(d,'in.json'),out=path.join(d,'out.json');fs.writeFileSync(inp,JSON.stringify({rows:list,...encoding}));
          await sc.call('tokenize',{rows_path:inp,out_path:out,model_dir:rt.model_dir,max_length:ml}).promise;const tokens=JSON.parse(fs.readFileSync(out,'utf8'));
          if(pin && tokens.tokenizer_contract?.version!==encoding.tokenizer_identity.version)fail('TOKENIZER_MISMATCH','wrong encoder version');
          return tokens;}}),{heavy:true});
      const reg=coord.registerDataset(built.manifest,built.shards);
      return {id:reg.id,manifest:built.manifest,rejected_lines:rejected,excluded:built.excluded.slice(0,200)};
    }finally{fs.rmSync(d,{recursive:true,force:true});}
  }
  function readDatasetSplit(manifest,split,offset,count){
    const rows=[];
    for(const shard of manifest.shards[split]??[]){
      if(offset>=shard.rows){offset-=shard.rows;continue;}
      const data=JSON.parse(coord.cas.get(shard.sha256,{maxBytes:16*1024**2}).toString('utf8'));
      rows.push(...data.rows.slice(offset,offset+count-rows.length));
      offset=0;
      if(rows.length>=count)break;
    }
    return rows;
  }
  function fusionOptions(input){
    if(!info().running||!isPrivateV4(bind.ip))fail('UNAVAILABLE','start a private Compute coordinator first');
    const rt=evaluator();
    if(!rt?.files_digest||rt.files_digest!==input.model_sha256)fail('MODEL_UNVERIFIED','trusted evaluator model differs from Fusion assignment');
    const datasets=coord.listDatasets(),dataset=datasets.find(d=>d.id===input.dataset_id);
    if(!dataset?.group_audited||!dataset.license)fail('DATASET_REQUIRED','registered audited Train and Validation are required');
    const queue=managed(),expert=fusionRegistry.get(input.expert_id);
    if(dataset.manifest_hash!==expert.dataset_sha256)fail('DATASET_INVALID','dataset was not pinned to this expert');
    const approvedDevices=coord.listDevices().filter(d=>d.state==='active');
    if(!Array.isArray(input.devices)||input.devices.some(id=>!approvedDevices.some(d=>d.id===id)))
      fail('NOT_FOUND','assigned Fusion device is not approved');
    const m=coord.datasetManifest(dataset.id);
    const model=detectBase({...rt,architecture_ok:true});
    const modelLayout={parameters:model.parameters,textParameters:model.text_parameters??model.parameters,vocab:model.vocab,intermediate:model.intermediate};
    const variants=coord.variants().filter(v=>v.variant_id==='mlx-4bit'&&researchProvenance(v)&&v.manifest.local_conversion.source.revision===expert.base.revision)
      .map(v=>({backend:'mlx',digest:v.files_digest}));
    return {queue,manifest:m,expert,options:{expertId:expert.id,dataset:dataset.id,trainCount:m.split_counts.train,
      devices:input.devices,quorum:input.quorum,modelDigest:rt.files_digest,backend:rt.backend,modelVariants:variants,
      controlled:input.devices.length>0,requireRuntime:rt.backend!=='torch-cpu-test'||input.require_runtime===true||
        (input.devices.length>0&&input.devices.every(id=>approvedDevices.find(d=>d.id===id)?.capabilities?.fusion_reliable_v1===true)),
      allowWaiting:input.allow_waiting===true,
      previewId:input.preview_id,previewHash:input.preview_sha256,
      maxLength:m.max_length,modelLayout,schedule:{rounds:input.rounds,epochs:input.epochs,tokenBudget:input.supervised_token_budget,sampling:input.sampling,
        adaptive:input.adaptive_steps,partition:input.partition}}};
  }
  function previewFusion(input){
    const {queue,manifest,expert,options}=fusionOptions(input);
    const per=expert.training.local_steps*expert.training.grad_accum;
    const rows=readDatasetSplit(manifest,'train',0,Math.min(per,Math.max(1,Math.floor(1024**2/(options.maxLength*8)))));
    const estimatedTrainBytes=Buffer.byteLength(JSON.stringify({split:'train',rows:rows.map(r=>({input_ids:r.input_ids,target_mask:r.target_mask}))}));
    return queue.preview({...options,estimatedTrainBytes});
  }
  function recommendFusion(input,model){
    if(!info().running)fail('UNAVAILABLE','start the Compute coordinator first');
    if(!model||model.id!==input.model_id)fail('MODEL_UNVERIFIED','select the verified model first');
    const all=coord.listDatasets().filter(d=>d.group_audited&&d.tokenizer_hash===model.tokenizer_sha256);
    const selected=all.find(d=>d.id===input.dataset_id);
    if(!selected)fail('DATASET_REQUIRED','select an audited dataset first');
    const approved=input.dataset_ids??[selected.id];
    if(!Array.isArray(approved)||approved.length>16||!approved.includes(selected.id))fail('INVALID_SCHEMA','invalid context dataset list');
    const datasets=all.filter(d=>approved.includes(d.id)&&d.max_length<=selected.max_length);
    const devices=coord.listDevices().filter(d=>d.state==='active');
    const baseVariant=evaluator()?.backend;
    const mlx=coord.variants().filter(v=>v.variant_id==='mlx-4bit'&&researchProvenance(v)&&
      v.manifest.local_conversion.source.revision===model.source_revision);
    const compatible=(backend,digest)=>backend===baseVariant&&(digest===undefined||digest===model.id)||
      backend==='mlx'&&mlx.some(v=>digest===undefined||v.files_digest===digest);
    const at=now();
    const recommendation=selectExpertConfiguration(input,model,datasets,(raw,dataset)=>{
      if(raw.tensors.reduce((n,t)=>n+t.shape.reduce((a,b)=>a*b,4),0)>MAX_FILE_EXPERT_BYTES)return null;
      const expert=normalizeExpert(raw);
      const cfg={maxLength:dataset.max_length,modelLayout:{textParameters:model.text_parameters??model.parameters,vocab:model.vocab,intermediate:model.intermediate},
        weight:{bytes:expert.bytes+64*1024}};
      const rows=expert.training.local_steps*expert.training.grad_accum;
      const task={train:{bytes:Math.min(16*1024**2,rows*(dataset.max_length*12+100))}};
      const fit=devices.flatMap(d=>{
        const a=fusionEligibility(d,{expert,cfg,task,compatible,at});
        return a.code?[]:[{device_id:d.id,alias:d.alias??null,required:a.required,available:a.available}];
      });
      return fit.length?fit:null;
    });
    return {recommendation};
  }
  function startFusion(input){
    if(input.share_train!==true)fail('CONSENT_REQUIRED','confirm that Train rows may be sent to registered devices');
    const {queue,manifest,options}=fusionOptions(input);
    const result=queue.start({...options,validation:readDatasetSplit(manifest,'validation',0,4096)});
    fs.writeFileSync(path.join(fusionDir,'production-work'),'1\n',{mode:0o600});
    return result;
  }
  async function evaluateExpertVersion({id,version,split='validation'}){
    if(typeof id!=='string'||!Number.isSafeInteger(version)||version<1||!['validation','test'].includes(split))fail('INVALID_SCHEMA','choose a stored expert version and evaluation split');
    if(evalBusy||fusionEvalBusy||closed)fail('PAUSED','the trusted runtime already has an active operation');
    if(!canRunHeavy().run)fail('PAUSED','the local resource policy paused Fusion Validation');
    managed();
    const e=fusionRegistry.get(id,version),rt=evaluator();
    if(!rt?.python||!rt.files_digest)fail('RUNTIME_REQUIRED','configure a verified local evaluator');
    const expectedRuntime=rt.runtime_check?.evidence;
    if(split==='test'&&(!['cuda','torch-cpu-test'].includes(rt.backend)||!expectedRuntime))fail('RUNTIME_REQUIRED','Test requires a verified local CUDA evaluator');
    const compatible=rt.backend==='mlx'?coord.variants().some(v=>v.variant_id==='mlx-4bit'&&v.files_digest===rt.files_digest&&
      researchProvenance(v)&&v.manifest.local_conversion.source.revision===e.base.revision):rt.files_digest===e.base.backbone_sha256;
    if(!compatible)fail('MODEL_UNVERIFIED','the selected evaluator does not match the expert source');
    const dataset=coord.listDatasets().find(d=>d.manifest_hash===e.dataset_sha256&&d.group_audited&&d.license);
    if(!dataset)fail('DATASET_REQUIRED','the pinned audited dataset is unavailable');
    const manifest=coord.datasetManifest(dataset.id);
    const count=manifest.split_counts?.[split];
    if(!Number.isSafeInteger(count)||count<1||count>4096)fail('DATASET_REQUIRED','the pinned evaluation split is empty or exceeds the row limit');
    const archived=readDatasetSplit(manifest,split,0,count+1).map(r=>({input_ids:r.input_ids,target_mask:r.target_mask}));
    const tokens=archived.reduce((sum,row)=>sum+row.target_mask.slice(1).filter(Boolean).length,0);
    if(!tokens||archived.length!==count||tokens!==manifest.tokens_by_split?.[split]?.supervised)fail('TOKEN_MISMATCH','the pinned evaluation split differs from its manifest');
    const raw=Buffer.from(canonicalJSON({split,rows:archived}));
    if(raw.length>16*1024**2)fail('TOO_LARGE','Fusion evaluation shard is too large');
    const sha=sha256(raw),inner=e.tensors.find(t=>t.name.endsWith('.gate.weight'));
    fusionEvalBusy=true;
    let d;
    try{
      d=fs.mkdtempSync(path.join(work,'fusion-history-'));
      const rows=path.join(d,`${split}.json`);fs.writeFileSync(rows,raw);
      const started=performance.now();
      const assignment=split==='test'?fusionRegistry.signed({kind:'local-evaluation-only',id:randomUUID(),split,expert_id:id,expert_version:version,
        dataset_manifest_sha256:dataset.manifest_hash,rows_sha256:sha,model_sha256:rt.files_digest,checkpoint_sha256:e.checkpoint.hash,
        schema_sha256:e.schema_sha256,context:manifest.max_length,expected_rows:count,expected_tokens:tokens,runtime_evidence:expectedRuntime}):null;
      let loaded;
      const result=await withSidecar(rt,async sc=>{
        if(assignment)loaded=assertLoadedRuntime(checkedRuntimeProbe(await sc.call('probe',{backend:rt.backend}).promise,rt),expectedRuntime);
        return sc.call('fusion_evaluate',{backend:rt.backend,model_files_digest:rt.files_digest,split,
        expert:{key:e.key,kind:e.kind,layers:e.layers,rank:e.rank,alpha:e.alpha,intermediate:inner?.shape[0]??null,training_mode:inner?.trainable===false?'down':'full'},
        checkpoint_sha256:e.checkpoint.hash,rows_sha256:sha,max_length:manifest.max_length,
        paths:{model_dir:rt.model_dir,rows,checkpoint:fusionRegistry.weightFile(e.checkpoint.hash)}}).promise;
      },{heavy:true});
      for(const value of [result.candidate,result.control]){
        if(value?.tokens!==tokens)fail('TOKEN_MISMATCH','historical Validation token count changed');
        if(!Number.isFinite(value.nll_sum)||value.nll_sum<=0||!Number.isSafeInteger(value.correct)||value.correct<0||value.correct>tokens)
          fail('NONFINITE','invalid historical Validation result');
      }
      if(assignment)return fusionRegistry.recordTestMeasurement(id,version,assignment,{split,rows_sha256:sha,checkpoint_sha256:e.checkpoint.hash,
        model_sha256:rt.files_digest,backend:rt.backend,runtime:loaded,rows:count,tokens,nll:result.candidate.nll_sum/tokens,
        summed_nll:result.candidate.nll_sum,accuracy:result.candidate.correct/tokens,control_nll:result.control.nll_sum/tokens,elapsed_ms:performance.now()-started});
      return fusionRegistry.recordMeasurement(id,version,{validation_sha256:sha,checkpoint_sha256:e.checkpoint.hash,model_sha256:rt.files_digest,
        runtime:rt.runtime??null,backend:rt.backend,tokens,nll:result.candidate.nll_sum/tokens,accuracy:result.candidate.correct/tokens,
        control_nll:result.control.nll_sum/tokens});
    }finally{
      try{if(d)fs.rmSync(d,{recursive:true,force:true});}finally{fusionEvalBusy=false;}
    }
  }
  function compositionExperts(references,rt,{published=false}={}){
    if(!Array.isArray(references)||references.length<1||references.length>16||!references.every(r=>r&&Number.isSafeInteger(r.version)&&r.version>0))
      fail('INVALID_SCHEMA','choose one to sixteen expert versions');
    const experts=references.map(r=>fusionRegistry.get(r.id,r.version)),base=experts[0].base;
    if(base.backbone_sha256!==rt.files_digest||experts.some(e=>hashJSON(e.base)!==hashJSON(base)))fail('MODEL_UNVERIFIED','composition differs from the loaded backbone');
    if(experts.some(e=>!e.checkpoint?.assessment?.passed||(!published&&e.status==='ARCHIVED'))||new Set(experts.map(e=>e.key)).size!==experts.length)
      fail('INVALID_SCHEMA','composition requires distinct validated experts');
    return {experts,base};
  }
  function queueComposition(input){
    managed();
    const rt=evaluator();
    if(!info().running||!rt?.python||!['cuda','torch-cpu-test'].includes(rt.backend))fail('RUNTIME_REQUIRED','start a coordinator with a verified Torch runtime');
    const {experts,base}=compositionExperts(input.experts,rt);
    const {loop={start:0,end:0,passes:1},router_mode:routerMode='uniform',top_k:topK=1,steps=8,lr=.005}=input;
    const fitLoop=input.fit_loop===true;
    if(!['uniform','token'].includes(routerMode)||![1,2,4].includes(topK)||!Number.isSafeInteger(steps)||steps<2||steps>128||!Number.isFinite(lr)||lr<=0||lr>.1||
      !loop||typeof loop!=='object'||Array.isArray(loop)||![1,2,3,4].includes(loop.passes)||![loop.start,loop.end].every(x=>Number.isInteger(x)&&x>=0&&x<=base.layers)||
      loop.end<loop.start||(loop.passes>1&&loop.end===loop.start)||(fitLoop&&loop.passes===1))fail('INVALID_SCHEMA','invalid Router or Loop training configuration');
    if(routerMode==='token'&&!experts.some((e,i)=>experts.slice(i+1).some(other=>other.layers.some(layer=>e.layers.includes(layer)))))
      fail('INVALID_SCHEMA','learned routing requires two experts on a shared model layer');
    fs.writeFileSync(path.join(fusionDir,'production-work'),'1\n',{mode:0o600});
    return fusionJobs.add({base,experts:experts.map(e=>({id:e.id,version:e.version})),router:{mode:routerMode,top_k:topK},
      loop:{start:loop.start,end:loop.end,passes:loop.passes},fitLoop,steps,lr,parent:fusionRegistry.active()?.hash??null});
  }

  function queueExpertExpansion(expert){
    if(expert.branch)return;
    const active=fusionRegistry.active()?.envelope.manifest;
    if(!active||hashJSON(active.base)!==hashJSON(expert.base)||!['token','uniform'].includes(active.router.mode))return;
    const existing=active.experts.find(e=>e.key===expert.key);
    if(existing&&(existing.id!==expert.id||existing.version>=expert.version))return;
    const experts=[...active.experts.filter(e=>e.key!==expert.key),{id:expert.id,version:expert.version}];
    try{queueComposition({experts,router_mode:active.router.mode,top_k:active.router.top_k,loop:active.loop,fit_loop:Boolean(active.loop.sha256)});}
    catch(e){log('Fusion candidate expansion: '+e.message);}
  }

  async function runCompositionJob(){
    if(!fusionJobs||!server||closed||evalBusy||fusionEvalBusy||now()<compositionRetryAt||!canRunHeavy().run)return;
    const rt=evaluator(),item=rt?.python?fusionJobs.next(rt.files_digest):null;
    if(!item)return;
    const {run,stage}=item,id=run.id;
    fusionJobs.begin(id,stage.ordinal);
    try{
      const hashFor=name=>run.stages.find(s=>s.stage===name)?.result?.sha256;
      const router={...run.spec.router,sha256:hashFor('router')},loop={...run.spec.loop,sha256:hashFor('loop')};
      const allowed=()=>Boolean(server)&&fusionJobs.runnable(id);
      if(stage.stage==='validation'){
        if((fusionRegistry.active()?.hash??null)!==run.spec.parent)fail('STALE','published composition changed during training');
        const candidate=fusionRegistry.assemble({...run.spec,router,loop});
        const evaluated=candidate.assessment?candidate:await composedWork({hash:candidate.hash},{allowed});
        fusionJobs.finish(id,stage.ordinal,{candidate:evaluated.hash,passed:evaluated.assessment?.passed===true});
      }else{
        const fitted=await composedWork({...run.spec,router,loop},{stage:stage.stage,allowed});
        fusionJobs.finish(id,stage.ordinal,fitted);
      }
    }catch(e){
      const retry=['STOPPED','PAUSED','RUNTIME_REQUIRED','UNAVAILABLE'].includes(e.code);
      if(retry)compositionRetryAt=now()+5000;
      fusionJobs.fail(id,stage.ordinal,e.code??'ERROR',retry);
      log('Fusion '+stage.stage+': '+e.message);
    }
  }

  async function composedWork(input,{infer=false,stage=null,allowed=()=>true,signal,onEvent}={}){
    if(signal?.aborted)fail('STOPPED','composition operation stopped');
    managed();
    const rt=evaluator();
    if(!rt?.python||!rt.model_dir||!['cuda','torch-cpu-test'].includes(rt.backend))fail('RUNTIME_REQUIRED','composed Fusion requires its verified Torch runtime');
    if(fusionEvalBusy||evalBusy)fail('PAUSED','the trusted runtime already has an active operation');
    const admission=canRunHeavy();
    if(!admission.run)fail('PAUSED','the local resource policy does not allow Fusion: '+admission.reason);
    const composing=!infer&&!input.hash;
    let candidate=input.hash?fusionRegistry.composition(input.hash):infer?fusionRegistry.active():null;
    if(infer&&(!candidate||candidate.status!=='PUBLISHED'))fail('CONFLICT','publish a verified composition before inference');
    if(infer&&(!candidate.assessment?.passed||hashJSON(verifyEnvelope(candidate.envelope,fusionRegistry.publicKey))!==candidate.hash))
      fail('HASH_MISMATCH','published composition no longer matches its signed validation record');
    if(!infer&&candidate&&candidate.status!=='CANDIDATE')fail('CONFLICT','only an unevaluated candidate can be checked');
    const references=composing?input.experts:candidate.envelope.manifest.experts;
    const {experts,base}=compositionExperts(references,rt,{published:infer});
    if(infer&&experts.some((e,i)=>e.checkpoint.hash!==references[i].sha256||e.schema_sha256!==references[i].schema_sha256))
      fail('HASH_MISMATCH','expert checkpoint differs from the published composition');
    const {loop:requestedLoop={},router:requestedRouter={mode:'uniform',top_k:1}}=input;
    const loop=composing?requestedLoop:candidate.envelope.manifest.loop;
    const router=composing?requestedRouter:candidate.envelope.manifest.router;
    if(!router||typeof router!=='object'||Array.isArray(router)||!loop||typeof loop!=='object'||Array.isArray(loop))
      fail('INVALID_SCHEMA','invalid Router or Loop configuration');
    if(!['uniform','token'].includes(router.mode)||(router.mode==='token'&&stage!=='router'&&!router.sha256))
      fail('ARCHITECTURE','token routing requires verified trained parameters');
    const datasets=coord.listDatasets(),groups=new Map(),byDataset=new Map();
    let context=infer?input.max_length??1024:256;
    if(infer&&(!Number.isInteger(context)||context<2||context>8192||
      !Number.isInteger(input.max_new_tokens??256)||(input.max_new_tokens??256)<1||(input.max_new_tokens??256)>4096))
      fail('INVALID_SCHEMA','invalid Fusion generation settings');
    if(!infer){
      for(const e of experts){
        if(byDataset.has(e.dataset_sha256))continue;
        const ds=datasets.find(d=>d.manifest_hash===e.dataset_sha256&&d.group_audited);
        if(!ds)fail('DATASET_REQUIRED','composition needs audited expert Validation data');
        const original=coord.datasetManifest(ds.id),selected=[];
        context=Math.max(context,original.max_length);
        for(const [split,shards] of Object.entries(original.shards)){
          for(const shard of shards){
            const {rows}=JSON.parse(coord.cas.get(shard.sha256,{maxBytes:16*1024**2}).toString('utf8'));
            for(const row of rows){
              const former=groups.get(row.group_digest);
              if(former&&former!==split)fail('DATASET_SPLIT_OVERLAP','composition dataset group crosses Train, Validation or Test');
              groups.set(row.group_digest,split);
              if(split==='validation'&&selected.length<32)selected.push({input_ids:row.input_ids,target_mask:row.target_mask});
            }
          }
        }
        if(!selected.length)fail('DATASET_REQUIRED','composition is missing Validation rows');
        const training=stage?readDatasetSplit(original,'train',0,input.steps).map(r=>({input_ids:r.input_ids,target_mask:r.target_mask})):null;
        byDataset.set(e.dataset_sha256,{validation:Buffer.from(JSON.stringify({split:'validation',rows:selected})),
          train:training?Buffer.from(JSON.stringify({split:'train',rows:training})):null});
      }
      if(composing&&!stage)candidate=fusionRegistry.assemble({base,experts:references,loop,router});
    }
    fusionEvalBusy=true;
    const d=fs.mkdtempSync(path.join(work,'fusion-composed-'));
    try{
      const specs=experts.map((e,i)=>{
        const ck=path.join(d,'expert-'+i+'.safetensors'),validation=path.join(d,'val-'+i+'.json'),train=path.join(d,'train-'+i+'.json'),sample=byDataset.get(e.dataset_sha256);
        fs.copyFileSync(fusionRegistry.weightFile(e.checkpoint.hash),ck);
        if(sample?.validation)fs.writeFileSync(validation,sample.validation);
        if(sample?.train)fs.writeFileSync(train,sample.train);
        return {checkpoint:ck,sha256:e.checkpoint.hash,validation:sample?.validation?validation:null,validation_sha256:sample?.validation?sha256(sample.validation):null,
          train:sample?.train?train:null,train_sha256:sample?.train?sha256(sample.train):null,
          spec:{key:e.key,kind:e.kind,layers:e.layers,rank:e.rank,alpha:e.alpha,intermediate:e.tensors.find(t=>t.name.endsWith('.gate.weight'))?.shape[0]??null,
            training_mode:e.tensors.find(t=>t.name.endsWith('.gate.weight'))?.trainable===false?'down':'full'}};
      });
      const weights=(key,digest)=>{
        if(!digest)return null;
        const file=path.join(d,key+'.safetensors');
        fs.writeFileSync(file,fusionRegistry.cas.get(digest,{maxBytes:64*1024**2}));
        return {file,sha256:digest};
      };
      const output=path.join(d,randomUUID()+'.safetensors');
      const result=await withSidecar(rt,sc=>sc.call(stage?'fusion_fit':infer?'fusion_generate':'fusion_compare',{backend:rt.backend,model_files_digest:rt.files_digest,
        experts:specs,paths:{model_dir:rt.model_dir},router:candidate?.envelope.manifest.router??router,loop:candidate?.envelope.manifest.loop??loop,
        router_weights:weights('router',router.sha256),loop_weights:weights('loop',loop.sha256),stage,output,steps:input.steps,lr:input.lr,
        max_length:infer?(input.max_length??undefined):context,prompt:infer?input.prompt:null,messages:infer?input.messages:null,
        max_new_tokens:infer?input.max_new_tokens??256:null,stream:infer&&input.stream===true}).promise,
      {heavy:true,allowed:()=>allowed()&&!signal?.aborted,signal,onEvent});
      if(!allowed()||signal?.aborted)fail('STOPPED','composition operation stopped');
      if(stage){
        if(fs.statSync(output).size>64*1024**2)fail('TOO_LARGE','composition parameters exceed the checkpoint limit');
        const bytes=fs.readFileSync(output);
        if(sha256(bytes)!==result.sha256)fail('HASH_MISMATCH','composition training result changed before saving');
        fusionRegistry.cas.put(bytes);
        return result;
      }
      if(infer)return {hash:candidate.hash,...result};
      return fusionRegistry.assess(candidate.hash,{dataset_sha256:hashJSON(specs.map(s=>s.validation_sha256)),...result});
    }finally{fs.rmSync(d,{recursive:true,force:true});fusionEvalBusy=false;}
  }
  return {coord,start,stop,info,createPairing,verifyModel,registerModel,checkProvenance,importMlxConversion,importDataset,evaluate,
    startFusion,previewFusion,recommendFusion,evaluateExpertVersion,fusionRuns:()=>fusionQueue?.list()??[],controlFusion:(id,action)=>managed().control(id,action),
    controlFusionAssignment:({kind,id,device,action})=>{
      if(!['training','evaluation'].includes(kind))fail('INVALID_SCHEMA','invalid Fusion assignment kind');
      return (kind==='training'?managed():remoteEvaluation()).controlAssignment(id,device,action);
    },
    exportFusionTraining:({id})=>managed().exportEvidence(id),
    exportFusionTest:({id})=>{managed();return fusionRegistry.exportTestMeasurement(id);},
    fusionMemoryProfiles:()=>fusionQueue?.memoryProfiles()??[],
    fusionMemoryCalibrations:()=>fusionQueue?.memoryCalibrations()??[],
    trustFusionMemoryCalibration:({id,trusted})=>managed().trustMemoryCalibration(id,trusted),
    remoteEvaluationState(){const queue=remoteEvaluation();return {...evaluationService.inputs(),runs:queue.list(),calibrations:queue.calibrations()};},
    remoteEvaluationPreview(input){remoteEvaluation();return evaluationService.preview(input);},
    remoteEvaluationStart(input){
      if(!info().running||!isPrivateV4(bind.ip))fail('UNAVAILABLE','start a private Compute coordinator first');
      remoteEvaluation();return evaluationService.start(input);
    },
    remoteEvaluationCancel:({id})=>remoteEvaluation().cancel(id),
    remoteEvaluationExport:({id})=>remoteEvaluation().export(id),
    remoteEvaluationTrust:({id,trusted})=>remoteEvaluation().trust(id,trusted),
    evaluateComposition(input){
      if((input.router_mode!==undefined&&!['uniform','token'].includes(input.router_mode))||
        (input.fit_loop!==undefined&&typeof input.fit_loop!=='boolean'))fail('INVALID_SCHEMA','invalid composition stage');
      return input.router_mode==='token'||input.fit_loop===true?queueComposition(input):composedWork(input);
    },
    generateFusion:(input,options)=>composedWork(input,{...options,infer:true}),
    compositionRuns:()=>fusionJobs?.list()??[],controlComposition:(id,action)=>{managed();return fusionJobs.control(id,action);},
    exportReport:o=>exportReport(coord,o),close:async()=>{closed=true;await stop();await compositionTask;fusionRegistry?.close();coord.close();}};
}
