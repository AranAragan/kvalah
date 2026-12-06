import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import {randomUUID} from 'node:crypto';
import {canonicalJSON,hashJSON,isHex64,sha256} from '../protocol/hash.mjs';
import {fail} from '../protocol/errors.mjs';
import {encode} from '../protocol/safetensors.mjs';
import {aggregateExpert} from './aggregate.mjs';
import {putArtifact} from './provision.mjs';
import {scheduleExperts} from './scheduler.mjs';
import {aggregateTensorFiles,checkUpdateFile,createTensorFile} from './tensor-file.mjs';
import {hashFile} from './stream.mjs';
import {adaptiveStepCap,partitionExpertLayers,planRound,trainingPlan} from './round-plan.mjs';
import {fusionDecision,fusionEligibility} from './eligibility.mjs';
import {MLX_MEMORY_QUANTIZATION,mlxMemoryProfile,runtimeIdentity,verifyMlxCalibration} from './unified-memory.mjs';
import {runtimeCheck} from './runtime-evidence.mjs';
import {verifyJSON} from '../protocol/sign.mjs';
import {createAssignmentControls,terminalControl} from './assignment-control.mjs';
import {createTrainingEvidence} from './training-evidence.mjs';

const ttl=2*60*1000;
const controlledTimeout=2*60*60*1000;
const maxPerplexityGrowth=0.02;
const uuid=/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const decode=x=>JSON.parse(x);

function initializer(expert){
  let seed=Number.parseInt(hashJSON(expert.id).slice(0,8),16)>>>0;
  function sample(){seed=(Math.imul(seed,1664525)+1013904223)>>>0;return seed/2**32-.5;}
  const scale=new Map(expert.tensors.map(t=>[t.name,2/Math.sqrt(t.shape.at(-1))]));
  return (name,data)=>{
    if(name.endsWith('.B')||name.endsWith('.down.weight'))return;
    const s=scale.get(name);
    for(let i=0;i<data.length;i++)data[i]=sample()*s;
  };
}

function withTemporaryFile(fn){
  const root=fs.realpathSync(os.tmpdir()),dir=fs.mkdtempSync(path.join(root,'fusion-reduction-'));
  try{return fn(path.join(dir,'candidate.safetensors'));}
  finally{if(path.dirname(dir)===root)fs.rmSync(dir,{recursive:true,force:true});}
}

export function createFusionQueue(registry,{now=Date.now,devices=()=>[],readTrain,verifiedCalibration=()=>null,authDevice}={}){
  const db=registry.db;
  const tables=new Set(db.prepare("SELECT name FROM sqlite_master WHERE type='table'").all().map(r=>r.name));
  if(tables.has('runs')&&(!tables.has('fusion_decisions')||!tables.has('fusion_accepted_progress_v1'))){
    const database=db.prepare('PRAGMA database_list').all().find(row=>row.name==='main')?.file;
    if(database){
      const backups=path.join(path.dirname(database),'backups');
      fs.mkdirSync(backups,{recursive:true,mode:0o700});
      db.prepare('VACUUM INTO ?').run(path.join(backups,`fusion-before-dev5-${randomUUID()}.sqlite`));
    }
  }
  db.exec(`
    CREATE TABLE IF NOT EXISTS runs (id TEXT PRIMARY KEY, expert TEXT NOT NULL, config TEXT NOT NULL, status TEXT NOT NULL, created INTEGER NOT NULL,
      checkpoint TEXT, failure TEXT);
    CREATE TABLE IF NOT EXISTS leases (id TEXT PRIMARY KEY, run TEXT NOT NULL REFERENCES runs(id), slot INTEGER NOT NULL, device TEXT NOT NULL,
      expiry INTEGER NOT NULL, state TEXT NOT NULL, manifest TEXT NOT NULL, progress TEXT, result TEXT, round INTEGER NOT NULL DEFAULT 1);
    CREATE UNIQUE INDEX IF NOT EXISTS active_lease_by_device ON leases(device) WHERE state='leased';
    CREATE TABLE IF NOT EXISTS train_positions (expert TEXT PRIMARY KEY REFERENCES experts(id), epoch INTEGER NOT NULL, cursor INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS fusion_accepted_progress_v1 (expert TEXT NOT NULL,version INTEGER NOT NULL,epoch INTEGER NOT NULL,cursor INTEGER NOT NULL,
      PRIMARY KEY(expert,version),FOREIGN KEY(expert,version) REFERENCES checkpoints(expert,version));
    CREATE TABLE IF NOT EXISTS fusion_decisions (run TEXT NOT NULL, round INTEGER NOT NULL, device TEXT NOT NULL,
      code TEXT NOT NULL, at INTEGER NOT NULL, detail TEXT NOT NULL, PRIMARY KEY(run,round,device));
    CREATE TABLE IF NOT EXISTS fusion_memory_profiles (key TEXT PRIMARY KEY, device TEXT NOT NULL, at INTEGER NOT NULL, peak INTEGER NOT NULL, profile TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS fusion_memory_calibrations_v1 (id TEXT PRIMARY KEY, profile_key TEXT NOT NULL, device TEXT NOT NULL,
      expires INTEGER NOT NULL, record TEXT NOT NULL, trusted_at INTEGER);
    CREATE TABLE IF NOT EXISTS fusion_round_contracts_v1 (id TEXT PRIMARY KEY, run TEXT NOT NULL REFERENCES runs(id),
      sha256 TEXT NOT NULL, expires INTEGER NOT NULL, record TEXT NOT NULL);`);
  const tx=registry.transaction;
  const controls=createAssignmentControls(db,now),evidence=createTrainingEvidence(db);
  tx(()=>{
    if(!db.prepare('PRAGMA table_info(leases)').all().some(c=>c.name==='round'))db.exec('ALTER TABLE leases ADD COLUMN round INTEGER NOT NULL DEFAULT 1');
    db.exec(`DROP INDEX IF EXISTS active_lease_by_slot;
      DROP INDEX IF EXISTS active_run_by_expert;
      CREATE UNIQUE INDEX IF NOT EXISTS fusion_lease_by_round_slot ON leases(run,round,slot) WHERE state IN ('leased','accepted','committed');
      CREATE UNIQUE INDEX active_run_by_expert ON runs(expert) WHERE status IN ('RUNNING','PAUSED','AGGREGATING','EVALUATING','PAUSED_EVALUATION');`);
  });
  const get=id=>db.prepare('SELECT * FROM runs WHERE id=?').get(id);
  const pick=id=>db.prepare('SELECT * FROM leases WHERE id=?').get(id);
  function expire(){
    for(const l of db.prepare(`SELECT l.id FROM leases l JOIN fusion_assignment_controls_v1 c ON c.id=l.id
      WHERE l.state='leased' AND (c.hold_until<=? OR l.expiry<=? AND c.state<>'RUNNING')`).all(now(),now())){
      controls.restart(l.id,'LEASE_EXPIRED_WHILE_PAUSED');
      db.prepare("UPDATE leases SET state='restart_required' WHERE id=?").run(l.id);
    }
    db.prepare("UPDATE leases SET state='expired' WHERE state='leased' AND expiry<=?").run(now());
    for(const run of db.prepare(`SELECT r.id,r.expert FROM runs r JOIN fusion_round_contracts_v1 c
      ON c.id=json_extract(r.config,'$.contract.id') WHERE r.status='RUNNING' AND c.expires<=?`).all(now())){
      db.prepare("UPDATE leases SET state='cancelled',result=CASE WHEN result IS NULL THEN NULL ELSE json_set(result,'$.status','cancelled') END WHERE run=? AND state IN ('leased','accepted','expired')").run(run.id);
      registry.change(run.expert,'TRAINING','PAUSED');
      registry.change(run.expert,'PAUSED','REJECTED');
      mark(run.id,'REJECTED_QUORUM','CONTROLLED_ROUND_TIMEOUT');
    }
  }
  function authorize(device,id,{upload=false}={}){
    const l=pick(id),r=l&&get(l.run);
    if(!l||l.device!==device)fail('NOT_OWNER','Fusion lease is unavailable for this device');
    const m=decode(l.manifest);
    if(l.result)return {l,r,m};
    if(terminalControl(controls.inspect(id)?.state))fail('STOPPED','this Fusion assignment cannot resume');
    if(r.status==='PAUSED')fail('PAUSED','Fusion training is paused');
    if(r.status!=='RUNNING')fail('STALE','Fusion training round is no longer open');
    const deadline=m.manifest.round_deadline_at;
    if(deadline!==undefined&&now()>=deadline)fail('LEASE_EXPIRED','controlled Fusion round deadline elapsed');
    if(l.state==='leased'&&l.expiry>now())return {l,r,m};
    if(upload&&['leased','expired'].includes(l.state)&&l.expiry+24*3600*1000>now()){
      const cfg=decode(r.config);
      const newer=db.prepare("SELECT id FROM leases WHERE run=? AND round=? AND (slot=? OR device=?) AND id<>? AND state IN ('leased','accepted','committed')")
        .get(r.id,l.round,l.slot,device,id);
      if(!newer&&l.round===roundOf(cfg)&&cfg.parent===m.manifest.parent)return {l,r,m};
      fail('STALE','Fusion lease was replaced or its checkpoint changed');
    }
    fail('LEASE_EXPIRED','Fusion lease expired');
  }
  const mark=(id,status,error=null)=>db.prepare('UPDATE runs SET status=?,failure=? WHERE id=?').run(status,error,id);
  const roundOf=cfg=>cfg.round??1;
  const pinOf=(run,cfg,expert)=>cfg.evaluation??{checkpoint:run.checkpoint,version:expert.version,attempt:null};
  function assertEvaluation(run,expert,cfg,pin){
    const current=pinOf(run,cfg,expert);
    if(run.status!=='EVALUATING'||!pin||pin.version!==current.version||pin.checkpoint!==current.checkpoint||pin.attempt!==current.attempt||
      current.version!==expert.version||current.checkpoint!==expert.checkpoint?.hash)fail('STALE','Fusion evaluation checkpoint has changed');
  }
  function acceptedPosition(expert){
    const cursor=registry.acceptedPosition(expert);
    if(!cursor)fail('CHECKPOINT_INCOMPATIBLE','accepted Fusion checkpoint has no verified Train position');
    return cursor;
  }
  function compatibleVariant(cfg,backend,digest){
    const base=(cfg.backend??'cuda')===backend&&(digest===undefined||cfg.modelDigest===digest);
    return base||(cfg.modelVariants??[]).some(v=>v.backend===backend&&(digest===undefined||v.digest===digest));
  }

  function memoryProfile(expert,cfg,task,device,digest){
    const c=device.capabilities??{};
    if(c.backend==='mlx')return mlxMemoryProfile({device:device.id,digest,precision:c.precision,runtime:c.runtime,runtime_fingerprint:c.runtime_check?.evidence?.fingerprint,
      revision:expert.base.revision,variant:c.variants?.find(v=>v.files_digest===digest)?.variant_id,
      architecture:expert.base.architecture_sha256,schema:expert.schema_sha256,quantization:MLX_MEMORY_QUANTIZATION,
      context:cfg.maxLength,training:{...expert.training,local_steps:task.steps??expert.training.local_steps},mask:task.parameter_mask});
    if(!device.runtime_version||!c.precision||!digest)return null;
    const fingerprint=c.runtime_check?.evidence?.fingerprint;
    if(c.backend==='cuda'&&(!c.cuda_device_uuid||c.cuda_device_uuid!==device.metrics?.cuda_device_uuid||!fingerprint))return null;
    return {device:device.id,backend:c.backend,digest,precision:c.precision,runtime:device.runtime_version,revision:expert.base.revision,
      ...(c.backend==='cuda'?{cuda_device_uuid:c.cuda_device_uuid,runtime_fingerprint:fingerprint}:{}),
      model_variant:c.variants?.find(v=>v.files_digest===digest)?.variant_id??null,expert_quantization:expert.quantization,
      expert_schema:expert.schema_sha256,context:cfg.maxLength,
      training:{...expert.training,local_steps:task.steps??expert.training.local_steps},parameter_mask:task.parameter_mask??null};
  }
  function observedMemory(profile){
    if(!profile)return null;
    const at=now();
    const row=db.prepare('SELECT at,peak FROM fusion_memory_profiles WHERE key=? AND at BETWEEN ? AND ?')
      .get(hashJSON(profile),at-7*24*60*60*1000,at);
    const trusted=profile.backend==='mlx'?db.prepare(`SELECT record FROM fusion_memory_calibrations_v1
      WHERE profile_key=? AND trusted_at IS NOT NULL AND expires>? ORDER BY trusted_at DESC,rowid DESC LIMIT 1`).get(hashJSON(profile),now()):null;
    const verified=profile.backend==='mlx'?(trusted?decode(trusted.record):null):verifiedCalibration(profile);
    if(!row&&!verified)return null;
    return {...(row?{peak_bytes:row.peak,observed_at:row.at,source:'worker_job',safety_factor:1.10}:{}),verified};
  }
  function assess(expert,cfg,task,device,options){
    const compatible=(backend,digest)=>compatibleVariant(cfg,backend,digest);
    const digest=options.digest??device.capabilities?.variants?.find(v=>compatible(device.capabilities.backend,v.files_digest))?.files_digest;
    const profile=memoryProfile(expert,cfg,task,device,digest);
    const result=fusionEligibility(device,{expert,cfg,task,compatible,modelDigest:digest,at:options.at,busy:options.busy,
      payloadBudget:options.payloadBudget,calibration:observedMemory(profile)});
    const evidence=runtimeCheck(device.capabilities?.runtime_check)?.evidence;
    const pinned=cfg.contract?.slots[task.slot]?.runtime;
    if(!result.code&&cfg.requireRuntime&&(!device.capabilities?.fusion_reliable_v1||!evidence||evidence.backend!==device.capabilities.backend||
      (pinned&&hashJSON(evidence)!==hashJSON(pinned))))return {...result,code:'RUNTIME_MISMATCH',candidate:null,profile};
    return {...result,profile,evidence};
  }

  function checkedCalibration(device,input){
    const checked=verifyMlxCalibration(input,device,now()),d=devices().find(x=>x.id===device),p=checked.record.profile;
    const c=d?.capabilities;
    if(d?.state!=='active'||c?.backend!=='mlx'||c.precision!==p.precision||hashJSON(runtimeIdentity(c.runtime))!==hashJSON(p.runtime)||
      (p.runtime_fingerprint??null)!==(c.runtime_check?.evidence?.fingerprint??null)||
      !c.variants?.some(v=>v.files_digest===p.digest&&v.variant_id===p.variant))
      fail('STALE','calibration no longer matches the approved device runtime or model');
    return checked;
  }

  function layerPlacement(expert,cfg,tasks,registered,at,busy){
    const profile=(device,slot)=>({
      tokensPerSecond:device.metrics?.tokens_per_s,
      assess(mask){
        const assessment=assess(expert,cfg,{...tasks[slot],...mask},device,{at,busy:busy.has(device.id)});
        if(assessment.code)return null;
        const {required,available}=assessment;
        return Math.max(required.ram_bytes/Math.max(1,available.ram_bytes),
          required.vram_bytes/Math.max(1,available.vram_bytes));
      }
    });
    function place(team){
      const partitions=partitionExpertLayers(expert,cfg.quorum,team.map(profile));
      return partitions&&{placement:team.map(d=>d.id),tasks:tasks.map((task,i)=>({...task,...partitions[i]}))};
    }
    if(cfg.devices.length){
      const team=cfg.devices.map(id=>registered.find(d=>d.id===id));
      return team.every(Boolean)?place(team):null;
    }
    // Check that each shortlisted device can handle the shallowest available gradient
    // graph before evaluating complete teams. Keep search bounded as workers join.
    const lastLayer=Math.max(...expert.layers),names=expert.tensors.filter(t=>t.trainable&&Number(t.name.split('.')[1])===lastLayer);
    const smallest={parameter_mask:names.map(t=>t.name).sort(),result_bytes:names.reduce((n,t)=>n+t.shape.reduce((a,b)=>a*b,4),0)};
    const candidates=registered.flatMap(d=>{
      const feasible=tasks.map((_,slot)=>profile(d,slot).assess(smallest)).filter(n=>n!=null);
      return feasible.length?[{d,pressure:Math.min(...feasible)}]:[];
    }).sort((a,b)=>a.pressure-b.pressure||a.d.id.localeCompare(b.d.id)).slice(0,8).map(x=>x.d);
    let attempts=0;
    function select(team,waiting){
      if(team.length===cfg.quorum)return ++attempts<=64?place(team):null;
      for(const d of waiting){
        if(attempts>=64)return null;
        const placed=select([...team,d],waiting.filter(x=>x.id!==d.id));
        if(placed)return placed;
      }
      return null;
    }
    return select([],candidates);
  }

  function saveDecision(decision){
    if(!decision.run_id)return;
    const result=db.prepare(`INSERT INTO fusion_decisions VALUES (?,?,?,?,?,?)
      ON CONFLICT(run,round,device) DO UPDATE SET code=excluded.code,at=excluded.at,detail=excluded.detail
      WHERE fusion_decisions.code<>excluded.code OR fusion_decisions.at<=excluded.at-30000`)
      .run(decision.run_id,decision.round,decision.device_id,decision.code,decision.at,canonicalJSON(decision));
    if(result.changes)db.prepare('DELETE FROM fusion_decisions WHERE rowid IN (SELECT rowid FROM fusion_decisions ORDER BY at DESC,rowid DESC LIMIT -1 OFFSET 512)').run();
  }
  function decisions(id,round){
    return db.prepare("SELECT detail FROM fusion_decisions WHERE run=? AND round=? AND code<>'ASSIGNED' ORDER BY at DESC LIMIT 12")
      .all(id,round).map(r=>decode(r.detail));
  }

  function planData(expert,cfg,position,assigned=cfg.devices,cas=registry.cas){
    const stepCaps=cfg.plan.adaptive?Array.from({length:cfg.quorum},(_,slot)=>{
      const device=assigned[slot];
      if(!device)return expert.training.local_steps;
      const previous=db.prepare(`SELECT l.manifest,l.result FROM leases l JOIN runs r ON r.id=l.run
        WHERE r.expert=? AND l.device=? AND l.state='committed' ORDER BY l.rowid DESC LIMIT 1`).get(expert.id,device);
      if(!previous)return expert.training.local_steps;
      return adaptiveStepCap(expert.training.local_steps,{wallMs:decode(previous.result).telemetry?.wall_ms,
        steps:decode(previous.manifest).manifest.training.local_steps,leaseMs:ttl});
    }):null;
    const round=planRound({plan:cfg.plan,position,trainCount:cfg.trainCount,quorum:cfg.quorum,maxLength:cfg.maxLength,expert,
      read:(offset,count)=>readTrain(cfg.dataset,expert.dataset_sha256,offset,count),cas,stepCaps});
    if(!round)return null;
    if(cfg.plan.partition==='layers'){
      const partitions=partitionExpertLayers(expert,cfg.quorum);
      round.tasks=round.tasks.map((task,i)=>({...task,...partitions[i]}));
    }
    return round;
  }

  function assignRound(expert,cfg,position,assigned=cfg.devices){
    const round=planData(expert,cfg,position,assigned);
    if(!round)return null;
    const parent=expert.checkpoint.hash,layout=registry.weightLayout(parent);
    const weight=layout?{...layout,stream:true,kind:'expert',source:parent}:putArtifact(registry.cas,'expert',registry.cas.get(parent),parent);
    return {...cfg,...round,weight,parent,parentVersion:expert.version,placement:null,evaluation:null};
  }

  function readyExpert(expert,quorum,partition){
    if(!['CREATED','READY','VALIDATED','REJECTED','PUBLISHED'].includes(expert.status))fail('CONFLICT','expert already has an active run or is archived');
    if(partition==='layers')partitionExpertLayers(expert,quorum);
    if(expert.status!=='CREATED')return expert;
    registry.change(expert.id,'CREATED','PROVISIONING');
    const fill=initializer(expert);
    if(expert.storage==='file')withTemporaryFile(file=>{
      createTensorFile(file,expert.tensors,fill);
      registry.checkpointFile(expert.id,file);
    });
    else registry.checkpoint(expert.id,encode(Object.fromEntries(expert.tensors.map(t=>{
      const data=new Float32Array(t.shape.reduce((a,b)=>a*b,1));fill(t.name,data);
      return [t.name,{shape:t.shape,data}];
    }))));
    return registry.change(expert.id,'PROVISIONING','READY');
  }

  function pinnedPlan(id,expert,cfg,registered,at,busy){
    const placement=cfg.plan.partition==='layers'?layerPlacement(expert,cfg,cfg.tasks,registered,at,busy):null;
    const tasks=placement?.tasks??cfg.tasks;
    const slots=tasks.map(task=>{
      const device=registered.find(d=>d.id===cfg.devices[task.slot]),c=device?.capabilities;
      const variant=c?.variants?.find(v=>compatibleVariant(cfg,c.backend,v.files_digest));
      const checked=runtimeCheck(c?.runtime_check);
      const {code,required,available}=device?assess(expert,cfg,task,device,{at,busy:busy.has(device.id),digest:variant?.files_digest}):{code:'DEVICE_OFFLINE'};
      return {slot:task.slot,device_id:cfg.devices[task.slot],backend:c?.backend??null,model_variant:variant?.variant_id??null,
        model_sha256:variant?.files_digest??null,runtime:checked?.evidence??null,checked_at:checked?.checked_at??null,
        alias:device?.alias??null,decision:fusionDecision(code??'ELIGIBLE',{device:device?.id,round:roundOf(cfg),at,required,available}),
        train_indices:task.row_indices,train_sha256:task.train.sha256,tokens:task.tokens,steps:task.steps,parameter_mask:task.parameter_mask??null};
    });
    const contract={id:`${id}:${roundOf(cfg)}`,allowed_workers:cfg.devices,parent:cfg.parent,parent_version:cfg.parentVersion,
      dataset_sha256:expert.dataset_sha256,context:cfg.maxLength,cursor:cfg.position,next_cursor:cfg.next,quorum:cfg.quorum,
      train_tokens:cfg.tokens,aggregation:cfg.plan.partition==='layers'?'masked-fedavg':'fedavg',
      missing_result:{policy:'wait_for_named_workers_then_reject',timeout_ms:controlledTimeout},
      acceptance:{require_all_slots:true,exact_tokens:true,frozen_tensors:'unchanged',metric:'validation_nll',min_relative_improvement:0.01,
        max_relative_perplexity_growth:maxPerplexityGrowth},
      slots:slots.map(({checked_at,alias,decision,...slot})=>slot)};
    const sealable=(cfg.plan.partition!=='layers'||!!placement)&&slots.every(s=>s.model_sha256&&s.runtime);
    return {contract,sha256:hashJSON(contract),slots,sealable,ready:sealable&&slots.every(s=>s.decision.code==='ELIGIBLE'),tasks};
  }

  function sealRound(id,expert,cfg,expected){
    if(!cfg.controlled)return cfg;
    const {contract,sha256,ready,sealable,tasks}=pinnedPlan(id,expert,{...cfg,contract:null},devices(),now(),busyDevices());
    if(!sealable)fail('RUNTIME_REQUIRED','every named slot must have a verified compatible model and runtime');
    if(expected&&expected!==sha256)fail('STALE','controlled Train plan changed; review the new preview');
    if(!ready&&!cfg.allowWaiting)fail('PAUSED','one or more named workers have not passed admission');
    const expires=now()+controlledTimeout;
    db.prepare('INSERT INTO fusion_round_contracts_v1 VALUES (?,?,?,?,?)').run(contract.id,id,sha256,expires,canonicalJSON(contract));
    return {...cfg,tasks,placement:cfg.devices,contract:{...contract,sha256,expires}};
  }

  function busyDevices(){
    return new Set(db.prepare("SELECT device FROM leases WHERE state='leased' AND expiry>?").all(now()).map(r=>r.device));
  }

  function advanced(run,cfg,checkpoint){
    const round=roundOf(cfg);
    for(const l of db.prepare("SELECT id,result FROM leases WHERE run=? AND round=? AND state='accepted'").all(run.id,round)){
      const result={...decode(l.result),status:'committed',checkpoint:checkpoint.checkpoint.hash,version:checkpoint.version};
      db.prepare("UPDATE leases SET state='committed',result=? WHERE id=?").run(canonicalJSON(result),l.id);
    }
    if(cfg.plan){
      const plan={...cfg.plan,tokens:cfg.plan.tokens+cfg.tokens};
      cfg={...cfg,plan,committedPosition:cfg.next};
    }
    cfg.evaluation={checkpoint:checkpoint.checkpoint.hash,version:checkpoint.version,attempt:randomUUID()};
    cfg.latestCommitted={sha256:checkpoint.checkpoint.hash,version:checkpoint.version};
    registry.change(run.expert,'AGGREGATING','EVALUATING');
    db.prepare("UPDATE runs SET checkpoint=?,config=?,status='EVALUATING' WHERE id=?").run(checkpoint.checkpoint.hash,canonicalJSON(cfg),run.id);
  }

  return {
    registerCalibration(device,input,envelope){
      const {id,profile_key,record}=checkedCalibration(device,input);
      const key=envelope?authDevice(device).public_key:null;
      if(envelope&&(!envelope.record||!verifyJSON(key,envelope.record,envelope.signature)||hashJSON(envelope.record)!==hashJSON(input)))fail('BAD_SIGNATURE','training calibration signature is invalid');
      return tx(()=>{
        const existing=db.prepare('SELECT trusted_at FROM fusion_memory_calibrations_v1 WHERE id=?').get(id);
        if(envelope)evidence.saveCalibration(id,envelope,key);
        if(existing)return {id,trusted:existing.trusted_at!=null};
        if(db.prepare('SELECT count(*) n FROM fusion_memory_calibrations_v1 WHERE device=? AND expires>?').get(device,now()).n>=32)
          fail('RATE_LIMITED','too many current memory calibrations for this device');
        db.prepare('INSERT INTO fusion_memory_calibrations_v1 VALUES (?,?,?,?,?,NULL)')
          .run(id,profile_key,device,record.expires_at,canonicalJSON(record));
        return {id,trusted:false};
      });
    },
    memoryCalibrations(){
      return db.prepare('SELECT id,record,trusted_at FROM fusion_memory_calibrations_v1 ORDER BY rowid DESC LIMIT 64').all()
        .map(({id,record,trusted_at})=>({id,...decode(record),trusted_at,signature_evidence:evidence.calibration(id)}));
    },
    exportEvidence(id){
      const lease=pick(id);
      if(!lease)fail('NOT_FOUND','Fusion training assignment does not exist');
      const contract=db.prepare('SELECT sha256,record FROM fusion_round_contracts_v1 WHERE id=?').get(`${lease.run}:${lease.round}`);
      return {format:'kvalah-fusion-training-evidence/1',assignment:decode(lease.manifest),coordinator_signing_key:registry.publicKey,
        contract:contract?{sha256:contract.sha256,record:decode(contract.record)}:null,result:lease.result?decode(lease.result):null,
        control:controls.inspect(id),...evidence.export(id)};
    },
    controlAssignment(id,device,action){
      return tx(()=>{
        const lease=pick(id);
        if(!lease||lease.device!==device)fail('NOT_OWNER','control requires the assigned training worker');
        const current=controls.inspect(id);
        if(terminalControl(current?.state)&&action==='cancel')return current;
        authorize(device,id);
        if(lease.state!=='leased')fail('INVALID_TRANSITION','training assignment has finished');
        const result=controls.command(id,device,action);
        if(result.state==='CANCELLED')db.prepare("UPDATE leases SET state='cancelled' WHERE id=?").run(id);
        return result;
      });
    },
    trustMemoryCalibration(id,trusted){
      if(!isHex64(id)||typeof trusted!=='boolean')fail('INVALID_SCHEMA','invalid calibration approval');
      return tx(()=>{
        const saved=db.prepare('SELECT device,record FROM fusion_memory_calibrations_v1 WHERE id=?').get(id);
        if(!saved)fail('NOT_FOUND','memory calibration not found');
        if(trusted)checkedCalibration(saved.device,decode(saved.record));
        db.prepare('UPDATE fusion_memory_calibrations_v1 SET trusted_at=? WHERE id=?').run(trusted?now():null,id);
        return {id,trusted};
      });
    },
    preview({expertId,devices:assigned=[],quorum=1,schedule,estimatedTrainBytes,previewId,...cfg}){
      let expert=registry.get(expertId);
      const plan=trainingPlan(schedule),at=now(),registered=devices(),inUse=busyDevices();
      if(![1,2,3].includes(quorum)||!Number.isSafeInteger(estimatedTrainBytes)||estimatedTrainBytes<1)fail('INVALID_SCHEMA','invalid estimate');
      cfg.devices=assigned;cfg.quorum=quorum;
      if(cfg.controlled){
        if(assigned.length!==quorum||new Set(assigned).size!==quorum)fail('INVALID_SCHEMA','quorum must match the named workers');
        if(previewId!==undefined&&(typeof previewId!=='string'||!uuid.test(previewId)))fail('INVALID_SCHEMA','invalid controlled Fusion preview ID');
        expert=tx(()=>readyExpert(expert,quorum,plan.partition));
        expert=registry.trainingBase(expertId);
        const progress=acceptedPosition(expert),position=cfg.trainCount-progress.index<quorum*expert.training.grad_accum?{epoch:progress.epoch+1,index:0}:progress;
        cfg.plan={...plan,tokens:0,endEpoch:position.epoch+plan.epochs};
        const round=planData(expert,cfg,position,assigned,{put:sha256});
        if(!round)fail('DATASET_REQUIRED','no complete Train shard per named worker');
        const id=previewId??randomUUID();
        const result=pinnedPlan(id,expert,{...cfg,...round,parent:expert.checkpoint.hash,parentVersion:expert.version,
          weight:{bytes:fs.statSync(registry.weightFile(expert.checkpoint.hash)).size}},registered,at,inUse);
        return {ready:result.ready,sealable:result.sealable,preview_id:id,contract:result.contract,contract_sha256:result.sha256,
          slots:result.slots.map(s=>[{...s.decision,...s,runtime:s.runtime?.runtime??null}])};
      }
      const partitions=plan.partition==='layers'?partitionExpertLayers(expert,quorum):null;
      const weightBytes=expert.checkpoint?fs.statSync(registry.weightFile(expert.checkpoint.hash)).size:expert.bytes+64*1024;
      cfg.weight={bytes:weightBytes};
      const tasks=Array.from({length:quorum},(_,slot)=>({train:{bytes:estimatedTrainBytes},...partitions?.[slot]}));
      const placed=partitions?layerPlacement(expert,cfg,tasks,registered,at,inUse):null;
      const slots=(placed?.tasks??tasks).map((task,slot)=>registered.filter(d=>!assigned.length||assigned[slot]===d.id).map(d=>{
        const assessment=assess(expert,cfg,task,d,{busy:inUse.has(d.id),at});
        const {code,required,available}=assessment;
        return {...fusionDecision(code??'ELIGIBLE',{device:d.id,required,available,at}),expert_id:expert.id,slot,alias:d.alias??null,
          backend:d.capabilities?.backend??null,runtime:assessment.evidence?.runtime??d.capabilities?.runtime??null};
      }));
      // Distinct devices must be able to cover all slots. At most three slots are supported.
      const cover=(i,seen)=>i===quorum||slots[i].some(d=>d.code==='ELIGIBLE'&&!seen.has(d.device_id)&&cover(i+1,new Set([...seen,d.device_id])));
      return {ready:partitions?Boolean(placed):cover(0,new Set()),placement:placed?.placement??null,
        slots:slots.map(list=>list.sort((a,b)=>Number(b.code==='ELIGIBLE')-Number(a.code==='ELIGIBLE')).slice(0,12))};
    },
    tick:()=>tx(expire),
    memoryProfiles:()=>db.prepare('SELECT at,peak,profile FROM fusion_memory_profiles ORDER BY at DESC LIMIT 50').all()
      .map(r=>({observed_at:r.at,peak_bytes:r.peak,identity:decode(r.profile)})),
    list(){
      tx(expire);
      const published=registry.active();
      return db.prepare('SELECT * FROM runs ORDER BY created DESC,rowid DESC LIMIT 50').all().map(r=>{
        const cfg=decode(r.config);
        const round=roundOf(cfg);
        const leases=db.prepare('SELECT id,round,slot,device,state,expiry,progress,result FROM leases WHERE run=? ORDER BY rowid DESC LIMIT 12').all(r.id)
          .map(({result,progress,...l})=>{
            const saved=result?decode(result):null;
            return {...l,control:controls.inspect(l.id),progress:progress?decode(progress):null,telemetry:saved?.telemetry??null,
              step_telemetry:saved?.step_telemetry??null,receipt_evidence:saved?.receipt_evidence??'legacy_no_detached_signature'};
          });
        const awaiting=decisions(r.id,round);
        const current=leases.filter(l=>l.round===round&&l.state==='leased'&&l.expiry>now());
        const phase=r.status!=='RUNNING'?r.status:
          ['TRAINING','UPLOADING','LOADING_MODEL','DOWNLOADING','PROVISIONING'].find(p=>current.some(l=>l.progress?.phase===p))??
          (current.length?'PROVISIONING':leases.some(l=>l.round===round&&['restart_required','expired'].includes(l.state)&&l.control)?'RESTART_REQUIRED':
            awaiting.some(d=>['INSUFFICIENT_VRAM','INSUFFICIENT_RAM','INSUFFICIENT_DISK','TRAFFIC_CAP','THERMAL_LIMIT','RESOURCE_POLICY_BLOCKED'].includes(d.code))?'WAITING_FOR_RESOURCES':'WAITING_FOR_DEVICE');
        const finished=db.prepare("SELECT count(DISTINCT round) n FROM leases WHERE run=? AND state='committed'").get(r.id).n;
        const publicExpert=published?.envelope.manifest.experts.find(e=>e.id===r.expert);
        return {id:r.id,expert:r.expert,status:r.status,phase,created:r.created,checkpoint:r.checkpoint,failure:r.failure,devices:cfg.devices,
          round,completed_rounds:finished,plan:cfg.plan??null,contract:cfg.contract??null,position:cfg.position??null,next_position:cfg.next??null,
          initial_position:cfg.initialPosition??(round===1?cfg.position??null:null),
          committed_position:cfg.committedPosition??null,accepted_position:cfg.acceptedPosition??null,accepted_rounds:cfg.acceptedRounds??null,
          parent:cfg.parent,parent_version:cfg.parentVersion??null,validation:cfg.validationContract??null,last_evaluated:cfg.lastEvaluated??null,
          best_validated:cfg.bestValidated??null,last_accepted:cfg.lastAccepted??null,latest_committed:cfg.latestCommitted??null,
          active_published:publicExpert?{sha256:publicExpert.sha256,version:publicExpert.version,composition:published.hash}:null,leases,decisions:awaiting};
      });
    },
    start({expertId,dataset,trainCount,validation,devices=[],quorum=1,modelDigest,backend,modelVariants=[],maxLength,modelLayout=null,group='lan',schedule,
      controlled=false,requireRuntime=false,allowWaiting=false,previewId,previewHash}){
      if(!isHex64(modelDigest)||!Number.isInteger(maxLength)||maxLength<2||maxLength>8192||![1,2,3].includes(quorum)||
        !Array.isArray(devices)||devices.length&&devices.length!==quorum||new Set(devices).size!==devices.length)
        fail('INVALID_SCHEMA','invalid Fusion run configuration');
      if(controlled&&(!devices.length||typeof previewId!=='string'||!uuid.test(previewId)||!isHex64(previewHash)))
        fail('INVALID_SCHEMA','invalid controlled Fusion preview');
      const plan=trainingPlan(schedule);
      if(!Array.isArray(validation)||!validation.length||typeof dataset!=='string'||!Number.isSafeInteger(trainCount)||trainCount<quorum)
        fail('DATASET_REQUIRED','not enough Train and Validation data for this run');
      let validationTokens=0;
      for(const row of validation){
        const ids=row?.input_ids,mask=row?.target_mask;
        if(!Array.isArray(ids)||!Array.isArray(mask)||ids.length!==mask.length||ids.length<2||ids.length>maxLength||mask[0]||
          !ids.every(x=>Number.isSafeInteger(x)&&x>=0)||!mask.every(x=>x===0||x===1||typeof x==='boolean'))fail('DATASET_INVALID','invalid Fusion Validation row');
        validationTokens+=mask.filter(Boolean).length;
      }
      if(!validationTokens)fail('NO_TARGET_TOKENS','Fusion Validation contains no supervised tokens');
      const validationBytes=Buffer.from(canonicalJSON({split:'validation',rows:validation.map(r=>({input_ids:r.input_ids,target_mask:r.target_mask}))}));
      if(validationBytes.length>16*1024**2)fail('TOO_LARGE','Fusion validation shard is too large');
      if(!['cuda','mlx','torch-cpu-test'].includes(backend)||!Array.isArray(modelVariants)||modelVariants.some(v=>!isHex64(v.digest)||!['cuda','mlx','torch-cpu-test'].includes(v.backend)))
        fail('MODEL_UNVERIFIED','invalid Fusion model variants');
      return tx(()=>{
        const id=controlled&&previewId?previewId:randomUUID();
        const previous=get(id);
        if(previous){
          const prior=db.prepare('SELECT sha256 FROM fusion_round_contracts_v1 WHERE id=?').get(`${id}:1`);
          const config=decode(previous.config);
          if(previous.expert!==expertId||prior?.sha256!==previewHash||hashJSON(config.devices)!==hashJSON(devices))
            fail('CONFLICT','this round ID belongs to another contract');
          return {id,status:previous.status,round:roundOf(config)};
        }
        let expert=registry.get(expertId);
        if(expert.base.backbone_sha256!==modelDigest)fail('MODEL_UNVERIFIED','invalid Fusion backbone');
        expert=readyExpert(expert,quorum,plan.partition);
        const base=registry.trainingBase(expertId),progress=acceptedPosition(base),validationHash=registry.cas.put(validationBytes);
        const position=trainCount-progress.index<quorum*expert.training.grad_accum?{epoch:progress.epoch+1,index:0}:progress;
        const validationContract={rows_sha256:validationHash,split:'validation',dataset_sha256:expert.dataset_sha256,
          tokenizer_sha256:expert.base.tokenizer_sha256,control_model_sha256:modelDigest,supervised_tokens:validationTokens,
          max_length:maxLength,metric:'nll',min_relative_improvement:0.01,optimizer:expert.training,aggregation:'fedavg',partition:plan.partition};
        const config=assignRound(base,{devices,group,modelDigest,backend,modelVariants,maxLength,modelLayout,dataset,trainCount,quorum,round:1,
          registryHead:expert.version,initialPosition:position,branch:expert.branch,optimizerState:'reset_per_job',controlled,requireRuntime,allowWaiting,
          acceptedPosition:progress,acceptedRounds:0,lastAccepted:base.checkpoint.assessment?.passed?{version:base.version,sha256:base.checkpoint.hash}:null,
          validation:validationHash,validationContract,plan:{...plan,tokens:0,endEpoch:position.epoch+plan.epochs}},position);
        if(!config)fail('DATASET_REQUIRED','token budget or Train dataset cannot fill one complete optimizer step per device');
        db.prepare("INSERT INTO runs VALUES (?,?,?,'RUNNING',?,NULL,NULL)").run(id,expertId,canonicalJSON(config),now());
        if(controlled){
          const sealed=sealRound(id,base,config,previewHash);
          db.prepare('UPDATE runs SET config=? WHERE id=?').run(canonicalJSON(sealed),id);
        }
        registry.change(expertId,expert.status,'TRAINING');
        return {id,status:'RUNNING',round:1};
      });
    },
    claim(device,worker){
      const at=now();
      const invalid=worker?.consent!==true?'FUSION_DISABLED':
        !['cuda','mlx','torch-cpu-test'].includes(worker.backend)?'BACKEND_INCOMPATIBLE':
        !isHex64(worker.model_sha256)?'MODEL_DIGEST_MISMATCH':
        !Number.isSafeInteger(worker.available_bytes)||worker.available_bytes<0?'TRAFFIC_CAP':null;
      if(invalid)return {task:null,decision:fusionDecision(invalid,{device,at})};
      return tx(()=>{
        expire();
        const prior=db.prepare("SELECT id,run,slot,manifest,expiry FROM leases WHERE device=? AND state='leased'").get(device);
        if(prior){
          const previous=decode(prior.manifest).manifest;
          if(previous.worker_instance&&previous.worker_instance!==worker.worker_instance){
            controls.restart(prior.id,'WORKER_PROCESS_CHANGED');
            db.prepare("UPDATE leases SET state='restart_required' WHERE id=?").run(prior.id);
            return {task:null,decision:fusionDecision('RESTART_REQUIRED',{run:get(prior.run),round:previous.round,device,at})};
          }
        }
        const registered=devices();
        const applicant=registered.find(d=>d.id===device);
        if(!applicant)return {task:null,decision:fusionDecision('DEVICE_NOT_APPROVED',{device,at})};
        const busy=new Set(db.prepare("SELECT device,id FROM leases WHERE state='leased'").all().filter(row=>row.id!==prior?.id).map(row=>row.device));
        let waiting;
        for(const run of db.prepare("SELECT * FROM runs WHERE status IN ('RUNNING','EVALUATING') ORDER BY created LIMIT 128").all()){
          if(prior&&run.id!==prior.run)continue;
          let cfg=decode(run.config);
          const round=roundOf(cfg);
          const deny=(code,info={})=>{
            const decision=fusionDecision(code,{run,round,device,at,...info});
            if(!waiting||waiting.code==='ASSIGNMENT_MISMATCH')waiting=decision;
            if(code!=='ASSIGNMENT_MISMATCH')saveDecision(decision);
          };
          if(cfg.devices.length&&!cfg.devices.includes(device)){deny('ASSIGNMENT_MISMATCH');continue;}
          if(run.status==='EVALUATING'){deny('WAITING_FOR_EVALUATION');continue;}
          const e=registry.get(run.expert);
          if(cfg.registryHead===undefined&&registry.trainingBase(e.id).version!==e.version){
            registry.change(e.id,'TRAINING','PAUSED');mark(run.id,'PAUSED','LEGACY_PARENT_REPLAN');
            deny('NO_COMPATIBLE_TASK');continue;
          }
          const compatible=(backend,digest)=>compatibleVariant(cfg,backend,digest);
          if(!compatible(worker.backend)){deny('BACKEND_INCOMPATIBLE');continue;}
          const pinned=cfg.contract?.slots.find(s=>s.device_id===device);
          if(pinned&&(pinned.backend!==worker.backend||pinned.model_sha256!==worker.model_sha256)){deny('MODEL_DIGEST_MISMATCH');continue;}
          if(!compatible(worker.backend,worker.model_sha256)||applicant.capabilities?.backend!==worker.backend||
            !applicant.capabilities.variants?.some(v=>v.files_digest===worker.model_sha256)||
            (prior&&decode(prior.manifest).manifest.model_sha256!==worker.model_sha256)){
            deny('MODEL_DIGEST_MISMATCH');continue;
          }
          const claimed=db.prepare("SELECT slot,device,id FROM leases WHERE run=? AND round=? AND state IN ('leased','accepted')").all(run.id,round)
            .filter(l=>l.id!==prior?.id);
          const used=new Set(claimed.map(l=>l.device));
          let placementChanged=false;
          if(cfg.plan?.partition==='layers'&&!cfg.placement&&!prior&&
            !db.prepare('SELECT 1 FROM leases WHERE run=? AND round=? LIMIT 1').get(run.id,round)){
            let placed=layerPlacement(e,cfg,cfg.tasks,registered,at,busy);
            if(!placed){
              const verdict=assess(e,cfg,cfg.tasks[cfg.devices.indexOf(device)]??cfg.tasks[0],applicant,{at,busy:busy.has(device),
                payloadBudget:worker.available_bytes,digest:worker.model_sha256});
              deny(verdict.code??'NO_COMPATIBLE_TASK',verdict);continue;
            }
            if(cfg.plan.adaptive&&!cfg.devices.length){
              const parent=cfg.parentVersion?registry.get(e.id,cfg.parentVersion):e;
              const sized=assignRound(parent,cfg,cfg.position,placed.placement);
              const fitted=sized&&layerPlacement(e,{...sized,devices:placed.placement},sized.tasks,registered,at,busy);
              if(fitted){cfg=sized;placed=fitted;}
            }
            cfg={...cfg,...placed};placementChanged=true;
          }
          const blockedSlots=new Set(db.prepare(`SELECT l.slot FROM leases l JOIN fusion_assignment_controls_v1 c ON l.id=c.id
            WHERE l.run=? AND l.round=? AND (c.state IN ('CANCELLED','RESTART_REQUIRED') OR l.state='expired')`).all(run.id,round).map(l=>l.slot));
          const availableTasks=cfg.tasks.filter(x=>!blockedSlots.has(x.slot)&&(!prior||x.slot===prior.slot)&&!claimed.some(l=>l.slot===x.slot)&&(!cfg.devices.length||cfg.devices[x.slot]===device));
          const preference=cfg.placement?.indexOf(device)??-1;
          const task=availableTasks.find(x=>x.slot===preference)??availableTasks.find(x=>{
            if(!cfg.placement||prior)return true;
            if(placementChanged)return false;
            const preferred=registered.find(d=>d.id===cfg.placement[x.slot]);
            return !preferred||Boolean(assess(e,cfg,x,preferred,{busy:busy.has(preferred.id)||used.has(preferred.id),at}).code);
          });
          if(!task||used.has(device)){deny('WAITING_FOR_AGGREGATION');continue;}
          if(cfg.contract&&!claimed.length&&!prior){
            const missing=cfg.contract.slots.find(slot=>{
              const named=registered.find(d=>d.id===slot.device_id);
              return !named||assess(e,cfg,cfg.tasks[slot.slot],named,{at,busy:busy.has(named.id),digest:slot.model_sha256}).code;
            });
            if(missing&&missing.device_id!==device){deny('WAITING_FOR_NAMED_WORKER');continue;}
          }
          const evaluate=d=>assess(e,cfg,task,d,{busy:busy.has(d.id)||used.has(d.id),
            payloadBudget:d.id===device?worker.available_bytes:undefined,at,digest:d.id===device?worker.model_sha256:undefined});
          const assessment=evaluate(applicant);
          if(assessment.code){deny(assessment.code,assessment);continue;}
          if(cfg.requireRuntime&&!uuid.test(worker.worker_instance??'')){deny('RUNTIME_MISMATCH');continue;}
          const fixed=prior||cfg.devices.length||cfg.placement?.[task.slot]===device;
          const candidates=fixed?[assessment.candidate]:
            registered.map(d=>d.id===device?assessment.candidate:evaluate(d).candidate).filter(Boolean);
          const planned=scheduleExperts([{id:run.id,expert:e.id,priority:0,device:fixed?device:null,runtimes:e.runtimes,
            ram:0,vram:0,backbone:cfg.modelDigest,artifacts:[task.train,cfg.weight,{sha256:'result',bytes:(task.result_bytes??e.bytes)+1024**2}],tokens:task.tokens}],candidates,{now:at}).assigned[0];
          if(planned?.device!==device){deny('ASSIGNMENT_MISMATCH',assessment);continue;}
          const requirements=assessment.footprint;
          const id=prior?.id??randomUUID(),expires=prior?.expiry??Math.min(now()+ttl,cfg.contract?.expires??Infinity);
          const inner=e.tensors.find(t=>t.name.endsWith('.gate.weight'))?.shape[0]??null;
          const spec={key:e.key,kind:e.kind,layers:e.layers,rank:e.rank,alpha:e.alpha,intermediate:inner,
            training_mode:e.tensors.find(t=>t.name.endsWith('.gate.weight'))?.trainable===false?'down':'full'};
          const signed=prior?decode(prior.manifest):registry.signed({kind:'worker-task',id,run:run.id,round,expert:e.id,device,expires,parent:cfg.parent,schema:e.schema_sha256,
            model_sha256:worker.model_sha256,training:{...e.training,local_steps:task.steps??e.training.local_steps},max_length:cfg.maxLength,expected_tokens:task.tokens,
            spec,requirements,parameter_mask:task.parameter_mask,result_bytes:task.result_bytes,backend:worker.backend,
            memory_profile:assessment.profile,runtime_evidence:cfg.requireRuntime?assessment.evidence:undefined,worker_instance:cfg.requireRuntime?worker.worker_instance:undefined,
            round_id:cfg.contract?.id,round_contract_sha256:cfg.contract?.sha256,round_deadline_at:cfg.contract?.expires,artifacts:[cfg.weight,task.train]});
          if(placementChanged)db.prepare('UPDATE runs SET config=? WHERE id=?').run(canonicalJSON(cfg),run.id);
          if(!prior)db.prepare("INSERT INTO leases(id,run,slot,device,expiry,state,manifest,round) VALUES (?,?,?,?,?,'leased',?,?)")
            .run(id,run.id,task.slot,device,expires,canonicalJSON(signed),round);
          if(!prior&&cfg.requireRuntime)controls.create(id,device,'training');
          saveDecision(fusionDecision('ASSIGNED',{run,round,device,at,required:assessment.required,available:assessment.available}));
          return {task:signed,public_key:registry.publicKey};
        }
        return {task:null,decision:waiting??fusionDecision('NO_COMPATIBLE_TASK',{device,at})};
      });
    },
    renew(device,id,progress={}){
      return tx(()=>{
      const saved=pick(id),control=saved?.device===device?controls.inspect(id):null;
      if(terminalControl(control?.state))return {expires:saved.expiry,control};
      const delivery=progress.delivery===true;
      const {l,m,r}=authorize(device,id,{upload:delivery});
      const acks=progress.step_events===undefined?undefined:evidence.receive(id,m.manifest,progress.step_events);
      if(l.state!=='leased'||l.expiry<=now())return {expires:l.expiry,control,step_ack:acks};
      const expires=Math.min(now()+ttl,m.manifest.round_deadline_at??Infinity);
      const event=progress.step_events?.reduce((latest,next)=>!latest||next.step>latest.step?next:latest,null);
      const reportedStep=Number(progress.step??0),step=Math.max(reportedStep,event?.step??0),sample=event?.loss??progress.loss??null;
      const sampleStep=event?.step??reportedStep,bytes=Number(progress.bytes??0);
      const old=l.progress?decode(l.progress):{};
      const phases=['PROVISIONING','DOWNLOADING','LOADING_MODEL','TRAINING','UPLOADING'];
      const phase=phases.indexOf(progress.phase)>phases.indexOf(old.phase)?progress.phase:old.phase??null;
      if(!Number.isInteger(reportedStep)||reportedStep<0||step>m.manifest.training.local_steps||
        (sample!==null&&(!Number.isFinite(sample)||sample<0||sampleStep===0))||!Number.isSafeInteger(bytes)||bytes<0)
        fail('INVALID_SCHEMA','invalid Fusion progress');
      const previousSample=Number.isInteger(old.loss_step)?old.loss_step:null;
      const acceptSample=sample!==null&&sampleStep>=(previousSample??0);
      db.prepare("UPDATE leases SET expiry=?,progress=? WHERE id=? AND state='leased'")
        .run(expires,canonicalJSON({step:Math.max(step,old.step??0),steps:m.manifest.training.local_steps,
          loss:acceptSample?sample:previousSample===null?null:old.loss,loss_step:acceptSample?sampleStep:previousSample,
          bytes:Math.max(bytes,old.bytes??0),phase}),id);
      const decision=controls.boundary(id,progress.boundary,()=>{
        const current=devices().find(d=>d.id===device),cfg=decode(r.config),task=cfg.tasks[l.slot];
        return current?assess(registry.get(r.expert),cfg,task,current,{at:now(),digest:m.manifest.model_sha256}).code:'DEVICE_OFFLINE';
      });
      const signingLease=progress.signing_lease===true&&decision?.state==='RUNNING'&&
        step===m.manifest.training.local_steps?registry.signed({...m.manifest,expires}):undefined;
      return {expires,control:decision??undefined,step_ack:acks,signing_lease:signingLease};
      });
    },
    release(device,id,{reason}={}){
      if(!['TELEMETRY_STALE','INSUFFICIENT_VRAM','INSUFFICIENT_RAM','RESOURCE_POLICY_BLOCKED','RESTART_REQUIRED','RUNTIME_MISMATCH'].includes(reason))
        fail('INVALID_SCHEMA','invalid Fusion release reason');
      return tx(()=>{
        const l=pick(id);
        if(!l||l.device!==device)fail('NOT_OWNER','Fusion lease is unavailable for this device');
        if(l.state!=='leased'||l.result)return {released:false};
        const run=get(l.run),at=now();
        const control=controls.restart(id,reason);
        db.prepare("UPDATE leases SET state=?,expiry=min(expiry,?) WHERE id=? AND state='leased'").run(control?'restart_required':'expired',at,id);
        saveDecision(fusionDecision(reason,{run,round:l.round,device,at}));
        return {released:true};
      });
    },
    chunk(device,id,hash){
      const {m}=authorize(device,id);
      for(const artifact of m.manifest.artifacts){
        const index=artifact.parts.findIndex(p=>p.sha256===hash);
        if(index>=0)return artifact.stream?registry.weightPart(artifact.sha256,artifact,index):registry.cas.get(hash,{maxBytes:artifact.parts[index].bytes});
      }
      fail('FORBIDDEN_SCOPE','part is outside the Fusion assignment');
    },
    limits(device,id){
      const {l,m,r}=authorize(device,id,{upload:true}),expert=registry.get(r.expert);
      return {tokens:m.manifest.expected_tokens,maxBytes:(m.manifest.result_bytes??expert.bytes)+1024**2,expires:Math.max(l.expiry+24*3600*1000,now()+ttl)};
    },
    resultStatus(device,id){
      const l=pick(id);
      if(!l||l.device!==device)fail('NOT_OWNER','Fusion lease is unavailable for this device');
      if(l.result)return decode(l.result);
      return {id,status:l.state==='cancelled'||l.state==='restart_required'?'cancelled':'pending'};
    },
    result(device,id,{artifact,tokens,telemetry,receipt},file){
      return tx(()=>{
        const {l,r,m}=authorize(device,id,{upload:true}),manifest=m.manifest;
        if(l.result){
          const prior=decode(l.result);
          if(prior.sha256!==artifact.sha256||prior.tokens!==tokens||receipt&&prior.receipt_sha256!==hashJSON(receipt))fail('DUPLICATE_DIFFERENT','Fusion result has changed');
          return prior;
        }
        const cfg=decode(r.config),head=registry.get(r.expert),e=cfg.parentVersion?registry.get(r.expert,cfg.parentVersion):head;
        const task=cfg.tasks.find(t=>t.slot===l.slot);
        if(l.round!==roundOf(cfg)||!task||!Number.isSafeInteger(tokens)||tokens!==task.tokens||tokens!==manifest.expected_tokens||
          hashJSON(task.parameter_mask??null)!==hashJSON(manifest.parameter_mask??null)||
          head.version!==(cfg.registryHead??registry.trainingBase(head.id).version)||e.checkpoint?.hash!==cfg.parent||
          artifact.bytes>(manifest.result_bytes??e.bytes)+1024**2||e.checkpoint?.hash!==manifest.parent||manifest.schema!==e.schema_sha256)
          fail('STALE','Fusion result no longer matches its assignment');
        const round={id:`${r.id}:${l.round}`,algorithm:'fedavg',expert:e.id,parent:cfg.parent,schema:e.schema_sha256,frozen:e.checkpoint.frozen};
        const lineage={parent:round.parent,parentVersion:cfg.registryHead===undefined?undefined:cfg.parentVersion,expectedHead:cfg.registryHead};
        const fields=['compute_ms','download_ms','upload_ms','wall_ms','model_load_ms','peak_allocated_bytes','peak_reserved_bytes','mlx_peak_bytes'];
        const snapshot=Object.fromEntries(fields.filter(k=>Number.isFinite(telemetry?.[k])&&telemetry[k]>=0&&telemetry[k]<=Number.MAX_SAFE_INTEGER).map(k=>[k,telemetry[k]]));
        if(snapshot.compute_ms>0)snapshot.compute_tokens_per_s=tokens*1000/snapshot.compute_ms;
        if(snapshot.wall_ms>0)snapshot.end_to_end_tokens_per_s=tokens*1000/snapshot.wall_ms;
        const signed=manifest.runtime_evidence?evidence.accept(manifest,receipt,artifact.sha256,tokens,authDevice(device).public_key):null;
        const observed=evidence.steps(id);
        const result={status:'accepted',id,device,sha256:artifact.sha256,tokens,expert:e.id,round:l.round,
          parent:manifest.parent,schema:manifest.schema,parameter_mask:manifest.parameter_mask??null,train_sha256:manifest.artifacts.find(a=>a.kind==='train').sha256,
          training:manifest.training,backend:manifest.backend??null,model_sha256:manifest.model_sha256,
          receipt_sha256:signed,receipt_evidence:signed?'worker_ed25519':'legacy_no_detached_signature',
          step_telemetry:{count:observed.length,status:observed.length===manifest.training.local_steps?'COMPLETE':'INCOMPLETE'},
          telemetry:Object.keys(snapshot).length?{...snapshot,supervised_tokens:tokens,source:'worker'}:null};
        const previous=db.prepare("SELECT result FROM leases WHERE run=? AND round=? AND state='accepted'").all(r.id,l.round).map(row=>decode(row.result));
        const accept=()=>{
          db.prepare("UPDATE leases SET state='accepted',result=? WHERE id=? AND state IN ('leased','expired')").run(canonicalJSON(result),id);
          const profile=manifest.memory_profile,peak=profile?.backend==='cuda'?snapshot.peak_reserved_bytes:snapshot.mlx_peak_bytes;
          if(profile&&Number.isSafeInteger(peak)&&peak>0){
            db.prepare(`INSERT INTO fusion_memory_profiles VALUES (?,?,?,?,?) ON CONFLICT(key) DO UPDATE
              SET at=excluded.at,peak=max(peak,excluded.peak)`).run(hashJSON(profile),device,now(),peak,canonicalJSON(profile));
            db.prepare('DELETE FROM fusion_memory_profiles WHERE rowid IN (SELECT rowid FROM fusion_memory_profiles ORDER BY at DESC,rowid DESC LIMIT -1 OFFSET 1024)').run();
          }
        };
        if(e.storage==='file'||manifest.parameter_mask){
          const base=registry.weightFile(round.parent);
          if(hashFile(file,{expectedBytes:artifact.bytes})!==artifact.sha256||hashFile(base)!==round.parent)fail('HASH_MISMATCH','file-backed result or parent digest mismatch');
          checkUpdateFile(base,file,e.tensors,1024,manifest.parameter_mask);
          if(e.storage==='file')registry.stageWeight(file,artifact);
          else if(registry.cas.put(fs.readFileSync(file))!==artifact.sha256)fail('HASH_MISMATCH','staged expert update changed');
          accept();
          if(previous.length+1===cfg.tasks.length){
            withTemporaryFile(output=>{
              const updates=[...previous,result].map(x=>{
                const file=registry.weightFile(x.sha256);
                if(hashFile(file)!==x.sha256)fail('HASH_MISMATCH','accepted Fusion result is corrupt');
                return {id:x.id,device:x.device,tokens:x.tokens,file,mask:x.parameter_mask};
              });
              const requiredCoverage=cfg.plan?.partition==='layers'?e.tensors.filter(t=>t.trainable).map(t=>t.name):undefined;
              const reduced=aggregateTensorFiles({base,updates,output,schema:e.tensors,minDevices:cfg.tasks.length,requiredCoverage});
              if(reduced.frozen!==round.frozen)fail('FROZEN_A_CHANGED','streamed reducer changed frozen weights');
              registry.change(e.id,'TRAINING','AGGREGATING');
              const metadata={...lineage,metrics:{total_tokens:reduced.tokens,updates:reduced.updates,algorithm:manifest.parameter_mask?'masked-fedavg':'fedavg'}};
              const final=e.storage==='file'?registry.checkpointFile(e.id,output,metadata):registry.checkpoint(e.id,fs.readFileSync(output),metadata);
              advanced(r,cfg,final);
            });
          }
          return decode(pick(id).result);
        }
        const bytes=fs.readFileSync(file);
        if(sha256(bytes)!==artifact.sha256)fail('HASH_MISMATCH','Fusion result differs from its staged artifact');
        const toUpdate=(receipt,payload)=>({id:receipt.id,device:receipt.device,tokens:receipt.tokens,round:round.id,expert:e.id,schema:round.schema,
          parent:round.parent,frozen:round.frozen,config:hashJSON({algorithm:'fedavg',config:{}}),payload,payload_sha256:receipt.sha256});
        const update=toUpdate(result,bytes),agg=receipts=>aggregateExpert({expert:e,base:registry.cas.get(round.parent),round,
          assignments:receipts.map(u=>({id:u.id,device:u.device,tokens:u.tokens,group:cfg.group})),updates:receipts});
        agg([update]);
        registry.cas.put(bytes);
        accept();
        if(previous.length+1===cfg.tasks.length){
          const combined=agg([...previous.map(p=>toUpdate(p,registry.cas.get(p.sha256))),update]);
          registry.change(e.id,'TRAINING','AGGREGATING');
          const final=registry.checkpoint(e.id,combined.payload,{...lineage,metrics:combined.metrics});
          advanced(r,cfg,final);
        }
        return decode(pick(id).result);
      });
    },
    nextEvaluation(){
      const r=db.prepare("SELECT * FROM runs WHERE status='EVALUATING' ORDER BY created LIMIT 1").get();
      if(!r)return null;
      const config=decode(r.config),expert=registry.get(r.expert);
      return {...r,config,expert,evaluation:pinOf(r,config,expert)};
    },
    evaluating(id,pin){
      const r=get(id);
      if(r?.status!=='EVALUATING')return false;
      const current=pinOf(r,decode(r.config),registry.get(r.expert));
      return pin.checkpoint===current.checkpoint&&pin.version===current.version&&pin.attempt===current.attempt;
    },
    failEvaluation(id,pin,code){
      return tx(()=>{
        const r=get(id);
        if(!r)fail('NOT_FOUND','Fusion run not found');
        assertEvaluation(r,registry.get(r.expert),decode(r.config),pin);
        mark(id,'PAUSED_EVALUATION',['TOKEN_MISMATCH','HASH_MISMATCH','NONFINITE'].includes(code)?code:'EVAL_FAILED');
      });
    },
    finishEvaluation(id,data,pin){
      return tx(()=>{
        const r=get(id);
        if(!r)fail('NOT_FOUND','Fusion run not found');
        const expert=registry.get(r.expert),cfg=decode(r.config);
        assertEvaluation(r,expert,cfg,pin);
        const expected=cfg.validationContract?.supervised_tokens,expectedOrLegacy=expected??data?.control?.tokens;
        for(const scores of [data?.control,data?.candidate]){
          if(!Number.isSafeInteger(scores?.tokens)||scores.tokens<1||scores.tokens!==expectedOrLegacy)
            fail('TOKEN_MISMATCH','Fusion Validation token count differs from the pinned split');
          if(!Number.isFinite(scores.nll_sum)||scores.nll_sum<=0)fail('NONFINITE','Fusion Validation returned invalid loss');
        }
        const parent=cfg.parentVersion?registry.get(expert.id,cfg.parentVersion).checkpoint.assessment:null;
        const references=[parent,cfg.bestValidated].filter(m=>m?.passed&&m.dataset_sha256===cfg.validation&&Number.isFinite(m.candidate_nll));
        const maxCandidate=cfg.controlled&&references.length?Math.min(...references.map(m=>m.candidate_nll))+Math.log1p(maxPerplexityGrowth):null;
        const evaluated=registry.assessExpert(expert.id,{version:expert.version,dataset_sha256:cfg.validation,
          control_nll:data.control.nll_sum/data.control.tokens,candidate_nll:data.candidate.nll_sum/data.candidate.tokens,max_candidate_nll:maxCandidate});
        const assessment=evaluated.checkpoint.assessment;
        cfg.lastEvaluated={version:evaluated.version,sha256:evaluated.checkpoint.hash,...assessment,supervised_tokens:expectedOrLegacy};
        if(!assessment.passed){
          db.prepare("UPDATE runs SET config=?,status='REJECTED_QUALITY',failure=NULL WHERE id=?").run(canonicalJSON(cfg),id);
          return {status:'REJECTED_QUALITY'};
        }
        cfg.lastAccepted={version:evaluated.version,sha256:evaluated.checkpoint.hash};
        cfg.acceptedRounds=(cfg.acceptedRounds??0)+1;
        if(!cfg.bestValidated||assessment.candidate_nll<cfg.bestValidated.candidate_nll)cfg.bestValidated=cfg.lastEvaluated;
        if(cfg.next){
          cfg.acceptedPosition=cfg.next;
          db.prepare('INSERT INTO fusion_accepted_progress_v1 VALUES (?,?,?,?)').run(expert.id,evaluated.version,cfg.next.epoch,cfg.next.index);
        }
        if(cfg.plan&&cfg.round<cfg.plan.rounds){
          let next=assignRound(evaluated,{...cfg,contract:null,round:cfg.round+1,registryHead:evaluated.version,allowWaiting:true},cfg.next);
          if(next?.controlled)try{next=sealRound(id,evaluated,next);}catch(error){
            if(error.code!=='RUNTIME_REQUIRED')throw error;
            db.prepare("UPDATE runs SET config=?,status=?,failure='NEXT_ROUND_NOT_SEALED' WHERE id=?").run(canonicalJSON(cfg),evaluated.status,id);
            return {status:evaluated.status,failure:'NEXT_ROUND_NOT_SEALED'};
          }
          if(next){
            registry.change(expert.id,evaluated.status,'TRAINING');
            db.prepare("UPDATE runs SET config=?,status='RUNNING',failure=NULL WHERE id=?").run(canonicalJSON(next),id);
            return {status:'RUNNING',round:next.round};
          }
        }
        db.prepare('UPDATE runs SET config=?,status=?,failure=NULL WHERE id=?').run(canonicalJSON(cfg),evaluated.status,id);
        return {status:evaluated.status};
      });
    },
    control(id,action){
      return tx(()=>{
        const r=get(id);
        if(!r)fail('NOT_FOUND','Fusion run not found');
        if(r.status==='EVALUATING'&&action==='pause'){
          mark(id,'PAUSED_EVALUATION');return {status:'PAUSED_EVALUATION'};
        }
        if(r.status==='PAUSED_EVALUATION'&&action==='resume'){
          const cfg=decode(r.config);
          cfg.evaluation={...pinOf(r,cfg,registry.get(r.expert)),attempt:randomUUID()};
          db.prepare("UPDATE runs SET config=?,status='EVALUATING',failure=NULL WHERE id=?").run(canonicalJSON(cfg),id);
          return {status:'EVALUATING'};
        }
        if(['EVALUATING','PAUSED_EVALUATION'].includes(r.status)&&action==='stop'){
          registry.change(r.expert,'EVALUATING','REJECTED');mark(id,'STOPPED');return {status:'STOPPED'};
        }
        if(action==='resume'&&r.status==='PAUSED'){
          if(r.failure==='LEGACY_PARENT_REPLAN')fail('STALE','stop this legacy attempt and start from the last accepted checkpoint');
          registry.change(r.expert,'PAUSED','TRAINING');mark(id,'RUNNING');return {status:'RUNNING'};
        }
        if(!['pause','stop'].includes(action)||!['PAUSED','RUNNING'].includes(r.status))fail('INVALID_TRANSITION','invalid Fusion run command');
        if(action==='pause'&&db.prepare(`SELECT 1 FROM leases l JOIN fusion_assignment_controls_v1 c ON l.id=c.id
          WHERE l.run=? AND l.state='leased' LIMIT 1`).get(id))fail('INVALID_TRANSITION','pause each live assignment at a safe boundary');
        if(r.status==='RUNNING')registry.change(r.expert,'TRAINING','PAUSED');
        for(const {id:leaseId,device} of db.prepare("SELECT id,device FROM leases WHERE run=? AND state='leased'").all(id)){
          const ctl=controls.inspect(leaseId);
          if(ctl&&!terminalControl(ctl.state))action==='pause'?controls.restart(leaseId,'RUN_LEVEL_PAUSE'):controls.command(leaseId,device,'cancel');
        }
        db.prepare("UPDATE leases SET state='cancelled' WHERE run=? AND state='leased'").run(id);
        if(action==='stop'){
          registry.change(r.expert,'PAUSED','REJECTED');
          for(const l of db.prepare("SELECT id,result FROM leases WHERE run=? AND state='accepted'").all(id))
            db.prepare("UPDATE leases SET state='cancelled',result=? WHERE id=?").run(canonicalJSON({...decode(l.result),status:'cancelled'}),l.id);
        }
        const status=action==='stop'?'STOPPED':'PAUSED';
        mark(id,status);return {status};
      });
    }
  };
}
