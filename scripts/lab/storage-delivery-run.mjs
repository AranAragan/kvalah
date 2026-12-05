// Isolated acceptance of independent Storage assignments using the stock Rust Worker.
import assert from 'node:assert/strict';
import {spawn,spawnSync} from 'node:child_process';
import {createCipheriv,createHash,randomBytes} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs';
import path from 'node:path';
import {setTimeout as sleep} from 'node:timers/promises';
import {lab,keys} from '../../rust/tests/rust04/lab.mjs';
import {pairingString} from '../../compute/worker/client.mjs';

const [configFile] = process.argv.slice(2);
const cfg=JSON.parse(fs.readFileSync(configFile,'utf8').replace(/^\uFEFF/,''));
const {physical,source,coordinator_bin,worker_bin,local_ip,working_dir,python} = cfg;
const probeOnly=cfg.expiry_probe_only===true;
const controlOnly=cfg.control_only===true;
assert.ok(!physical||!probeOnly);
assert.ok(!controlOnly||physical);
const root=path.resolve(working_dir);
assert.match(source,/^[a-f0-9]{40}$/);
assert.match(local_ip,/^192\.168\.[0-9]{1,3}\.[0-9]{1,3}$/);
assert.equal(cfg.data_path_bps,undefined);
fs.mkdirSync(root);
const out=path.join(root,'results.json');
const primary=path.join(root,'coordinator.jsonl');
const receiver=path.join(root,'worker.jsonl');
const result={source,physical,stage:'setup',trials:{},storage:'NOT RUN'};
const expected=(physical?32:probeOnly?2:4)*2**20;
const chunk_bytes=physical?512*2**10:256*2**10;
const samples=physical?60:16;
const window=physical
  ?{grant_ms:40_000,lease_ms:85_000,job_ms:2_100_000}
  :{grant_ms:13_000,lease_ms:22_000,job_ms:240_000};
const stall=physical?120_000:45_000;
const wall_ms=controlOnly?600_000:4*window.job_ms+180_000;
const idleSampleWindow=physical?100_000:samples*650+6000;
const loadSampleWindow=controlOnly?125_000:0;
Object.assign(result,{expiry_probe_only:probeOnly,expected_bytes:expected,chunk_bytes,window,stall_ms:stall,worker_wall_ms:wall_ms,
  control_only:controlOnly,control_samples_per_group:samples,control_p95_limit_ms:250,
  control_idle_window_ms:idleSampleWindow,control_load_window_ms:loadSampleWindow});
function update(){fs.writeFileSync(out,JSON.stringify(result,null,2)+'\n');}
function log(kind,data={}){
  const record=JSON.stringify({at_ms:Date.now(),kind,...data});
  fs.appendFileSync(primary,record+'\n');
  console.log(record);
}
async function digest(file){
  const hash=createHash('sha256');
  for await(const chunk of fs.createReadStream(file))hash.update(chunk);
  return hash.digest('hex');
}
function fixture(label){
  const file=path.join(root,label+'.synth');
  const seed=createHash('sha256').update('kvalah-storage-delivery/1:'+label).digest();
  const cipher=createCipheriv('aes-256-ctr',seed,Buffer.alloc(16));
  const zero=Buffer.alloc(64*2**10);
  const hash=createHash('sha256');
  const fd=fs.openSync(file,'wx');
  try{
    for(let left=expected;left>0;left-=zero.length){
      const block=cipher.update(zero.subarray(0,Math.min(left,zero.length)));
      assert.equal(fs.writeSync(fd,block),block.length);
      hash.update(block);
    }
    assert.equal(cipher.final().length,0);
    fs.fsyncSync(fd);
  }finally{fs.closeSync(fd);}
  return {file,sha256:hash.digest('hex'),bytes:fs.statSync(file).size,seed:'kvalah-storage-delivery/1:'+label};
}
async function wait(check,ms,message){
  const end=performance.now()+ms;
  while(performance.now()<end){
    const value=await check();
    if(value)return value;
    await sleep(500);
  }
  throw Error(message);
}

let coordinator, localChild, active;
const device='dev-'+randomBytes(16).toString('hex');
const workerHashes={
  coordinator_sha256:await digest(coordinator_bin),
  worker_sha256:await digest(worker_bin),
};
Object.assign(result,workerHashes);
const startup={
  device,source,binary_sha256:workerHashes.worker_sha256,wall_ms,python,
  completions:controlOnly?0:probeOnly?1:3,control_only:controlOnly,
  interrupt_after:4,samples,
  config:{storage_opt_in:true,python,python_root:root,app_version:'v0.10.0-fusion.1.dev.8',
    disk_available_bytes:cfg.disk_available_bytes,transfer_mode:'auto',
    policy:{profile:'full',cpu_target_pct:20,gpu_target_pct:25,only_idle:false,only_ac:false,
      pause_on_games:false,pause_on_local_ai:false},
    capacity:{cpu_millicores:1000,gpu_slots:0,ram_bytes:cfg.ram_capacity_bytes,
      unified_bytes:0,vram_bytes:0,traffic_bytes:2**30,transfers:1}},
};
function ssh(script,input,timeout=25_000){
  const args=['-b',local_ip,'-o','BatchMode=yes','-o','StrictHostKeyChecking=yes','-o','ConnectTimeout=8',
    cfg.target,'powershell.exe','-NoProfile','-NonInteractive','-EncodedCommand',
    Buffer.from(script,'utf16le').toString('base64')];
  const done=spawnSync('ssh',args,{input,encoding:'utf8',windowsHide:true,timeout,maxBuffer:24<<20});
  if(done.status!==0)throw Error('laboratory SSH command failed, exit '+done.status+(done.error?' '+done.error.code:''));
  return done.stdout.trim();
}

function physicalStart(){
  assert.match(cfg.target,/^[A-Za-z0-9._-]+@[A-Za-z0-9._-]+$/);
  assert.match(cfg.stage,/^[a-z0-9-]{1,64}$/);
  const launch=[
    "$ErrorActionPreference='Stop'",
    "$root=Join-Path $env:USERPROFILE 'Developer/kvalah-rust-lab/"+cfg.stage+"'",
    "$node=(Get-Command node.exe).Source",
    "$arguments=@((Join-Path $root 'storage-delivery-worker.mjs'),$root,(Join-Path $root 'startup.json')) | ForEach-Object {[char]34+$_+[char]34}",
    "$process=Start-Process -FilePath $node -ArgumentList $arguments -WorkingDirectory $root -RedirectStandardOutput (Join-Path $root 'worker.jsonl') -RedirectStandardError (Join-Path $root 'worker.stderr.txt') -WindowStyle Hidden -Wait -PassThru",
    "exit $process.ExitCode",
  ].join('\n');
  const encoded=Buffer.from(launch,'utf16le').toString('base64');
  // Redirect the child process streams to the receiving host's lab folder.
  const command=[
    "$ErrorActionPreference='Stop'",
    "$ProgressPreference='SilentlyContinue'",
    "$root=Join-Path $env:USERPROFILE 'Developer/kvalah-rust-lab/"+cfg.stage+"'",
    "$exe=Join-Path $root 'worker_lab.exe'",
    "$actual=(Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLowerInvariant()",
    "if ($actual -ne '"+startup.binary_sha256+"') {throw 'Staged Worker SHA-256 differs'}",
    "if ((Get-Content -LiteralPath (Join-Path $root 'source-revision.txt') -Raw).Trim() -ne '"+source+"') {throw 'Staged source differs'}",
    "$boot=Join-Path $root 'startup.json'",
    "if (Test-Path -LiteralPath $boot) {throw 'Use a fresh isolated run directory'}",
    "$startup=[Console]::In.ReadLine()",
    "if (!$startup -or $startup.Length -gt 32768) {throw 'Invalid startup'}",
    "[IO.File]::WriteAllText($boot,$startup,[Text.UTF8Encoding]::new($false))",
    "$shell=(Get-Command powershell.exe).Source",
    "$hidden=New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{ShowWindow=[uint16]0}",
    "$command=([char]34+$shell+[char]34+' -NoProfile -NonInteractive -EncodedCommand "+encoded+"')",
    "$p=Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CommandLine=$command;CurrentDirectory=$root;ProcessStartupInformation=$hidden}",
    "if($p.ReturnValue -ne 0){throw 'Detached Worker bootstrap failed'}",
    "[ordered]@{host=$env:COMPUTERNAME;pid=$p.ProcessId;source='"+source+"';worker_sha256=$actual} | ConvertTo-Json -Compress",
  ].join('\n');
  const launched=JSON.parse(ssh(command,JSON.stringify(startup)+'\n'));
  assert.equal(launched.worker_sha256,startup.binary_sha256);
  return launched;
}

function gatherPhysical(){
  const remote=[
    "$ProgressPreference='SilentlyContinue'",
    "$root=Join-Path $env:USERPROFILE 'Developer/kvalah-rust-lab/"+cfg.stage+"'",
    "$p=Join-Path $root 'worker.jsonl'",
    "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)",
    "if (Test-Path -LiteralPath $p) {[Console]::Write([IO.File]::ReadAllText($p))}",
  ].join('\n');
  fs.writeFileSync(receiver,ssh(remote)+'\n');
}

function localStart(){
  const folder=path.join(root,'receiver');
  fs.mkdirSync(folder);
  const executable=process.platform==='win32'?'worker_lab.exe':'worker_lab';
  fs.copyFileSync(worker_bin,path.join(folder,executable));
  fs.cpSync(path.resolve('compute','python','kvalah_compute'),
    path.join(folder,'compute','python','kvalah_compute'),{recursive:true,
      filter:file=>!file.includes('__pycache__')});
  const boot=path.join(folder,'startup.json');
  fs.writeFileSync(boot,JSON.stringify(startup),{flag:'wx',mode:0o600});
  const fd=fs.openSync(receiver,'wx');
  const errors=fs.openSync(path.join(root,'worker.stderr.txt'),'wx');
  localChild=spawn(process.execPath,[path.resolve('scripts/lab/storage-delivery-worker.mjs'),folder,boot],
    {stdio:['ignore',fd,errors],windowsHide:true});
  fs.closeSync(fd);
  fs.closeSync(errors);
  return {host:'local',pid:localChild.pid,source,worker_sha256:startup.binary_sha256};
}

async function assigned(name,artifact){
  const job=await coordinator.command({op:'storage_enqueue',device,artifact:artifact.artifact,layout:artifact.layout,window});
  active=job.id;
  result.trials[name]={...job,queued_at:Date.now(),source_sha256:artifact.artifact};
  log('storage_enqueued',{name,...job,layout:artifact.layout,artifact:artifact.artifact});
  update();
  return job;
}

async function observe(name,job,cancel=false){
  let durable=0,received=0,lastProgress=performance.now(),lastLogged=0,firstPart;
  const observerBudget=controlOnly?loadSampleWindow+stall+60_000:window.job_ms+15_000;
  await wait(async()=>{
    const status=await coordinator.command({op:'storage_status',id:job.id});
    const worker=await coordinator.command({op:'device',device});
    const bytes=worker.metrics?.storage_delivery;
    if(bytes?.id===job.id&&(bytes.durable_bytes>durable||bytes.received_bytes>received)){
      durable=Math.max(durable,bytes.durable_bytes);
      received=Math.max(received,bytes.received_bytes);
      lastProgress=performance.now();
    }
    if(performance.now()-lastLogged>=10_000){
      lastLogged=performance.now();
      log('delivery_status',{name,...status,observed_durable_bytes:durable,observed_received_bytes:received});
    }
    if(cancel&&status.state==='active'){
      const events=await coordinator.command({op:'storage_observations'});
      const requests=events.filter(event=>event.id===job.id&&event.event==='part_requested');
      firstPart??=requests[0]?.at;
      const inFlight=firstPart&&Date.now()-firstPart>=loadSampleWindow
        ? requests.findLast(event=>event.index>=2&&Date.now()-event.at<1500)
        : null;
      if(inFlight){
        const stopped=await coordinator.command({op:'storage_cancel',id:job.id});
        result.trials[name].cancel={...stopped,part:inFlight.index,request_at:inFlight.at};
        log('storage_cancelled',{name,...result.trials[name].cancel});
        cancel=false;
      }
    }
    if(status.state==='cancelled'&&bytes?.id===job.id&&bytes.phase==='cancelled'){
      result.trials[name].worker_cancel_observed_at=Date.now();
      return true;
    }
    if(status.state==='completed'&&bytes?.id===job.id&&bytes.phase==='committed'){
      assert.ok(!result.trials[name].cancel,'cancelled assignment must not commit');
      assert.ok(!cancel,'test did not cancel an active transfer');
      Object.assign(result.trials[name],{coordinator:status,wall_ms:Date.now()-result.trials[name].queued_at});
      return true;
    }
    if(status.state==='expired')throw Error(name+' expired before completion');
    if(performance.now()-lastProgress>stall)throw Error(name+' no received or durable progress for '+stall+' ms');
    return false;
  },observerBudget,name+' local observer deadline');
  active=null;
  update();
}

try{
  coordinator=await lab(coordinator_bin,path.join(root,'coordinator'),{
    identity:{...keys(),bind_ip:local_ip},port:cfg.port??0});
  result.stage='bootstrap';
  const invitation=await coordinator.command({op:'pair',alias:'Storage delivery lab'});
  startup.pairing=pairingString({...coordinator,code:invitation.code});
  result.bootstrap=physical?physicalStart():localStart();
  log('bootstrap',result.bootstrap);
  await wait(async()=>{
    try{return await coordinator.command({op:'device',device});}
    catch(error){if(error.code==='UNAUTHORIZED')return false;throw error;}
  },75_000,'bootstrap BLOCKED before registered Worker reached the product listener');
  await coordinator.command({op:'approve',device});
  await wait(async()=>{
    const worker=await coordinator.command({op:'device',device});
    return worker.state==='active'&&worker.capabilities?.storage_delivery_v1&&worker.capabilities?.preflight_ok;
  },75_000,'bootstrap BLOCKED before active Storage capability and checked runtime');
  result.stage='saved_profile_ready';
  log('registered_worker_ready',{device});
  const files=(probeOnly||controlOnly?['normal']:['normal','restart','cancel']).map(fixture);
  const artifacts=[];
  for(const file of files){
    const published=await coordinator.command({op:'storage_publish',file:file.file,chunk_bytes});
    assert.equal(published.artifact,file.sha256);
    assert.equal(published.bytes,expected);
    artifacts.push(published);
    log('replica_published',{...published,seed:file.seed});
  }
  const alternate=await coordinator.command({op:'storage_publish',file:files[0].file,chunk_bytes:4*2**20});
  assert.equal(alternate.artifact,artifacts[0].artifact);
  assert.notEqual(alternate.layout,artifacts[0].layout);
  result.replicas={sources:artifacts,coarse:alternate};
  await sleep(idleSampleWindow);
  result.stage=controlOnly?'control_load':'normal';
  await observe('normal',await assigned('normal',artifacts[0]),controlOnly);
  if(!probeOnly&&!controlOnly){
    result.stage='restart';
    await observe('restart',await assigned('restart',artifacts[1]));
    result.stage='cancel';
    await observe('cancel',await assigned('cancel',artifacts[2]),true);
    result.stage='after_cancel';
    await observe('after_cancel',await assigned('after_cancel',artifacts[2]));
  }
  result.stage='worker_evidence';
  await sleep(4000);
  if(physical)gatherPhysical();
  else if(localChild.exitCode===null)await Promise.race([once(localChild,'exit'),sleep(15_000)]);
  result.stage='verify';
  const events=await coordinator.command({op:'storage_observations'});
  fs.writeFileSync(path.join(root,'coordinator-events.json'),JSON.stringify(events,null,2)+'\n');
  const observations=fs.readFileSync(receiver,'utf8').trim().split(/\r?\n/).filter(Boolean).map(line=>JSON.parse(line));
  const ledgers=observations.filter(event=>event.kind==='ledger_after_interrupt');
  assert.equal(ledgers.length,probeOnly||controlOnly?0:1);
  const delivered=controlOnly?[]:probeOnly?['normal']:['normal','restart','after_cancel'];
  for(const name of delivered){
    const trial=result.trials[name];
    const verified=observations.find(event=>event.kind==='storage_file_verified'&&event.id===trial.id);
    assert.ok(verified,name+' must report a verified on-disk file on Worker');
    assert.equal(verified.bytes,expected);
    assert.equal(verified.sha256,trial.source_sha256);
    assert.equal(verified.transfer.layout,trial.coordinator.layout);
    trial.worker={bytes:verified.bytes,sha256:verified.sha256,at_ms:verified.at_ms,
      generation:verified.transfer.generation,requests:verified.transfer.requests,
      reused:verified.transfer.reused,durable:verified.transfer.durable,peak_rss_bytes:verified.rss_bytes};
    const parts=events.filter(event=>event.id===trial.id&&event.event==='part_requested');
    trial.product_requests=parts.length;
    trial.unique_requested=new Set(parts.map(event=>event.index)).size;
    trial.repeated_requests=parts.length-trial.unique_requested;
  }
  const normal=result.trials.normal;
  const normalEvents=events.filter(event=>event.id===normal.id);
  if(controlOnly){
    const requests=normalEvents.filter(event=>event.event==='part_requested');
    assert.ok(normal.cancel&&normal.worker_cancel_observed_at&&requests.length>0);
    assert.ok(normal.cancel.at-requests[0].at>=loadSampleWindow);
    assert.ok(!requests.some(event=>event.at>normal.cancel.at));
    assert.ok(observations.some(event=>event.kind==='storage_progress'&&event.transfer.id===normal.id
      &&event.transfer.phase==='cancelled'&&event.transfer.error==='STOPPED'
      &&event.transfer.durable_bytes>0));
  }else{
    assert.ok(normalEvents.some(event=>event.event==='grant_issued'&&event.at>normal.coordinator.first_lease_expires));
    assert.ok(normalEvents.some(event=>event.event==='part_rejected'&&event.code==='LEASE_EXPIRED'));
    assert.ok(normal.coordinator.finished_at>normal.coordinator.first_lease_expires);
    normal.old_grant_refused=true;
    normal.past_first_lease=true;
    normal.grants=normalEvents.filter(event=>event.event==='grant_issued').length;
  }
  if(!probeOnly&&!controlOnly){
    const restart=result.trials.restart;
    const ledger=ledgers[0];
    assert.equal(ledger.id,restart.id);
    assert.ok(ledger.indices.length>=startup.interrupt_after);
    const fresh=observations.filter(event=>event.kind==='worker_started'&&event.mode==='reopen');
    assert.equal(fresh.length,2);
    assert.equal(fresh[0].device,fresh[1].device);
    assert.notEqual(fresh[0].pid,fresh[1].pid);
    const recovered=observations.filter(event=>event.kind==='storage_progress'&&event.pid===fresh[1].pid
      &&event.transfer.id===restart.id);
    assert.ok(recovered.length>0);
    const first=recovered[0].transfer;
    const firstAttempt=recovered.filter(event=>event.transfer.started_at===first.started_at);
    const reused=firstAttempt.flatMap(event=>event.transfer.events)
      .filter(event=>event.event==='reused').map(event=>event.index).sort((a,b)=>a-b);
    const resumed=events.filter(event=>event.id===restart.id&&event.event==='part_requested'&&event.generation>=first.generation);
    assert.deepEqual(reused,ledger.indices);
    assert.ok(first.generation>=2&&resumed.length>0);
    assert.ok(resumed.every(event=>!ledger.indices.includes(event.index)));
    restart.wall_after_restart_ms=restart.worker.at_ms-fresh[1].at_ms;
    restart.durable_at_interrupt=ledger.indices;
    restart.reused_after_restart=reused;
    const cancelled=result.trials.cancel;
    assert.ok(cancelled.cancel&&cancelled.worker_cancel_observed_at);
    assert.ok(!events.some(event=>event.id===cancelled.id&&event.event==='part_requested'
      &&event.at>cancelled.cancel.at));
    assert.ok(observations.some(event=>event.kind==='storage_progress'&&event.transfer.id===cancelled.id
      &&event.transfer.phase==='cancelled'&&event.transfer.error==='STOPPED'));
  }
  const p95=values=>values.sort((a,b)=>a-b)[Math.ceil(values.length*0.95)-1];
  const controls=group=>observations.filter(event=>event.kind==='control_rtt'&&event.group===group)
    .map(event=>event.rtt_ms).filter(Number.isFinite);
  const idle=controls('idle'),loaded=controls('loaded');
  assert.equal(idle.length,samples);
  assert.equal(loaded.length,samples);
  result.control={idle_n:idle.length,loaded_n:loaded.length,idle_p95_ms:p95(idle),loaded_p95_ms:p95(loaded)};
  result.control.delta_ms=result.control.loaded_p95_ms-result.control.idle_p95_ms;
  assert.ok(result.control.delta_ms<=250,'Control latency exceeded the established 250 ms delta');
  result.control_gate='PASS';
  if(!controlOnly)result.storage='PASS';
  result.stage='complete';
  log('acceptance_complete',{physical,control:result.control,bytes:expected});
}catch(error){
  const failed=result.stage==='bootstrap'?'BLOCKED':'FAIL';
  if(controlOnly)result.control_gate=failed;
  else result.storage=failed;
  result.error=error.message;
  if(physical)try{gatherPhysical();}catch{}
  if(coordinator)try{
    fs.writeFileSync(path.join(root,'coordinator-events.json'),
      JSON.stringify(await coordinator.command({op:'storage_observations'}),null,2)+'\n');
  }catch{}
  log('acceptance_stopped',{stage:result.stage,status:failed,error:result.error});
  process.exitCode=1;
}finally{
  update();
  if(active&&coordinator)try{await coordinator.command({op:'storage_cancel',id:active});}catch{}
  if(localChild?.exitCode===null){
    fs.writeFileSync(path.join(root,'receiver','stop.flag'),'');
    await Promise.race([once(localChild,'exit'),sleep(5000)]);
  }
  await coordinator?.stop();
}
