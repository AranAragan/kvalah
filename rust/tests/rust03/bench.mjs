import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {spawnSync} from 'node:child_process';
import {fileURLToPath} from 'node:url';
import {openDB,tx} from '../../../compute/coordinator/db.mjs';
import {createStreamStore,hashFile,indexStoredFile,readStoredPart} from '../../../compute/fusion/stream.mjs';
import {DatabaseSync} from 'node:sqlite';
import {confidenceInterval,evaluateMargins,latencyMargin} from '../paired-benchmark.mjs';

const self=fileURLToPath(import.meta.url);
const storeFiles=['coordinator/db/coordinator.sqlite','fusion/fusion.sqlite','worker/fusion-step-outbox.sqlite','storage-peer/storage-traffic.sqlite'];
const percent=(values,q)=>[...values].sort((a,b)=>a-b)[Math.ceil(q*values.length)-1];
const median=values=>percent(values,.50);
const profileStats=values=>({n:values.length,p50_ms:median(values),p95_ms:percent(values,.95),p99_ms:percent(values,.99),
  calls_s:1000*values.length/values.reduce((a,b)=>a+b,0)});
const cpu=start=>{const {user,system}=process.cpuUsage(start);return user+system;};

function measureNodeSqlite(profile,count){
  const file=path.join(profile,storeFiles[0]);
  const db=openDB(file);
  try {
    db.exec("PRAGMA locking_mode=EXCLUSIVE; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;");
    const setup=db.prepare("INSERT INTO devices(id,public_key,alias,state,created_at) VALUES(?,?,'device','active',0)");
    tx(db,()=>{for(let i=0;i<1024;i++)setup.run(`id-${i}`,`key-${i}`);});
    const get=db.prepare('SELECT id FROM devices WHERE id=?');
    const key=db.prepare('SELECT id FROM devices WHERE public_key=?');
    const commit=db.prepare("INSERT OR REPLACE INTO meta VALUES('benchmark',?)");
    const heartbeat=db.prepare('UPDATE devices SET last_heartbeat=? WHERE id=?');
    const last=db.prepare('SELECT last_heartbeat FROM devices WHERE public_key=?');
    const batch=db.prepare("INSERT INTO events(ts,severity,code) VALUES(?,'info','fixture')");
    for(let i=0;i<20;i++)get.get(`id-${i}`);
    const samples_ms={};
    const begin=process.cpuUsage();
    const ops={
      point_read:i=>get.get(`id-${i}`),
      indexed_search:i=>key.get(`key-${i}`),
      batch_insert:i=>tx(db,()=>{for(let entry=0;entry<4;entry++)batch.run(i*4+entry);}),
      transaction_commit:i=>tx(db,()=>commit.run(String(i))),
      heartbeat:i=>tx(db,()=>heartbeat.run(i,`id-${i}`)),
      mixed:i=>tx(db,()=>{heartbeat.run(i,`id-${i}`);return last.get(`key-${i}`);})
    };
    for(const [name,op] of Object.entries(ops)) {
      const samples=[];
      for(let i=0;i<count;i++){
        const start=performance.now();
        op(i);samples.push(performance.now()-start);
      }
      samples_ms[name]=samples;
    }
    const wal_bytes=fs.statSync(file+'-wal',{throwIfNoEntry:false})?.size??0;
    const start=performance.now();
    const checkpoint=Object.values(db.prepare('PRAGMA wal_checkpoint(PASSIVE)').get());
    const wal_checkpoint_ms=performance.now()-start;
    const backupDir=profile+'.sqlite-bench-backup';
    fs.mkdirSync(backupDir);
    const beforeBackup=performance.now();
    for(const relative of storeFiles){
      const target=path.join(backupDir,relative);
      fs.mkdirSync(path.dirname(target),{recursive:true});
      const source=relative===storeFiles[0]?db:new DatabaseSync(path.join(profile,relative),{readOnly:true});
      source.prepare('VACUUM INTO ?').run(target);
      if(source!==db)source.close();
      const f=fs.openSync(target,'r+');try{fs.fsyncSync(f);}finally{fs.closeSync(f);}
    }
    const backup_ms=performance.now()-beforeBackup;
    const sqlite=db.prepare('SELECT sqlite_version() AS sqlite_version,sqlite_source_id() AS sqlite_source_id').get();
    return {samples_ms,wal_bytes,checkpoint,wal_checkpoint_ms,backup_ms,sqlite,cpu_us:cpu(begin),peak_rss_bytes:process.resourceUsage().maxRSS*1024};
  }finally{db.close();}
}

async function measureNodeStream(dir,input,layout,stop,profile){
  const store=createStreamStore(dir,{quotaBytes:layout.bytes*2});
  const usage=process.cpuUsage(), at=performance.now();
  try {
    const r=await store.receive(layout,(_part,i)=>{
      if(i===stop)throw Object.assign(Error('caught injected suspension'),{code:'STOPPED'});
      return readStoredPart(input,layout,i,profile);
    },{permit:()=>layout.bytes,profile});
    const upload_ms=performance.now()-at;
    const load=performance.now();
    const complete=store.file(layout);
    const fd=fs.openSync(complete,'r');
    const buffer=Buffer.allocUnsafe(64*1024);
    let bytes=0;
    try{
      for(let size;(size=fs.readSync(fd,buffer))>0;)bytes+=size;
    }finally{fs.closeSync(fd);}
    const download_ms=performance.now()-load;
    const hash=performance.now();
    const sha256=hashFile(input), sha256_ms=performance.now()-hash;
    const receipt={reused:r.reused,received:r.received,wire_bytes:layout.bytes-layout.parts.slice(0,r.reused).reduce((n,p)=>n+p.bytes,0)};
    return {receipt,upload_ms,download_ms,sha256_ms,sha256,bytes,cpu_us:cpu(usage),peak_rss_bytes:process.resourceUsage().maxRSS*1024,
      phases:profile??null};
  }catch(e){
    if(e.code==='STOPPED')return {error:e.code};
    throw e;
  }
}

function call(exe,args,allowFailure=false){
  const r=spawnSync(exe,args,{encoding:'utf8',timeout:180000,maxBuffer:16*1024*1024,windowsHide:true});
  if(r.error)throw r.error;
  assert.ok(allowFailure||r.status===0,`${r.stderr}\n${r.stdout.slice(-2000)}`);
  return JSON.parse(r.stdout);
}

function initSource(file,bytes){
  const fd=fs.openSync(file,'wx');
  try{
    const block=Buffer.allocUnsafe(1<<20);
    for(let i=0;i<block.length;i++)block[i]=(i*131+(i>>>7))&255;
    for(let i=0;i<bytes;i+=block.length)fs.writeSync(fd,block,0,Math.min(block.length,bytes-i));
    fs.fsyncSync(fd);
  }finally{fs.closeSync(fd);}
}

async function run(binary,dst,{big=false,largeFollowUp=false,targeted=false,phaseAudit=false,resume}={}){
  const bin=path.resolve(binary);
  const base=fs.realpathSync(os.tmpdir());
  const root=fs.mkdtempSync(path.join(base,'kvalah-storage-bench-'));
  const databasePairs=largeFollowUp||targeted||phaseAudit?0:20;
  const transferPairs=phaseAudit?4:targeted?20:largeFollowUp?10:5;
  const record={schema:1,source:process.env.KVALAH_CANDIDATE_SHA??null,host:{node:process.version,arch:process.arch,
    os:process.platform,cpu:os.cpus()[0].model},B02:[],B03:[],limits:{B02_ops:1000,B02_pairs:databasePairs,B03_pairs:transferPairs,
      order:'alternating', bootstrap_seed:20261204, bootstrap_draws:20000,
    large_probe:big,phase_audit:phaseAudit,disk_peak_bytes:big?7*1024**3:512*1024**2}};
  const rust=(a,b)=>call(bin,a,b);
  const node=(a,b)=>call(process.execPath,['--disable-warning=ExperimentalWarning',self,...a],b);
  try{
    if(resume){
      assert.ok(targeted&&!phaseAudit);
      assert.notEqual(path.resolve(resume),path.resolve(dst));
      const previous=JSON.parse(fs.readFileSync(resume,'utf8'));
      assert.equal(previous.status,'FAIL');
      assert.deepEqual(previous.limits,record.limits);
      assert.equal(previous.source,record.source);
      assert.deepEqual(previous.host,record.host);
      record.B03=previous.B03;
      record.resume_of=path.basename(resume);
    }
    for(let pair=0;pair<databasePairs;pair++){
      const observed={};
      for(const engine of pair%2?['rust','node']:['node','rust']){
        const lab=path.join(root,`sql-${pair}-${engine}`);
        rust(['new',lab]);rust(['inspect',lab]);
        observed[engine]=engine==='rust'?rust(['bench-db',lab]):node(['--node-db',lab]);
        observed[engine].series=Object.fromEntries(Object.entries(observed[engine].samples_ms).map(([op,v])=>[op,profileStats(v)]));
      }
      record.B02.push({pair,...observed});
      console.log(`B02 ${pair + 1}/${databasePairs}`);
    }
    const sizes=largeFollowUp||targeted||phaseAudit?[512*1024**2,2*1024**3]:[4096,2<<20,8<<20,64<<20,512*1024**2,2*1024**3];
    for(const bytes of sizes){
      const stats=fs.statfsSync(root,{bigint:true});
      const large=bytes>=512*1024**2;
      if(large&&(!big||stats.bavail*stats.bsize<BigInt(4*bytes+1024**3))){
        record.B03.push({bytes,status:'NOT RUN',reason:'large-series disk budget was not selected or not available'});continue;
      }
      const source=path.join(root,`source-${bytes}`);
      const manifest=source+'.json';
      initSource(source,bytes);
      const layout=indexStoredFile(source);
      fs.writeFileSync(manifest,JSON.stringify(layout));
      const finished=record.B03.filter(row=>row.bytes===bytes);
      assert.ok(finished.length<=transferPairs);
      for(const [pair,row] of finished.entries()){
        assert.equal(row.pair,pair);
        assert.equal(row.status,'MEASURED');
        for(const engine of ['rust','node']){
          assert.equal(row[engine].sha256,layout.sha256);
          assert.equal(row[engine].bytes,bytes);
          assert.equal(row[engine].duplicate.receipt.wire_bytes,0);
        }
      }
      for(let pair=finished.length;pair<transferPairs;pair++){
        const observations={};
        for(const engine of pair%2?['rust','node']:['node','rust']){
          const target=path.join(root,`files-${bytes}-${engine}`);
          fs.mkdirSync(target,{recursive:true});
          const args=[target,source,manifest];
          const send=engine==='rust'?(a,b)=>rust([phaseAudit?'stream-profile':'stream',...a],b):
            (a,b)=>node([phaseAudit?'--node-stream-profile':'--node-stream',...a],b);
          observations[engine]=send(args);
          assert.equal(observations[engine].sha256,layout.sha256);
          assert.equal(observations[engine].bytes,bytes);
          if(!phaseAudit){
            const duplicate=send(args);
            assert.equal(duplicate.receipt.wire_bytes,0);
            observations[engine].duplicate=duplicate;
          }
          assert.equal(path.dirname(target),root);
          assert.equal(fs.realpathSync(target),target);
          fs.rmSync(target,{recursive:true,force:true});
        }
        record.B03.push({bytes,pair,status:'MEASURED',...observations});
        console.log(`B03 ${bytes} bytes ${pair + 1}/${transferPairs}`);
      }
      if(bytes===8<<20){
        const src=path.join(root,'resume-node-to-rust');fs.mkdirSync(src);
        assert.equal(node(['--node-stream',src,source,manifest,'1']).error,'STOPPED');
        const resumed=rust(['stream',src,source,manifest]);
        const dst=path.join(root,'resume-rust-to-node');fs.mkdirSync(dst);
        assert.equal(rust(['stream',dst,source,manifest,'1'],true).error,'STOPPED');
        const back=node(['--node-stream',dst,source,manifest]);
        assert.equal(resumed.receipt.wire_bytes,back.receipt.wire_bytes);
        assert.equal(resumed.receipt.reused,1);assert.equal(back.receipt.reused,1);
        record.resume={node_to_rust:resumed,rust_to_node:back};
      }
      fs.unlinkSync(source);fs.unlinkSync(manifest);
    }
    const ops=Object.keys(record.B02[0]?.node.series??{});
    record.summary_B02=Object.fromEntries(ops.map(op=>[op,Object.fromEntries(['p95_ms','p99_ms'].map((name,i)=>{
      const margins=record.B02.map(r=>latencyMargin(r.rust.series[op][name],r.node.series[op][name],[1.10,1.15][i]));
      return [name,evaluateMargins(margins)];
    }))]));
    record.summary_B03=Object.fromEntries(sizes.map(size=>{
      const pairs=record.B03.filter(r=>r.bytes===size&&r.status==='MEASURED');
      if(pairs.length!==transferPairs)return [size,{n:pairs.length,status:pairs.length?'INCONCLUSIVE':'NOT RUN'}];
      if(phaseAudit)return [size,{n:pairs.length,status:'DIAGNOSTIC'}];
      // Throughput = bytes / time. Rust >= 0.95 Node means
      // Rust time <= Node time / 0.95.
      const excess=confidenceInterval(pairs.map(p=>p.rust.upload_ms-p.node.upload_ms/.95));
      return [size,{n:pairs.length,excess_upload_time_ci95_ms:excess,status:excess[1]<=0?'PASS':excess[0]>0?'FAIL':'INCONCLUSIVE'}];
    }));
    record.status='COMPLETE';
  }catch(e){record.status='FAIL';record.error=e.stack;process.exitCode=1;}
  finally{
    fs.writeFileSync(dst,JSON.stringify(record)+'\n');
    if(path.dirname(root)===base&&fs.realpathSync(root)===root)fs.rmSync(root,{recursive:true,force:true,maxRetries:3});
  }
}

const [, , mode, ...args]=process.argv;
if(mode==='--node-db')console.log(JSON.stringify(measureNodeSqlite(args[0],1000)));
else if(mode==='--node-stream'||mode==='--node-stream-profile'){
  const [dir,input,manifest,stop]=args;
  const profile=mode.endsWith('-profile')?{directory_sync_ms:0}:undefined;
  console.log(JSON.stringify(await measureNodeStream(dir,input,JSON.parse(fs.readFileSync(manifest,'utf8')),Number(stop),profile)));
}else{
  const largeFollowUp=args.includes('--large-follow-up');
  const targeted=args.includes('--targeted-final'),phaseAudit=args.includes('--phase-audit');
  assert.ok(!(targeted&&phaseAudit));
  const resumeIndex=args.indexOf('--resume-targeted');
  if(resumeIndex!==-1)assert.ok(targeted&&args[resumeIndex+1]);
  const resume=resumeIndex===-1?undefined:args[resumeIndex+1];
  await run(mode,args[0],{big:args.includes('--large')||largeFollowUp||targeted||phaseAudit,largeFollowUp,targeted,phaseAudit,resume});
}
