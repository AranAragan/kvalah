import {DatabaseSync} from 'node:sqlite';
import {canonicalJSON,hashJSON} from '../protocol/hash.mjs';
import {fail} from '../protocol/errors.mjs';
import {verifyJSON} from '../protocol/sign.mjs';
import {assertLoadedRuntime} from './runtime-evidence.mjs';

export const STEP_BATCH=32;
const MAX_PENDING_STEPS=4096;
const metricKeys=['compute_ms','download_ms','wall_ms','model_load_ms','peak_allocated_bytes','peak_reserved_bytes','mlx_peak_bytes','physical_footprint_bytes',
  'grad_norm_before_clip','grad_norm_after_clip','optimizer_state_bytes'];
export function measuredTrainingMetrics(input){
  return Object.fromEntries(metricKeys.filter(k=>Number.isFinite(input?.[k])&&input[k]>=0&&input[k]<=Number.MAX_SAFE_INTEGER).map(k=>[k,input[k]]));
}

function stepRecord(value,limit){
  if(!Number.isSafeInteger(value?.step)||value.step<1||value.step>limit||!Number.isFinite(value.loss)||value.loss<0||
    !Number.isSafeInteger(value.supervised_tokens)||value.supervised_tokens<1)fail('INVALID_SCHEMA','invalid Fusion step observation');
  return {step:value.step,loss:value.loss,supervised_tokens:value.supervised_tokens,...measuredTrainingMetrics(value)};
}

export function createStepOutbox(file){
  const db=new DatabaseSync(file);
  db.exec(`CREATE TABLE IF NOT EXISTS steps (assignment TEXT NOT NULL,step INTEGER NOT NULL,record TEXT NOT NULL,PRIMARY KEY(assignment,step))`);
  const remove=db.prepare('DELETE FROM steps WHERE assignment=? AND step=?');
  return {
    close:()=>db.close(),
    add(id,step){
      const value=stepRecord(step,Number.MAX_SAFE_INTEGER);
      if(db.prepare('SELECT count(*) AS n FROM steps').get().n>=MAX_PENDING_STEPS)return false;
      db.prepare('INSERT OR IGNORE INTO steps VALUES (?,?,?)').run(id,value.step,canonicalJSON(value));
      return true;
    },
    batch:id=>db.prepare('SELECT record FROM steps WHERE assignment=? ORDER BY step LIMIT ?').all(id,STEP_BATCH).map(r=>JSON.parse(r.record)),
    ack(id,sent,acks){
      if(!Array.isArray(acks))return;
      const allowed=new Set(sent.map(s=>s.step));
      for(const step of acks)if(allowed.has(step))remove.run(id,step);
    },
    forget:id=>db.prepare('DELETE FROM steps WHERE assignment=?').run(id),
  };
}

export function createTrainingEvidence(db){
  db.exec(`CREATE TABLE IF NOT EXISTS fusion_step_telemetry_v1 (assignment TEXT NOT NULL,step INTEGER NOT NULL,record TEXT NOT NULL,PRIMARY KEY(assignment,step));
    CREATE TABLE IF NOT EXISTS fusion_training_receipts_v1 (assignment TEXT PRIMARY KEY,sha256 TEXT NOT NULL,envelope TEXT NOT NULL,public_key TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS fusion_training_calibration_signatures_v1 (id TEXT PRIMARY KEY,envelope TEXT NOT NULL,public_key TEXT NOT NULL);`);
  const status=id=>db.prepare('SELECT sha256 FROM fusion_training_receipts_v1 WHERE assignment=?').get(id)?.sha256??null;
  const steps=id=>db.prepare('SELECT record FROM fusion_step_telemetry_v1 WHERE assignment=? ORDER BY step').all(id).map(r=>JSON.parse(r.record));
  return {
    status,steps,
    receive(id,manifest,batch){
      if(!Array.isArray(batch)||batch.length>STEP_BATCH)fail('INVALID_SCHEMA','invalid Fusion step telemetry batch');
      const acks=[];
      for(const input of batch){
        const step=stepRecord(input,manifest.training.local_steps),record=canonicalJSON(step);
        const previous=db.prepare('SELECT record FROM fusion_step_telemetry_v1 WHERE assignment=? AND step=?').get(id,step.step);
        if(previous&&previous.record!==record)fail('DUPLICATE_DIFFERENT','completed step telemetry differs from the original');
        if(!previous)db.prepare('INSERT INTO fusion_step_telemetry_v1 VALUES (?,?,?)').run(id,step.step,record);
        acks.push(step.step);
      }
      return acks;
    },
    accept(manifest,envelope,sha,tokens,publicKey){
      const r=envelope?.record;
      if(!r||!verifyJSON(publicKey,r,envelope.signature))fail('BAD_SIGNATURE','training receipt signature is invalid');
      if(r?.format!=='kvalah-fusion-training-receipt/1'||r.assignment_id!==manifest.id||r.device_id!==manifest.device||
        r.parent_sha256!==manifest.parent||r.train_sha256!==manifest.artifacts.find(a=>a.kind==='train')?.sha256||
        r.round_contract_sha256!==(manifest.round_contract_sha256??null)||r.update_sha256!==sha||r.supervised_tokens!==tokens||
        r.steps!==manifest.training.local_steps||r.status!=='UPDATE_READY'||r.frozen_unchanged!==true||
        !r.metrics||Array.isArray(r.metrics)||hashJSON(r.metrics)!==hashJSON(measuredTrainingMetrics(r.metrics))||
        !Array.isArray(r.governor_events)||r.governor_events.length>128||r.governor_events.some(e=>
          !['paused','resumed','throttled'].includes(e?.kind)||typeof e.reason!=='string'||e.reason.length>100||!Number.isFinite(e.at_ms)||e.at_ms<0))
        fail('INVALID_SCHEMA','training receipt differs from its assignment or update');
      assertLoadedRuntime(r.runtime,manifest.runtime_evidence);
      const digest=hashJSON(envelope);
      db.prepare('INSERT INTO fusion_training_receipts_v1 VALUES (?,?,?,?)').run(manifest.id,digest,canonicalJSON(envelope),publicKey);
      return digest;
    },
    export(id){
      const row=db.prepare('SELECT sha256,envelope,public_key FROM fusion_training_receipts_v1 WHERE assignment=?').get(id);
      return {evidence:row?'worker_ed25519':'legacy_no_detached_signature',receipt_sha256:row?.sha256??null,
        worker_signing_key:row?.public_key??null,receipt:row?JSON.parse(row.envelope):null,steps:steps(id)};
    },
    saveCalibration(id,envelope,key){
      db.prepare('INSERT OR IGNORE INTO fusion_training_calibration_signatures_v1 VALUES (?,?,?)').run(id,canonicalJSON(envelope),key);
    },
    calibration(id){
      const row=db.prepare('SELECT envelope,public_key FROM fusion_training_calibration_signatures_v1 WHERE id=?').get(id);
      return row?{envelope:JSON.parse(row.envelope),worker_signing_key:row.public_key}:null;
    }
  };
}
