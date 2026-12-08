import {randomUUID} from 'node:crypto';
import {canonicalJSON,hashJSON,isHex64} from '../protocol/hash.mjs';
import {fail} from '../protocol/errors.mjs';
import {verifyJSON} from '../protocol/sign.mjs';
import {readStoredPart} from './stream.mjs';
import {createAssignmentControls,terminalControl} from './assignment-control.mjs';
import {assertLoadedRuntime} from './runtime-evidence.mjs';
import {checkEvaluationAssignment,evaluationAdmission,evaluationProgress,evaluationRowsHash,evaluationSplit,EVALUATION_VERSION,
  normalizeEvaluationReceipt,verifyEvaluationCalibration} from './evaluation-protocol.mjs';

const LEASE_MS=90*1000;
const DEADLINE_MS=2*3600000;
const MAX_ATTEMPTS=3;
const parse=value=>value==null?null:JSON.parse(value);

export function createEvaluationQueue(registry,{now=Date.now,devices,authDevice,trainingBusy=()=>false}){
  const {db,transaction}=registry;
  const controls=createAssignmentControls(db,now);
  db.exec(`
    CREATE TABLE IF NOT EXISTS fusion_evaluation_runs_v1 (
      id TEXT PRIMARY KEY, device TEXT NOT NULL, config TEXT NOT NULL, status TEXT NOT NULL,
      created INTEGER NOT NULL, assignment TEXT, updated INTEGER NOT NULL, reason TEXT, result TEXT
    );
    CREATE INDEX IF NOT EXISTS fusion_evaluation_runs_by_device_v1 ON fusion_evaluation_runs_v1(device,status,created);
    CREATE TABLE IF NOT EXISTS fusion_evaluation_leases_v1 (
      id TEXT PRIMARY KEY, run TEXT NOT NULL REFERENCES fusion_evaluation_runs_v1(id), device TEXT NOT NULL,
      session TEXT NOT NULL, status TEXT NOT NULL, expiry INTEGER NOT NULL, deadline INTEGER NOT NULL,
      envelope TEXT NOT NULL, progress TEXT, receipt_sha256 TEXT, receipt TEXT
    );
    CREATE UNIQUE INDEX IF NOT EXISTS fusion_evaluation_one_lease_v1 ON fusion_evaluation_leases_v1(device) WHERE status='LEASED';
    CREATE INDEX IF NOT EXISTS fusion_evaluation_leases_by_run_v1 ON fusion_evaluation_leases_v1(run);
    CREATE TABLE IF NOT EXISTS fusion_evaluation_calibrations_v1 (
      id TEXT PRIMARY KEY, profile_key TEXT NOT NULL, device TEXT NOT NULL, envelope TEXT NOT NULL, created INTEGER NOT NULL,
      trusted_at INTEGER, assignment TEXT NOT NULL REFERENCES fusion_evaluation_leases_v1(id)
    );
    CREATE INDEX IF NOT EXISTS fusion_evaluation_calibration_profile_v1 ON fusion_evaluation_calibrations_v1(profile_key,created);
    CREATE TABLE IF NOT EXISTS fusion_remote_test_results_v1 (
      run TEXT PRIMARY KEY REFERENCES fusion_evaluation_runs_v1(id), result TEXT NOT NULL
    );
  `);
  const findRun=id=>db.prepare('SELECT * FROM fusion_evaluation_runs_v1 WHERE id=?').get(id);
  const findLease=id=>db.prepare('SELECT * FROM fusion_evaluation_leases_v1 WHERE id=?').get(id);
  const findDevice=id=>devices().find(d=>d.id===id);
  const activeDevice=(id,session)=>{
    const device=authDevice(id);
    if(!device.session_id)fail('SESSION_REQUIRED','start a session before evaluation');
    if(device.session_id!==session)fail('SESSION_SUPERSEDED','evaluation requires the current Worker session');
    return device;
  };
  function calibration(f){
    if(f.operation==='preflight')return null;
    const key=hashJSON(f.memory_profile);
    for(const row of db.prepare(`SELECT envelope FROM fusion_evaluation_calibrations_v1
        WHERE profile_key=? AND trusted_at IS NOT NULL ORDER BY created DESC`).all(key)){
      const envelope=parse(row.envelope);
      if(envelope.record.expires_at<=now())continue;
      const verified=verifyEvaluationCalibration(envelope,{device:f.device_id,publicKey:authDevice(f.device_id).public_key,at:now()});
      if(verified.profile_key===key)return verified.record;
    }
    return null;
  }
  function active(id){
    return !!db.prepare(`SELECT id FROM fusion_evaluation_leases_v1 WHERE device=? AND status='LEASED' AND expiry>?`).get(id,now());
  }
  function assess(f,availableBytes=null,{ownLease=false}={}){
    const device=findDevice(f.device_id);
    const trusted=device?.state==='active'?calibration(f):null;
    return evaluationAdmission(f,device,{calibration:trusted,busy:!ownLease&&active(f.device_id)||trainingBusy(f.device_id),availableBytes});
  }
  function setRun(id,status,reason=null){
    db.prepare('UPDATE fusion_evaluation_runs_v1 SET status=?,reason=?,updated=? WHERE id=?').run(status,reason,now(),id);
  }
  function releaseLease(lease,status,reason,retry){
    db.prepare('UPDATE fusion_evaluation_leases_v1 SET status=? WHERE id=?').run(status,lease.id);
    const attempts=db.prepare('SELECT count(*) AS n FROM fusion_evaluation_leases_v1 WHERE run=?').get(lease.run).n;
    setRun(lease.run,retry&&attempts<MAX_ATTEMPTS?'QUEUED':status==='RESTART_REQUIRED'?'RESTART_REQUIRED':'FAILED',reason);
  }
  function expire(){
    const leases=db.prepare(`SELECT l.* FROM fusion_evaluation_leases_v1 l LEFT JOIN fusion_assignment_controls_v1 c ON c.id=l.id
      WHERE l.status='LEASED' AND (l.expiry<=? OR c.hold_until<=?)`).all(now(),now());
    for(const lease of leases){
      if(controls.restart(lease.id,'LEASE_EXPIRED'))releaseLease(lease,'RESTART_REQUIRED','LEASE_EXPIRED',false);
      else releaseLease(lease,'EXPIRED','LEASE_EXPIRED',true);
    }
  }
  function own(device,id,session,{terminal=false}={}){
    const registered=activeDevice(device,session),lease=findLease(id);
    if(!lease||lease.device!==device)fail('NOT_OWNER','evaluation assignment is unavailable for this Worker');
    if(terminal&&lease.status==='COMPLETE')return {lease,registered};
    if(lease.status==='CANCELLED'||terminalControl(controls.inspect(id)?.state))fail('STALE','evaluation assignment was terminated');
    if(lease.status!=='LEASED'||lease.expiry<=now())fail('LEASE_EXPIRED','evaluation lease expired');
    if(lease.session!==session&&!terminal)fail('STALE','evaluation requires its original Worker session');
    return {lease,registered};
  }
  function describe(row){
    const config=parse(row.config);
    const lease=row.assignment?findLease(row.assignment):null;
    const decision=row.status==='QUEUED'?assess(config):null;
    const issued=lease?parse(lease.envelope).manifest.memory_requirements:null;
    const testResult=evaluationSplit(config)==='test'&&config.operation==='evaluate'?
      db.prepare('SELECT result FROM fusion_remote_test_results_v1 WHERE run=?').get(row.id)?.result:null;
    return {id:row.id,status:row.status,reason:row.reason,created_at:row.created,updated_at:row.updated,assignment_id:row.assignment,
      ...config,split:evaluationSplit(config),admission:decision??(issued?{code:null,required:issued}:null),progress:parse(lease?.progress),control:lease?controls.inspect(lease.id):null,
      lease_expires_at:lease?.expiry??null,result:parse(testResult??row.result)};
  }
  return {
    tick(){transaction(expire);},
    active,
    preview:assess,
    start(config){
      const id=randomUUID();
      return transaction(()=>{
        const decision=assess(config);
        if(decision.code)fail('PREFLIGHT_FAILED','evaluation admission denied',decision);
        db.prepare(`INSERT INTO fusion_evaluation_runs_v1(id,device,config,status,created,updated)
          VALUES (?,?,?,'QUEUED',?,?)`).run(id,config.device_id,canonicalJSON({...config,worker_signing_key:authDevice(config.device_id).public_key}),now(),now());
        return describe(findRun(id));
      });
    },
    list:()=>transaction(()=>{
      expire();
      return db.prepare('SELECT * FROM fusion_evaluation_runs_v1 ORDER BY created DESC, rowid DESC LIMIT 60').all().map(describe);
    }),
    export(id){
      const run=findRun(id);
      if(!run)fail('NOT_FOUND','evaluation run does not exist');
      const leases=db.prepare('SELECT * FROM fusion_evaluation_leases_v1 WHERE run=? ORDER BY rowid').all(id);
      return {format:'kvalah-fusion-evaluation-evidence/1',run:describe(run),coordinator_signing_key:registry.publicKey,
        worker_signing_key:parse(run.config).worker_signing_key,
        attempts:leases.map(l=>({assignment:parse(l.envelope),status:l.status,receipt_sha256:l.receipt_sha256,receipt:parse(l.receipt)}))};
    },
    cancel(id){
      return transaction(()=>{
        const row=findRun(id);
        if(!row)fail('NOT_FOUND','evaluation run does not exist');
        if(row.status==='CANCELLED')return describe(row);
        if(!['QUEUED','RUNNING'].includes(row.status))fail('CONFLICT','evaluation run has already finished');
        const control=row.assignment&&controls.inspect(row.assignment);
        if(control&&!terminalControl(control.state))controls.command(control.id,row.device,'cancel');
        db.prepare(`UPDATE fusion_evaluation_leases_v1 SET status='CANCELLED' WHERE run=? AND status='LEASED'`).run(id);
        setRun(id,'CANCELLED','ADMIN_CANCELLED');
        return describe(findRun(id));
      });
    },
    controlAssignment(id,device,action){
      return transaction(()=>{
        const lease=findLease(id);
        if(!lease||lease.device!==device)fail('NOT_OWNER','control requires the assigned evaluation worker');
        const current=controls.inspect(id);
        if(terminalControl(current?.state)&&action==='cancel')return current;
        own(device,id,lease.session);
        const result=controls.command(id,device,action);
        if(result.state==='CANCELLED'){
          db.prepare("UPDATE fusion_evaluation_leases_v1 SET status='CANCELLED' WHERE id=?").run(id);
          setRun(lease.run,'CANCELLED','ADMIN_CANCELLED');
        }
        return result;
      });
    },
    claim(device,input){
      const d=activeDevice(device,input.session_id);
      if(input.protocol_version!==EVALUATION_VERSION||input.consent!==true)return {task:null};
      const snapshot=findDevice(device);
      if(snapshot?.capabilities?.fusion_evaluation_v1!==true)return {task:null};
      const ids=input.calibration_ids;
      if(ids!==undefined&&(!Array.isArray(ids)||ids.length>16||!ids.every(isHex64)))
        fail('INVALID_SCHEMA','invalid Evaluation preflight identities');
      return transaction(()=>{
        const response=value=>{
          if(!ids)return value;
          const query=db.prepare('SELECT envelope FROM fusion_evaluation_calibrations_v1 WHERE id=? AND device=? AND trusted_at>0 AND trusted_at<=?');
          const approved=ids.filter(id=>{
            const row=query.get(id,device,now());
            if(!row)return false;
            const proof=parse(row.envelope);
            if(proof.record.expires_at<=now())return false;
            const checked=verifyEvaluationCalibration(proof,{device,publicKey:d.public_key,at:now()});
            return checked.id===id&&hashJSON(checked.record.profile.hardware??null)===hashJSON(snapshot.capabilities.evaluation_hardware??null);
          });
          return {...value,approved_calibration_ids:approved};
        };
        expire();
        const old=db.prepare(`SELECT * FROM fusion_evaluation_leases_v1 WHERE device=? AND status='LEASED'`).get(device);
        if(old){
          if(old.session===d.session_id)return response({task:null});
          if(controls.restart(old.id,'SESSION_SUPERSEDED'))releaseLease(old,'RESTART_REQUIRED','SESSION_SUPERSEDED',false);
          else releaseLease(old,'EXPIRED','SESSION_SUPERSEDED',true);
        }
        const row=db.prepare(`SELECT * FROM fusion_evaluation_runs_v1 WHERE device=? AND status='QUEUED'
          ORDER BY CASE WHEN ? AND json_extract(config,'$.operation')='preflight' THEN 0 ELSE 1 END,created,rowid LIMIT 1`).get(device,ids?1:0);
        if(!row)return response({task:null});
        const config=parse(row.config);
        if(config.backend!==input.backend||config.model_sha256!==input.model_sha256)return response({task:null,decision:{code:'MODEL_DIGEST_MISMATCH'}});
        if(input.evaluation_context!==undefined&&config.context!==input.evaluation_context)return response({task:null,decision:{code:'CONTEXT_UNSUPPORTED'}});
        const decision=assess(config,input.available_bytes);
        if(decision.code)return response({task:null,decision});
        if(ids&&config.operation==='evaluate'&&!ids.includes(decision.required.calibration_id))
          return response({task:null,decision:{code:'EVALUATION_PREFLIGHT_REQUIRED'}});
        const id=randomUUID(),at=now(),expiry=at+LEASE_MS,expiration=at+DEADLINE_MS;
        const f={...config,kind:'evaluation-only',protocol_version:EVALUATION_VERSION,assignment_id:id,evaluation_id:row.id,
          lease_expires_at:expiry,expiration,memory_requirements:decision.required};
        checkEvaluationAssignment(f,{device,backend:input.backend,model:input.model_sha256,runtime:snapshot.capabilities.runtime,at});
        const envelope=registry.signed(f);
        db.prepare(`INSERT INTO fusion_evaluation_leases_v1(id,run,device,session,status,expiry,deadline,envelope,progress)
          VALUES (?,?,?,?,'LEASED',?,?,?,?)`).run(id,row.id,device,d.session_id,expiry,expiration,canonicalJSON(envelope),
          canonicalJSON({phase:'DOWNLOADING',rows:0,pass:null}));
        if(f.runtime_evidence)controls.create(id,device,'evaluation');
        db.prepare(`UPDATE fusion_evaluation_runs_v1 SET status='RUNNING',assignment=?,reason=NULL,updated=? WHERE id=?`).run(id,at,row.id);
        return response({task:envelope,public_key:registry.publicKey});
      });
    },
    status(device,id,session){
      return transaction(()=>{
        const registered=activeDevice(device,session);
        let lease=findLease(id);
        if(!lease||lease.device!==device)fail('NOT_OWNER','evaluation assignment is unavailable for this Worker');
        if(lease.status==='LEASED'&&(lease.expiry<=now()||controls.inspect(id)?.state==='RESTART_REQUIRED')){
          expire();
          lease=findLease(id);
        }
        const status={assignment_id:id,evaluation_id:lease.run,receipt_sha256:lease.receipt_sha256,status:lease.status};
        if(lease.status==='RESTART_REQUIRED'){
          const control=controls.inspect(id);
          const f=parse(lease.envelope).manifest;
          if(control?.device!==device||control.kind!=='evaluation'||control.state!=='RESTART_REQUIRED'||!Number.isSafeInteger(control.revision)||control.revision<1)
            fail('HASH_MISMATCH','missing evaluation restart record');
          if(f.assignment_id!==id||f.evaluation_id!==lease.run||f.device_id!==device||f.worker_signing_key!==registered.public_key||lease.receipt_sha256!==null)
            fail('CONFLICT','evaluation restart scope has changed');
          status.retirement=registry.signed({kind:'evaluation-retirement/v1',status:'RESTART_REQUIRED',
            device_id:device,session_id:session,assignment_id:id,evaluation_id:lease.run,control_revision:control.revision,
            assignment_sha256:hashJSON(f),assignment_generation:f.lease_expires_at});
        }
        return status;
      });
    },
    renew(device,id,input){
      return transaction(()=>{
      const saved=findLease(id),control=saved?.device===device&&saved.session===input.session_id?controls.inspect(id):null;
      if(terminalControl(control?.state)){activeDevice(device,input.session_id);return {expires:saved.expiry,control};}
      const {lease}=own(device,id,input.session_id);
      const f=parse(lease.envelope).manifest,progress=evaluationProgress(f,input);
      if(hashJSON(f.evaluation_hardware??null)!==hashJSON(findDevice(device)?.capabilities?.evaluation_hardware??null))
        fail('RUNTIME_MISMATCH','evaluation hardware changed during lease');
      const old=parse(lease.progress);
      const expires=Math.min(now()+LEASE_MS,lease.deadline);
      db.prepare('UPDATE fusion_evaluation_leases_v1 SET expiry=?,progress=? WHERE id=?')
        .run(expires,canonicalJSON(progress.rows<old.rows?old:progress),id);
      const decision=controls.boundary(id,input.boundary,()=>assess(f,null,{ownLease:true}).code);
      return {expires,control:decision??undefined};
      });
    },
    release(device,id,input){
      return transaction(()=>{
        const {lease}=own(device,id,input.session_id);
        const reason=typeof input.reason==='string'?input.reason.slice(0,100):'WORKER_STOPPED';
        if(controls.restart(id,reason))releaseLease(lease,'RESTART_REQUIRED',reason,false);
        else releaseLease(lease,'RELEASED',reason,['WORKER_STOPPED','UNAVAILABLE','RESOURCE_POLICY_BLOCKED','TELEMETRY_STALE',
          'INSUFFICIENT_VRAM','INSUFFICIENT_RAM','TRAFFIC_CAP'].includes(reason));
        return {status:findRun(lease.run).status};
      });
    },
    part(device,id,hash,session){
      const {lease}=own(device,id,session);
      for(const artifact of parse(lease.envelope).manifest.artifacts){
        const index=artifact.parts.findIndex(p=>p.sha256===hash);
        if(index>=0){
          const file=artifact.kind==='checkpoint'?registry.weightFile(artifact.sha256):registry.cas.file(artifact.sha256);
          return readStoredPart(file,artifact,index);
        }
      }
      fail('FORBIDDEN_SCOPE','part is outside this evaluation assignment');
    },
    receipt(device,id,input){
      return transaction(()=>{
        const {lease,registered}=own(device,id,input.session_id,{terminal:true});
        const envelope=input.envelope,r=envelope?.record;
        if(!r||!verifyJSON(registered.public_key,r,envelope.signature))fail('BAD_SIGNATURE','evaluation receipt signature is invalid');
        const digest=hashJSON(envelope);
        if(lease.status==='COMPLETE'){
          if(lease.receipt_sha256!==digest)fail('DUPLICATE_DIFFERENT','evaluation receipt does not match the committed receipt');
          return {status:'COMPLETE',assignment_id:id,evaluation_id:lease.run,receipt_sha256:digest};
        }
        const f=parse(lease.envelope).manifest;
        let result;
        if(f.operation==='preflight'){
          if(r.assignment_id!==id||r.evaluation_id!==lease.run||hashJSON(r.profile)!==hashJSON(f.memory_profile))
            fail('INVALID_SCHEMA','measurement does not match the evaluation preflight');
          if(f.runtime_evidence){
            if(r.split!==evaluationSplit(f)||r.rows_sha256!==evaluationRowsHash(f))fail('INVALID_SCHEMA','evaluation calibration split differs from its assignment');
            assertLoadedRuntime(r.runtime_evidence,f.runtime_evidence);
          }
          const checked=verifyEvaluationCalibration(envelope,{device,publicKey:registered.public_key,at:now()});
          db.prepare(`INSERT OR IGNORE INTO fusion_evaluation_calibrations_v1(id,profile_key,device,envelope,created,assignment)
            VALUES (?,?,?,?,?,?)`).run(checked.id,checked.profile_key,device,canonicalJSON(envelope),now(),id);
          result={status:'CALIBRATED',calibration_id:checked.id,samples:r.samples};
        }else result=normalizeEvaluationReceipt(f,r);
        db.prepare(`UPDATE fusion_evaluation_leases_v1 SET status='COMPLETE',receipt_sha256=?,receipt=? WHERE id=?`).run(digest,canonicalJSON(envelope),id);
        const heldOut=f.operation==='evaluate'&&evaluationSplit(f)==='test';
        if(heldOut)db.prepare('INSERT INTO fusion_remote_test_results_v1 VALUES (?,?)').run(lease.run,canonicalJSON(result));
        db.prepare(`UPDATE fusion_evaluation_runs_v1 SET status='COMPLETE',result=?,reason=NULL,updated=? WHERE id=?`)
          .run(heldOut?null:canonicalJSON(result),now(),lease.run);
        return {status:'COMPLETE',assignment_id:id,evaluation_id:lease.run,receipt_sha256:digest};
      });
    },
    calibrations(){
      return db.prepare('SELECT * FROM fusion_evaluation_calibrations_v1 ORDER BY created DESC LIMIT 60').all().map(r=>
        ({...parse(r.envelope),id:r.id,profile_key:r.profile_key,assignment_id:r.assignment,trusted_at:r.trusted_at}));
    },
    trust(id,trusted){
      if(typeof trusted!=='boolean')fail('INVALID_SCHEMA','choose whether to trust the calibration');
      return transaction(()=>{
        const found=db.prepare('SELECT * FROM fusion_evaluation_calibrations_v1 WHERE id=?').get(id);
        if(!found)fail('NOT_FOUND','evaluation calibration not found');
        if(trusted)verifyEvaluationCalibration(parse(found.envelope),{device:found.device,publicKey:authDevice(found.device).public_key,at:now()});
        const timestamp=trusted?(found.trusted_at??now()):null;
        db.prepare('UPDATE fusion_evaluation_calibrations_v1 SET trusted_at=? WHERE id=?').run(timestamp,id);
        return {id,trusted_at:timestamp};
      });
    }
  };
}
