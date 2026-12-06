import {DatabaseSync} from 'node:sqlite';
import fs from 'node:fs';
import path from 'node:path';
import {openDB} from '../../../compute/coordinator/db.mjs';
import {createCoordinator} from '../../../compute/coordinator/coordinator.mjs';
import {openFusion} from '../../../compute/fusion/registry.mjs';
import {createFusionQueue} from '../../../compute/fusion/queue.mjs';
import {createEvaluationQueue} from '../../../compute/fusion/evaluation-queue.mjs';
import {compositionJobs} from '../../../compute/fusion/composition-jobs.mjs';
import {createStepOutbox} from '../../../compute/fusion/training-evidence.mjs';
import {createOutbox} from '../../../compute/worker/outbox.mjs';
import {newKeyPair,signJSON,verifyJSON} from '../../../compute/protocol/sign.mjs';
import {canonicalJSON,sha256} from '../../../compute/protocol/hash.mjs';

const STORES={
  coordinator:'coordinator/db/coordinator.sqlite',
  fusion:'fusion/fusion.sqlite',step_outbox:'worker/fusion-step-outbox.sqlite',
  storage_peer:'storage-peer/storage-traffic.sqlite'
};

function pragma(db,operation,value) {
  return db.prepare(`SELECT * FROM pragma_${operation}(?)`).all(value).map(row=>Object.values(row));
}

export function catalog(db) {
  const rows=db.prepare("SELECT type,name,tbl_name AS 'table',sql AS ddl FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name").all();
  return rows.map(obj=>{
    if(obj.type==='table'){
      obj.columns=pragma(db,'table_xinfo',obj.name);
      obj.foreign_keys=pragma(db,'foreign_key_list',obj.name);
      obj.indexes=pragma(db,'index_list',obj.name).sort((a,b)=>a[1]<b[1]?-1:1).map(i=>[0,...i.slice(1),pragma(db,'index_xinfo',i[1])]);
    }
    return obj;
  });
}

export function observe(root,file) {
  const store=file||'coordinator';
  const readonly=new DatabaseSync(path.join(root,STORES[store]),{readOnly:true});
  try {
    readonly.exec('PRAGMA query_only=ON; PRAGMA foreign_keys=ON;');
    return {kind:store,catalog:catalog(readonly),integrity:readonly.prepare('PRAGMA integrity_check').get().integrity_check,
      foreign_keys:readonly.prepare('PRAGMA foreign_key_check').all().length,
      sqlite_version:readonly.prepare("SELECT sqlite_version() AS version, sqlite_source_id() AS source").get()};
  } finally {readonly.close();}
}

export function trainingState(root) {
  const db=new DatabaseSync(path.join(root,STORES.fusion),{readOnly:true});
  try {
    const expert=db.prepare("SELECT version FROM experts WHERE id='expert-storage'").get();
    const current=db.prepare("SELECT epoch,cursor FROM train_positions WHERE expert='expert-storage'").get();
    const lease=db.prepare("SELECT state FROM leases WHERE id='assignment-storage'").get();
    const checkpoint=db.prepare("SELECT hash,frozen,parent FROM checkpoints WHERE version=?").get(expert.version);
    const evidence=db.prepare("SELECT sha256,envelope,public_key FROM fusion_training_receipts_v1 WHERE assignment='assignment-storage'").get();
    const receipt=evidence&&JSON.parse(evidence.envelope);
    const signature_ok=receipt?verifyJSON(evidence.public_key,receipt.record,receipt.signature):null;
    return {expert:expert.version,cursor:current?.cursor??null,epoch:current?.epoch??null,checkpoint:checkpoint.hash,
      frozen:checkpoint.frozen,parent:checkpoint.parent,lease:lease.state,receipt_sha256:evidence?.sha256??null,
      envelope:receipt?evidence.envelope:null,signature_ok,
      effect_count:db.prepare("SELECT count(*) AS n FROM checkpoints WHERE expert='expert-storage' AND version>1").get().n};
  } finally {db.close();}
}

function seed(root) {
  for(const file of Object.values(STORES)) fs.mkdirSync(path.dirname(path.join(root,file)),{recursive:true});
  const now=()=>10;
  const coord=createCoordinator({dir:path.join(root,'coordinator'),now});
  const db=coord.db;
  const reg=openFusion(path.join(root,'fusion'));
  createFusionQueue(reg,{now,devices:()=>[]});
  createEvaluationQueue(reg,{now,devices:()=>[],authDevice:()=>null});
  compositionJobs(reg,now);
  const steps=createStepOutbox(path.join(root,STORES.step_outbox));
  const peer=new DatabaseSync(path.join(root,STORES.storage_peer));
  try{
    peer.exec("PRAGMA busy_timeout=2000; PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS traffic(id INTEGER PRIMARY KEY CHECK(id=1),day TEXT NOT NULL,bytes INTEGER NOT NULL)");
    peer.prepare("INSERT INTO traffic VALUES(1,'1970-01-01',4)").run();
    const key=newKeyPair(), peerKey=newKeyPair();
    const device='dev-alpha', expert='expert-storage', assignment='assignment-storage';
    db.prepare("INSERT INTO devices(id,public_key,alias,state,created_at,approved_at,session_id) VALUES(?,?,?,'active',0,0,'ses-alpha')").run(device,key.publicKey,'Устройство');
    db.prepare("INSERT INTO devices(id,public_key,alias,state,created_at,session_id) VALUES(?,?,?,'active',0,'ses-beta')").run('dev-beta',peerKey.publicKey,'Other');
    const parent=fs.readFileSync(path.join(root,'parent.safetensors'));
    const sample=JSON.parse(fs.readFileSync(path.join(root,'sample.json'),'utf8'));
    const frozen=sample.find(r=>r.name==='parent').frozen, parentHash=reg.cas.put(parent);
    const payload=fs.readFileSync(path.join(root,'candidate.safetensors'));
    const expected=sha256(payload);
    reg.db.prepare("INSERT INTO experts VALUES(?,?,'VALIDATED',1)").run(expert,'{}');
    reg.db.prepare("INSERT INTO checkpoints VALUES(?,1,?,?,NULL,NULL,0)").run(expert,parentHash,frozen);
    reg.db.prepare("INSERT INTO fusion_accepted_progress_v1 VALUES(?,1,0,4)").run(expert);
    reg.db.prepare("INSERT INTO train_positions VALUES(?,0,4)").run(expert);
    reg.db.prepare("INSERT INTO runs(id,expert,config,status,created) VALUES('run-storage',?,'{}','RUNNING',0)").run(expert);
    reg.db.prepare("INSERT INTO leases(id,run,slot,device,expiry,state,manifest) VALUES(?,'run-storage',0,?,10000,'leased','{}')").run(assignment,device);
    steps.add(assignment,{step:1,loss:1.75,supervised_tokens:425});
    const record={format:'kvalah-fusion-training-receipt/1',status:'UPDATE_READY',assignment_id:assignment,device_id:device,
      parent_sha256:parentHash,update_sha256:expected,frozen_unchanged:true,steps:4,supervised_tokens:425};
    const receipt={record,signature:signJSON(key.privateKey,record)};
    fs.writeFileSync(path.join(root,'candidate.json'),JSON.stringify({expert,device,parent:parentHash,frozen,envelope:canonicalJSON(receipt),public_key:key.publicKey}));
    const task={task_id:assignment,lease_id:assignment};
    const outboxKey=sha256(['kc2-update',assignment,assignment,expected].join('|'));
    const metadata={key:outboxKey,task,payload_sha256:expected,bytes:payload.length,meta:{worker_receipt:receipt},created_at:1,attempts:0,state:'pending'};
    fs.writeFileSync(path.join(root,'outbox-input.json'),JSON.stringify(metadata));
    db.prepare("INSERT INTO experiments(id,run_id,name,config,config_hash,state,created_at,initial_hash) VALUES('exp1','run1','Synthetic','{}',?,'RUNNING',0,?)").run(expected,parentHash);
    db.prepare("INSERT INTO rounds(experiment_id,idx,attempt,state,parent_hash,opened_at,deadline_at) VALUES('exp1',0,1,'OPEN',?,1,10000)").run(parentHash);
    db.prepare("INSERT INTO assignments(id,experiment_id,round_idx,round_attempt,slot,rows_sha,row_ids,expected_tokens,mask_checksum,state) VALUES('slot-storage','exp1',0,1,0,?,'[4,5,6,7]',425,?,'leased')").run(expected,expected);
    db.prepare("INSERT INTO tasks(task_id,lease_id,attempt,assignment_id,device_id,state,leased_at,lease_expires_at,manifest) VALUES('task-storage','lease-storage',1,'slot-storage',?,'leased',1,10000,?)")
      .run(device,JSON.stringify({round_deadline_at:10000,experiment_id:'exp1',round:0,round_attempt:1}));
    return {outbox_key:outboxKey,parent:parentHash,candidate:expected,frozen};
  } finally {
    peer.close();steps.close();reg.db.close();db.close();
  }
}

if (process.argv[1]?.endsWith('oracle.mjs')) {
  const [, , command, suppliedRoot, ...rest]=process.argv;
  const root=fs.realpathSync.native(suppliedRoot);
  let result;
  if(command==='seed')result=seed(root);
  else if(command==='observe')result=Object.keys(STORES).map(store=>observe(root,store));
  else if(command==='hold'){
    const db=openDB(path.join(root,STORES.coordinator));
    const stop=path.join(root,'stop-node-fixture');
    console.log(JSON.stringify({ready:true,locking:db.prepare('PRAGMA locking_mode').get().locking_mode,
      journal:db.prepare('PRAGMA journal_mode').get().journal_mode}));
    const until=performance.now()+30000;
    while(!fs.existsSync(stop)&&performance.now()<until) await new Promise(resolve=>setTimeout(resolve,25));
    db.close();
    result={closed:true};
  } else if(command==='legacy-check'){
    const db=openDB(path.join(root,STORES.coordinator));
    db.prepare("INSERT OR REPLACE INTO meta VALUES('legacy_test','wrote')").run();
    db.close();result={wrote:true};
  } else if(command==='use-nonce') {
    const coord=createCoordinator({dir:path.join(root,'coordinator'),now:()=>Number(rest[0])});
    try{ coord.useNonce(rest[1],'dev-alpha',241000);result={used:true}; }
    catch(e){result={error:e.code};}
    finally{coord.db.close();}
  } else if(command==='part'){
    const coord=createCoordinator({dir:path.join(root,'coordinator'),now:()=>25});
    try{
      const content=fs.readFileSync(path.join(root,'chunk-fixture.safetensors'));
      const size=256*1024;
      const part=content.subarray(0,size);
      result=coord.transfer.put('dev-alpha','update-storage',0,sha256(part),part,'ses-alpha');
    } finally{coord.close();}
  } else if(command==='write-outbox'){
    const entry=JSON.parse(fs.readFileSync(path.join(root,'outbox-input.json'),'utf8'));
    const outbox=createOutbox(path.join(root,'worker/outbox'),{now:()=>1});
    const output=outbox.put(entry.task,fs.readFileSync(path.join(root,'candidate.safetensors')),entry.meta);
    result={key:output.key,state:output.state};
  } else if(command==='read-outbox'){
    const outbox=createOutbox(path.join(root,'worker/outbox'));
    result=outbox.all().map(e=>({key:e.key,state:e.state,sha256:sha256(outbox.bytes(e.key)),pending:outbox.pending().length}));
  } else if(command==='training')result=trainingState(root);
  else throw Error('unknown isolated oracle command');
  console.log(JSON.stringify(result));
}
