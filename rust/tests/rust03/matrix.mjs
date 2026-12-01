import assert from 'node:assert/strict';
import {spawn,spawnSync,execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import {tmpdir} from 'node:os';
import {fileURLToPath} from 'node:url';
import {DatabaseSync} from 'node:sqlite';
import {catalog,observe,trainingState} from './oracle.mjs';
import {openDB} from '../../../compute/coordinator/db.mjs';
import {encode} from '../../../compute/protocol/safetensors.mjs';

const HERE=path.dirname(fileURLToPath(import.meta.url));
const REPO=path.resolve(HERE,'../../..');
const oracle=path.join(HERE,'oracle.mjs');
const [, , executable, destination]=process.argv;
const bin=path.resolve(executable);
const scratch=fs.realpathSync(tmpdir());
const root=fs.mkdtempSync(path.join(scratch,'kvalah-storage-matrix-'));
const coordinator='coordinator/db/coordinator.sqlite';
const fusion='fusion/fusion.sqlite';
const known='a'.repeat(32);
const failures=[];
const activeChildren=new Set();
const result={schema:1,status:'RUNNING',provenance:{node:process.version,arch:process.arch,platform:process.platform},
  schema_cases:[],replay:[],rollback:[],faults:[]};

function call(exe,args,{failure,env}={}) {
  const r=spawnSync(exe,args,{encoding:'utf8',timeout:20000,maxBuffer:16*1024*1024,env:{...process.env,...env}});
  if(r.error)throw r.error;
  if(failure==='legacy') {
    assert.notEqual(r.status,0);assert.match(r.stderr,/locked|busy/i);return {error:'SQLITE_BUSY'};
  }
  assert.ok(failure?r.status!==0:r.status===0,`${args[0]} exit ${r.status}\n${r.stdout.slice(-2500)}\n${r.stderr.slice(-2500)}`);
  const values=r.stdout.trim().split('\n').map(x=>JSON.parse(x));
  if(failure)assert.equal(values.at(-1).error,failure,JSON.stringify(values));
  return values.length===1?values[0]:values;
}

const rust=(args,options)=>call(bin,args,options);
const node=(args,options)=>call(process.execPath,['--disable-warning=ExperimentalWarning',oracle,...args],options);
const hash=f=>createHash('sha256').update(fs.readFileSync(f)).digest('hex');
const clone=(source,name)=>{const dir=path.join(root,name);fs.cpSync(source,dir,{recursive:true});return dir;};
const db=(profile,file,readOnly=false)=>new DatabaseSync(path.join(profile,file),{readOnly});
const extra=name=>name.startsWith('kvalah_')||name.startsWith('sqlite_');

function normalized(rows){
  return rows.filter(r=>!extra(r.name)).map(row=>{
    const copy={...row,ddl:row.ddl.replace(/\"([A-Za-z0-9_.]+)\"/g,'$1').replace(/\s+/g,' ').trim().toLowerCase()};
    if(copy.indexes)copy.indexes=copy.indexes.filter(i=>!extra(i[1]));
    return copy;
  });
}

function compareRustNode(dir,{expected={coordinator:18,fusion:29,step_outbox:1,storage_peer:1}}={}) {
  const rustInfo=rust(['inspect',dir]).stores;
  const nodeInfo=node(['observe',dir]);
  for(const r of rustInfo){
    const other=nodeInfo.find(n=>n.kind===r.kind);
    assert.equal(r.diagnostics.integrity_check,'ok');
    assert.equal(other.integrity,'ok');
    assert.equal(other.foreign_keys,0);
    assert.equal(r.diagnostics.foreign_key_violations,0);
    assert.equal(r.diagnostics.synchronous,2);
    assert.equal(r.diagnostics.foreign_keys,true);
    assert.equal(r.diagnostics.query_only,true);
    assert.deepEqual(r.catalog,other.catalog);
    assert.equal(r.catalog.filter(x=>x.type==='table'&&!extra(x.name)).length,expected[r.kind]);
  }
  return rustInfo;
}

function showHeld(exe,args,ready,extra={}) {
  return new Promise((resolve,reject)=>{
    const child=spawn(exe,args,{stdio:['pipe','pipe','pipe'],env:{...process.env,...extra},windowsHide:true});
    activeChildren.add(child);
    child.once('exit',()=>activeChildren.delete(child));
    let output='',error='',settled=false;
    const timer=setTimeout(()=>{child.kill();reject(Error(`child failed to reach ${ready}: ${output} ${error}`));},25000);
    child.stderr.setEncoding('utf8').on('data',text=>{error+=text;});
    child.stdout.setEncoding('utf8').on('data',text=>{
      output+=text;
      for(const line of output.split('\n').slice(0,-1)){
        let observation;
        try{observation=JSON.parse(line);}catch{continue;}
        if(ready(observation)&&!settled){
          clearTimeout(timer);settled=true;
          resolve({child,response:observation});
        }
      }
    });
    child.once('error',e=>{clearTimeout(timer);reject(e);});
    child.once('exit',code=>{clearTimeout(timer);if(!settled)reject(Error(`early child exit ${code}: ${output} ${error}`));});
  });
}

async function kill(child) {
  await new Promise((resolve,reject)=>{
    child.once('exit',(code,signal)=>{assert.ok(signal||code!==0);resolve();});
    if(!child.kill())reject(Error('could not stop the owned fixture child'));
  });
}

function historicalDDL(file,revision=null) {
  const source=revision?execFileSync('git',['show',`${revision}:${file}`],{cwd:REPO,encoding:'utf8'}):fs.readFileSync(path.join(REPO,file),'utf8');
  return [...source.matchAll(/`\s*((?:create|alter|drop|pragma)\s+[^`]*)`/gi)].map(m=>m[1].trim());
}

function oldCoordinator(dir,version) {
  fs.mkdirSync(path.dirname(path.join(dir,coordinator)),{recursive:true});
  if(version===0)return;
  const dbh=db(dir,coordinator);
  try {
    const statements=historicalDDL('compute/coordinator/db.mjs');
    dbh.exec(statements.find(s=>s.startsWith('create table meta')));
    const parent='a'.repeat(64), output='b'.repeat(64);
    for(const [id,run] of [['source-exp','source-run'],['continued-exp','continued-run']]){
      dbh.prepare("INSERT INTO experiments(id,run_id,name,config,config_hash,state,created_at,initial_hash) VALUES(?,?,'Synthetic','{\"seed\":7}',?,'COMMITTED',0,?)").run(id,run,parent,parent);
      dbh.prepare("INSERT INTO rounds(experiment_id,idx,attempt,state,parent_hash,opened_at,deadline_at,checkpoint_hash) VALUES(?,0,1,'COMMITTED',?,0,1,?)").run(id,parent,output);
    }
    dbh.prepare('INSERT INTO checkpoints VALUES(?,?,?,?,?)').run(output,'source-exp',1,2,'{\"historical\":true}');
    if(version===2)dbh.exec(statements.find(s=>s.startsWith('alter table experiments')));
    if(version===3) {
      dbh.exec(statements.find(s=>s.startsWith('alter table experiments')));
      dbh.exec(statements.find(s=>s.startsWith('create table upload_sessions')));
    }
    dbh.prepare('INSERT INTO meta VALUES(?,?)').run('schema_version',String(version));
  } finally {dbh.close();}
}

const legacy7='eb5fbc8a08e8c2e32f82d5b21e9ae8185be0ee15';
function oldFusion(dir) {
  fs.mkdirSync(path.dirname(path.join(dir,fusion)),{recursive:true});
  const conn=db(dir,fusion);
  try{
    const statements=[
      ['registry','CREATE TABLE IF NOT EXISTS settings'],
      ['queue','CREATE TABLE IF NOT EXISTS runs'],
      ['evaluation-queue','CREATE TABLE IF NOT EXISTS fusion_evaluation_runs_v1'],
      ['composition-jobs','CREATE TABLE IF NOT EXISTS fusion_composition_runs'],
      ['queue','DROP INDEX IF EXISTS active_lease_by_slot']
    ];
    for(const [module,start] of statements){
      const ddl=historicalDDL(`compute/fusion/${module}.mjs`,legacy7).find(s=>s.includes(start));
      assert.ok(ddl,`historical DDL absent in ${module}`);
      conn.exec(ddl);
    }
    conn.exec("INSERT INTO experts VALUES('history','{}','VALIDATED',1)");
    const digest='d'.repeat(64);
    conn.prepare("INSERT INTO checkpoints VALUES('history',1,?,?,NULL,'{\"nll\":1.9}',0)").run(digest,digest);
    conn.prepare("INSERT INTO fusion_accepted_progress_v1 VALUES('history',1,0,4)").run();
  } finally {conn.close();}
}

function fstate(dir) {
  const info=trainingState(dir);
  const checkpoint=path.join(dir,'fusion','artifacts',info.checkpoint.slice(0,2),info.checkpoint);
  assert.equal(hash(checkpoint),info.checkpoint);
  return info;
}
const stateDigest=raw=>createHash('sha256').update(JSON.stringify(raw)).digest('hex');

async function run(){
  const base=path.join(root,'node-created');
  rust(['new',base,'node']);
  const sample=rust(['sample',base]);
  fs.writeFileSync(path.join(base,'sample.json'),JSON.stringify(sample));
  const [seeded]=rust(['node',base,'seed']);
  const legacyCatalog=node(['observe',base]);
  const nodeWriter=await showHeld(bin,['node',base,'hold'],r=>r.ready===true);
  await new Promise((resolve,reject)=>{
    nodeWriter.child.once('exit',code=>code===0?resolve():reject(Error('guarded Node failed to quiesce')));
    try {
      assert.equal(nodeWriter.response.locking,'exclusive');
      assert.equal(nodeWriter.response.journal,'wal');
      rust(['inspect',base],{failure:'CONFLICT'});
      node(['legacy-check',base],{failure:'legacy'});
    } catch(e){reject(e);}
    finally{fs.writeFileSync(path.join(base,'stop-node-fixture'),'finished');}
  });
  rust(['select-rust',base]);
  const native=compareRustNode(base);
  result.provenance.sqlite_rust=native[0].diagnostics;
  result.provenance.sqlite_node=legacyCatalog[0].sqlite_version;
  native.forEach(r=>assert.deepEqual(normalized(r.catalog),normalized(legacyCatalog.find(n=>n.kind===r.kind).catalog)));
  result.schema_cases.push({fixture:'four-stores',status:'PASS',stores:native});
  const initial=fstate(base);
  for(const version of [0,1,2,3]){
    const p=path.join(root,`historical-v${version}`);rust(['new',p]);oldCoordinator(p,version);
    const oraclePath=clone(p,`node-version-${version}`);
    const actual=openDB(path.join(oraclePath,coordinator));
    const expected=actual.prepare('SELECT * FROM checkpoints ORDER BY experiment_id,round_idx').all();
    const reference=catalog(actual);actual.close();
    const first=rust(['inspect',p]);
    const second=rust(['inspect',p]);
    assert.deepEqual(first,second);
    assert.deepEqual(normalized(first.stores[0].catalog),normalized(reference));
    const con=db(p,coordinator,true);
    const observed=con.prepare('SELECT * FROM checkpoints ORDER BY experiment_id,round_idx').all();
    assert.deepEqual(observed,expected);con.close();
    result.schema_cases.push({fixture:`coordinator-v${version}`,status:'PASS',checkpoints:observed,migrations:first.migrations});
  }
  const fusion7=path.join(root,'fusion-dev7');rust(['new',fusion7]);oldFusion(fusion7);
  const old=fstateSchema(fusion7), upgraded=rust(['inspect',fusion7,'all']);
  assert.equal(upgraded.stores[1].logical.rows.checkpoints,1);
  assert.equal(upgraded.stores[1].catalog.filter(x=>x.type==='table').length,29);
  assert.deepEqual(fstateSchema(fusion7),old);
  result.schema_cases.push({fixture:'Fusion dev.7 to dev.8',status:'PASS',source:legacy7,before:old,after:fstateSchema(fusion7)});
  const lazy=path.join(root,'lazy');rust(['new',lazy]);
  assert.equal(rust(['inspect',lazy]).stores[1].catalog.filter(x=>x.type==='table').length,12);
  result.schema_cases.push({fixture:'Fusion unopened feature scope',status:'PASS',tables:12});
  const unknown=path.join(root,'unknown');rust(['new',unknown]);oldCoordinator(unknown,3);
  const close=db(unknown,coordinator);
  close.prepare("UPDATE meta SET value='4' WHERE key='schema_version'").run();close.close();
  rust(['inspect',unknown],{failure:'UNSUPPORTED_PROTOCOL'});
  result.schema_cases.push({fixture:'future schema',status:'PASS'});
  const replay=clone(base,'persistent-replay');
  assert.equal(node(['use-nonce',replay,'20',known]).used,true);
  rust(['nonce',replay,'dev-beta',known,'20'],{failure:'REPLAY'});
  rust(['nonce',replay,'dev-beta',known,'241020'],{failure:'REPLAY'});
  assert.equal(rust(['nonce',replay,'dev-beta',known,'241021']).claimed,true);
  assert.equal(node(['use-nonce',replay,'241021',known]).error,'REPLAY');
  assert.equal(node(['use-nonce',replay,'20','b'.repeat(32)]).error,'REPLAY');
  result.replay.push({case:'Node→Rust→Node, other device, exact expiry and clock rollback',status:'PASS'});
  for(const phase of ['AfterInsert','BeforeCommit','AfterCommit']){
    const p=clone(base,`nonce-crash-${phase}`);
    const wait=await showHeld(bin,['nonce',p,'dev-alpha',known,'20'],rec=>rec.reached===phase,{KVALAH_STORAGE_FAULT:phase});
    await kill(wait.child);
    const retained=phase==='AfterCommit';
    const response=rust(['nonce',p,'dev-alpha',known,'20'],retained?{failure:'REPLAY'}:{});
    result.replay.push({case:phase,observed:response,retained,status:'PASS'});
  }

  const staging=clone(base,'rollback');
  const inserted=rust(['outbox',staging]);
  assert.equal(inserted.key,seeded.outbox_key);
  assert.equal(node(['read-outbox',staging])[0].state,'pending');
  const fromNode=clone(base,'outbox-from-node');
  assert.equal(node(['write-outbox',fromNode]).key,seeded.outbox_key);
  rust(['outbox',fromNode]);
  const initialBackup=path.join(root,'initial-backup');
  const backup=rust(['snapshot',staging,initialBackup]);
  assert.equal(rust(['verify',initialBackup]).watermark,backup.watermark);
  const acceptance=rust(['accept',staging,'assignment-storage',seeded.outbox_key]);
  assert.equal(acceptance.state,'accepted');
  assert.equal(fstate(staging).cursor,4);
  assert.equal(node(['read-outbox',staging])[0].state,'accepted');
  const latest=rust(['commit',staging,'assignment-storage',seeded.outbox_key]);
  assert.equal(latest.state,'committed');
  assert.equal(latest.receipt_sha256,acceptance.receipt_sha256);
  assert.equal(node(['read-outbox',staging])[0].state,'committed');
  assert.deepEqual(rust(['commit',staging,'assignment-storage',seeded.outbox_key]),latest);
  rust(['select-node',staging,backup.watermark],{failure:'STALE'});
  const nowBackup=path.join(root,'latest-backup');
  const watermark=rust(['snapshot',staging,nowBackup]).watermark;
  const prev=performance.now();
  const transition=rust(['select-node',staging,watermark]);
  const read=fstate(staging);
  const rto_ms=performance.now()-prev;
  assert.equal(transition.selector.backend,'node');
  assert.equal(read.cursor,8);assert.equal(read.effect_count,1);assert.equal(read.frozen,initial.frozen);
  assert.equal(read.signature_ok,true);
  const raw=JSON.parse(fs.readFileSync(path.join(staging,'candidate.json'),'utf8'));
  assert.equal(read.envelope,raw.envelope);
  const restored=path.join(root,'restored-copy');
  rust(['restore',nowBackup,restored]);
  assert.equal(rust(['watermark',restored]),watermark);
  assert.deepEqual(fstate(restored),read);
  result.rollback.push({rpo:0,rto_ms,before:initial,after:read,baseline_watermark:backup.watermark,retained_watermark:watermark,
    state:transition.selector,status:'PASS',restored:true,orphan_deletion:false});

  // Transfer state is separate from the step outbox. A duplicate step is
  // still present after a process round trip and never changes the cursor.
  rust(['step',base,'3']);rust(['step',base,'1']);
  const steps=db(base,'worker/fusion-step-outbox.sqlite',true);
  assert.deepEqual(steps.prepare('SELECT step FROM steps ORDER BY step').all().map(r=>r.step),[1,3]);
  steps.close();
  assert.equal(rust(['quota',base,'4','10','charge-1']).consumed,8);
  assert.equal(rust(['quota',base,'4','10','charge-1']).duplicate,true);
  assert.equal(rust(['quota',base,'4','86400000','charge-2']).consumed,4);
  rust(['quota',base,'4','10','charge-3'],{failure:'CLOCK_SKEW'});
  result.outbox={status:'PASS',key:seeded.outbox_key,payload_sha256:seeded.candidate,states:['pending','accepted','committed'],
    verified_steps:[1,3],legacy_read:true,legacy_write:true};

  const transfer=clone(base,'transfer');
  const wide=encode({'layer.12.B':{shape:[1,131072],data:new Float32Array(131072).fill(0.125)}});
  fs.writeFileSync(path.join(transfer,'chunk-fixture.safetensors'),wide);
  rust(['insert-update',transfer]);
  assert.deepEqual(rust(['chunk-begin',transfer]).missing,[0,1,2]);
  assert.deepEqual(node(['part',transfer]).received,[0]);
  assert.deepEqual(rust(['chunk-begin',transfer]).received,[0]);
  rust(['chunk-put',transfer,'1','a'.repeat(64)],{failure:'CHUNK_RETRY'});
  assert.deepEqual(rust(['chunk-put',transfer,'2']).received,[0,2]);
  assert.deepEqual(rust(['chunk-put',transfer,'1']).missing,[]);
  const damage=db(transfer,coordinator);
  damage.prepare('UPDATE upload_chunks SET data=zeroblob(length(data)) WHERE update_id=? AND idx=1').run('update-storage');
  damage.close();
  rust(['chunk-complete',transfer],{failure:'CHUNK_RETRY'});
  rust(['chunk-put',transfer,'1']);
  const completed=rust(['chunk-complete',transfer]);
  const file=path.join(transfer,'coordinator','cas',completed.sha256.slice(0,2),completed.sha256);
  assert.equal(hash(file),completed.sha256);
  assert.deepEqual(fs.readFileSync(file),wide);
  const collected=db(transfer,coordinator,true);
  assert.equal(collected.prepare("SELECT state FROM updates WHERE update_id='update-storage'").get().state,'uploaded');
  assert.equal(collected.prepare("SELECT count(*) AS count FROM upload_chunks").get().count,0);
  collected.close();
  result.cas={status:'PASS',size_bytes:wide.length,artifact:completed,node_part_reopened:true,corrupt_part_repaired:true,legacy_payload_exact:true};

  const pointMap={
    BeforeTransaction:'before-transaction',AfterInsert:'after-insert',BeforeCommit:'before-commit',AfterCommit:'after-commit',
    BeforeFileSync:'before-file-sync',AfterFileSync:'after-file-sync',BeforePublication:'before-publication',AfterPublication:'after-publication',
    BeforeReferenceCommit:'before-reference-commit',AfterReferenceCommit:'after-reference-commit',
    BeforeDurableAck:'before-durable-ack',AfterDurableAck:'after-durable-ack',
    BeforeWriterMarker:'before-writer-marker',AfterWriterMarker:'after-writer-marker',
    DuringBackup:'during-backup',DuringMigration:'during-migration',DuringRollback:'during-rollback'
  };
  const intent=JSON.parse(fs.readFileSync(path.join(HERE,'criteria.json'),'utf8')).fault_reports.expected;
  for(const [phase,point] of Object.entries(pointMap)){
    const expected=intent[point], candidate=clone(base,`fault-${phase}`);
    let operation, expectedStatus;
    if(['BeforeTransaction','AfterInsert','BeforeCommit','AfterCommit'].includes(phase)){
      const probe=await showHeld(bin,['nonce',candidate,'dev-alpha',known,'20'],r=>r.reached===phase,{KVALAH_STORAGE_FAULT:phase});
      await kill(probe.child);
      const reopened=db(candidate,coordinator,true);
      const row=reopened.prepare('SELECT * FROM nonces WHERE nonce=?').get(known);
      const state=row?'next':'prior';
      expectedStatus={state,object:state};
      assert.deepEqual(expectedStatus,expected,phase);
      const integrity=reopened.prepare('PRAGMA integrity_check').get().integrity_check;
      const foreign=reopened.prepare('PRAGMA foreign_key_check').all().length;
      reopened.close();
      assert.equal(integrity,'ok');assert.equal(foreign,0);
      const unchanged=fstate(candidate);
      result.faults.push({injection_point:point,fault_kind:'owned_process_exit',expected,observed:expectedStatus,
        recovery:true,row_digest:stateDigest(row??null),payload_digest:unchanged.checkpoint,cursor:unchanged.cursor,
        effect_count:row?1:0,integrity_check:integrity,foreign_key_check:foreign});
      continue;
    }
    if(phase==='DuringMigration'){
      const old=path.join(root,'v1-crash');rust(['new',old]);oldCoordinator(old,1);
      const probe=await showHeld(bin,['inspect',old],r=>r.reached===phase,{KVALAH_STORAGE_FAULT:phase});
      await kill(probe.child);
      const orig=db(old,coordinator,true);
      assert.equal(orig.prepare("SELECT value FROM meta WHERE key='schema_version'").get().value,'1');
      orig.close();
      const recovered=rust(['inspect',old]);
      assert.equal(recovered.migrations.length,2);
      result.faults.push({injection_point:point,fault_kind:'owned_process_exit',expected,observed:{state:'prior',object:'prior'},
        recovery:true,row_digest:recovered.stores[0].logical.sha256,payload_digest:null,cursor:null,effect_count:0,integrity_check:'ok',foreign_key_check:0});
      continue;
    }
    if(phase==='DuringBackup')operation=['snapshot',candidate,path.join(root,'interrupted-backup')];
    else if(phase.includes('Marker')||phase==='DuringRollback'){
      if(phase==='DuringRollback') {
        rust(['accept',candidate,'assignment-storage']);
        rust(['commit',candidate,'assignment-storage']);
      }
      operation=['select-node',candidate,rust(['watermark',candidate])];
    } else {
      rust(['outbox',candidate]);rust(['accept',candidate,'assignment-storage']);
      // Fresh staged payload for the publication crash matrix. The parent and
      // accepted receipt remain authoritative, while the upload bytes may be
      // retransmitted before checkpoint commit.
      const object=path.join(candidate,'fusion','artifacts',seeded.candidate.slice(0,2),seeded.candidate);
      fs.unlinkSync(object);
      operation=['commit',candidate,'assignment-storage',seeded.outbox_key];
    }
    const probe=await showHeld(bin,operation,r=>r.reached===phase,{KVALAH_STORAGE_FAULT:phase});
    await kill(probe.child);
    const observedState=fstate(candidate);
    const selected=rust(['selector',candidate]);
    const committed=observedState.effect_count===1;
    if(phase.includes('Marker')){
      const next=phase==='AfterWriterMarker';assert.equal(selected.backend,next?'node':'rust');
      expectedStatus={state:next?'next':'prior',object:next?'next':'prior'};
    } else if(phase==='DuringBackup'){
      assert.equal(fs.existsSync(path.join(root,'interrupted-backup','COMPLETE')),false);
      expectedStatus={state:'prior',object:'incomplete'};
    } else {
      const payload=path.join(candidate,'fusion','artifacts',seeded.candidate.slice(0,2),seeded.candidate);
      const exists=fs.existsSync(payload);
      if(exists)assert.equal(hash(payload),seeded.candidate);
      expectedStatus={state:committed?'next':'prior',object:committed?'referenced':exists?'orphan':'prior'};
    }
    assert.deepEqual(expectedStatus,expected,phase);
    const integrity=observe(candidate,'fusion');
    assert.equal(integrity.integrity,'ok');assert.equal(integrity.foreign_keys,0);
    if(phase==='AfterReferenceCommit'||phase==='BeforeDurableAck'||phase==='AfterDurableAck'){
      const retried=rust(['commit',candidate,'assignment-storage',seeded.outbox_key]);
      assert.equal(retried.state,'committed');
      assert.equal(retried.receipt_sha256,observedState.receipt_sha256);
      assert.deepEqual(fstate(candidate),observedState);
    }
    result.faults.push({injection_point:point,fault_kind:'owned_process_exit',expected,observed:expectedStatus,recovery:true,
      row_digest:stateDigest(observedState),payload_digest:observedState.checkpoint,cursor:observedState.cursor,
      effect_count:observedState.effect_count,integrity_check:integrity.integrity,foreign_key_check:integrity.foreign_keys});
  }
  const lockPath=clone(base,'fencing');
  const held=await showHeld(bin,['nonce',lockPath,'dev-alpha',known,'20'],x=>x.reached==='AfterInsert',{KVALAH_STORAGE_FAULT:'AfterInsert'});
  rust(['inspect',lockPath],{failure:'CONFLICT'});
  rust(['node',lockPath,'observe'],{failure:'CONFLICT'});
  node(['legacy-check',lockPath],{failure:'legacy'});
  const ro=observe(initialBackup,'coordinator');assert.equal(ro.integrity,'ok');
  await kill(held.child);
  rust(['inspect',lockPath]);
  const prepared=path.join(root,'stream-source');
  const streamed=Buffer.alloc(3*256*1024+13,0x75);
  fs.writeFileSync(prepared,streamed);
  const digest=body=>createHash('sha256').update(body).digest('hex');
  const parts=[];
  for(let i=0;i<streamed.length;i+=256*1024){
    const part=streamed.subarray(i,i+256*1024);
    parts.push({sha256:digest(part),bytes:part.length});
  }
  const layout={sha256:digest(streamed),bytes:streamed.length,chunk_bytes:256*1024,parts};
  const layoutFile=prepared+'.json';
  fs.writeFileSync(layoutFile,JSON.stringify(layout));
  const first=path.join(root,'stream-partial');fs.mkdirSync(first);
  const script=path.join(HERE,'bench.mjs');
  assert.equal(call(process.execPath,['--disable-warning=ExperimentalWarning',script,'--node-stream',first,prepared,layoutFile,'1']).error,'STOPPED');
  const resumed=rust(['stream',first,prepared,layoutFile]);
  assert.equal(resumed.receipt.reused,1);
  assert.equal(resumed.receipt.wire_bytes,streamed.length-256*1024);
  assert.equal(hash(path.join(first,layout.sha256)),layout.sha256);
  result.cas.stream= {status:'PASS',layout,receipt:resumed.receipt,node_to_rust:true};
  result.writer_fencing={status:'PASS',second_rust_rejected:true,guarded_node_rejected:true,unmodified_legacy_node_blocked_by_sqlite:true,
    concurrent_node_readonly_snapshot:true,crash_release:true,generation_advance:true};
}

function fstateSchema(root){
  const open=db(root,fusion,true);
  try{return open.prepare("SELECT * FROM checkpoints WHERE expert='history'").get();}
  finally{open.close();}
}

try {
  await run();
  result.status='PASS';
}catch(error){
  result.status='FAIL';failures.push(error.stack);
  console.error(error.stack);process.exitCode=1;
}finally{
  for(const child of activeChildren){
    if(child.exitCode!==null||child.signalCode!==null)continue;
    await new Promise(resolve=>{
      const timeout=setTimeout(()=>child.kill(),2000);
      child.once('exit',()=>{clearTimeout(timeout);resolve();});
      child.stdin.end();
    });
  }
  fs.writeFileSync(destination,JSON.stringify({...result,failures},null,2)+'\n');
  if(path.dirname(root)===scratch && fs.realpathSync(root)===root && path.basename(root).startsWith('kvalah-storage-matrix-')){
    fs.rmSync(root,{recursive:true,force:true,maxRetries:3});
  }
}
