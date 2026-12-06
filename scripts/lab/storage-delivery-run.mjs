// Isolated acceptance of independent Storage assignments using the stock Rust Worker.
import assert from 'node:assert/strict';
import {spawn,spawnSync} from 'node:child_process';
import {createCipheriv,createHash,randomBytes} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs';
import path from 'node:path';
import {createInterface} from 'node:readline';
import {pipeline} from 'node:stream/promises';
import {setTimeout as sleep} from 'node:timers/promises';
import {lab,keys} from '../../rust/tests/rust04/lab.mjs';
import {pairingString} from '../../compute/worker/client.mjs';

const [configFile] = process.argv.slice(2);
const cfg=JSON.parse(fs.readFileSync(configFile,'utf8').replace(/^\uFEFF/,''));
const {physical,source,coordinator_bin,worker_bin,local_ip,working_dir,python} = cfg;
const workerSource=cfg.worker_source??source;
const probeOnly=cfg.expiry_probe_only===true;
const controlOnly=cfg.control_only===true;
const bootstrapOnly=cfg.bootstrap_only===true;
const single=probeOnly||cfg.normal_only===true||cfg.restart_first===true||cfg.ack_loss===true;
const pairedDiagnostics=cfg.paired_diagnostics===true;
const controlJobs=cfg.control_jobs??1;
const strictControl=cfg.strict_control===true;
const remotePlatform=cfg.remote_platform??'win32';
assert.ok(['win32','darwin'].includes(remotePlatform));
assert.ok(!physical||!probeOnly);
assert.ok(!controlOnly||physical);
assert.ok(Number.isInteger(controlJobs)&&controlJobs>=1&&controlJobs<=4);
assert.ok(controlJobs===1||physical&&cfg.normal_only===true&&strictControl&&cfg.control!==false);
assert.ok(!pairedDiagnostics||physical&&(!single||controlJobs>1)&&!controlOnly&&!bootstrapOnly);
const root=path.resolve(working_dir);
assert.match(source,/^[a-f0-9]{40}$/);
assert.match(workerSource,/^[a-f0-9]{40}$/);
assert.match(local_ip,/^192\.168\.[0-9]{1,3}\.[0-9]{1,3}$/);
assert.equal(cfg.data_path_bps,undefined);
fs.mkdirSync(root);
const out=path.join(root,'results.json');
const primary=path.join(root,'coordinator.jsonl');
const receiver=path.join(root,'worker.jsonl');
const journalPath=path.join(root,'coordinator-journal.jsonl');
const result={source,worker_source:workerSource,physical,stage:'setup',trials:{},storage:'NOT RUN'};
const sizeMiB=cfg.size_mib??(physical?32:probeOnly?2:4);
assert.ok(Number.isSafeInteger(sizeMiB)&&sizeMiB>=1&&sizeMiB<=2048);
assert.ok(sizeMiB<=32||single,'large runs require a single planned trial');
const expected=sizeMiB*2**20;
const chunk_bytes=physical?512*2**10:256*2**10;
const samples=cfg.control===false?0:physical?60:16;
const window=physical
  ?{grant_ms:40_000,lease_ms:85_000,job_ms:2_100_000}
  :{grant_ms:13_000,lease_ms:22_000,job_ms:240_000};
if(cfg.job_ms!==undefined)window.job_ms=cfg.job_ms;
assert.ok(Number.isSafeInteger(window.job_ms)&&window.job_ms>=window.lease_ms&&window.job_ms<=14_400_000);
const stall=physical?120_000:45_000;
const wall_ms=controlOnly?600_000:(single?controlJobs:4)*window.job_ms+220_000;
const idleSampleWindow=samples===0?0:physical?100_000:samples*650+6000;
const loadSampleWindow=controlOnly?125_000:0;
const verifyExpiry=cfg.verify_expiry!==false&&!controlOnly;
Object.assign(result,{expiry_probe_only:probeOnly,expected_bytes:expected,chunk_bytes,window,stall_ms:stall,worker_wall_ms:wall_ms,
  control_only:controlOnly,control_samples_per_group:samples,control_p95_limit_ms:250,remote_platform:physical?remotePlatform:null,
  python_configured:Boolean(python),verify_expiry:verifyExpiry,
  control_idle_window_ms:idleSampleWindow,control_load_window_ms:loadSampleWindow});
result.control_jobs=controlJobs;
result.strict_control=strictControl;
function update(){fs.writeFileSync(out,JSON.stringify(result,null,2)+'\n');}
function log(kind,data={}){
  const record=JSON.stringify({at_ms:Date.now(),mono_ms:performance.now(),kind,...data});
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
  const seedLabel='kvalah-storage-delivery/1:'+(cfg.fixture_id?cfg.fixture_id+'/':'')+label;
  const seed=createHash('sha256').update(seedLabel).digest();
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
  return {file,sha256:hash.digest('hex'),bytes:fs.statSync(file).size,seed:seedLabel};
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

let coordinator, localChild, active, journalEpoch, journalCursor=0, pacingEpoch, pacingCursor=0;
const requests=new Map();
const device='dev-'+randomBytes(16).toString('hex');
const workerHashes={
  coordinator_sha256:await digest(coordinator_bin),
  worker_sha256:physical&&remotePlatform==='darwin'?cfg.worker_sha256:await digest(worker_bin),
};
assert.match(workerHashes.worker_sha256,/^[a-f0-9]{64}$/);
Object.assign(result,workerHashes);
const startup={
  device,source:workerSource,binary_sha256:workerHashes.worker_sha256,wall_ms,python,
  completions:controlOnly||bootstrapOnly?0:single?controlJobs:3,control_only:controlOnly,bootstrap_only:bootstrapOnly,
  interrupt_after:cfg.interrupt_after??4,interrupt_assignment:cfg.restart_first?0:single||controlOnly?null:1,
  compact_observations:sizeMiB>32,ack_loss:cfg.ack_loss===true,samples,
  native_mac_memory:cfg.native_mac_memory===true,
  paired_diagnostics:pairedDiagnostics,
  strict_control:strictControl,control_jobs:controlJobs,
  prove_expired_storage_grant:verifyExpiry,
  config:{storage_opt_in:true,python,python_root:root,app_version:'v0.10.0-fusion.1.dev.8',
    disk_available_bytes:cfg.disk_available_bytes,transfer_mode:'auto',
    policy:{profile:'full',cpu_target_pct:20,gpu_target_pct:25,only_idle:false,only_ac:false,
      pause_on_games:false,pause_on_local_ai:false},
    capacity:{cpu_millicores:1000,gpu_slots:0,ram_bytes:cfg.ram_capacity_bytes,
      unified_bytes:0,vram_bytes:0,traffic_bytes:Math.max(2**30,Math.ceil(expected*(single?1.5:5))),transfers:1}},
};
function remoteArgs(script){
  assert.match(cfg.target,/^[A-Za-z0-9._-]+@[A-Za-z0-9._-]+$/);
  const bind=remotePlatform==='darwin'?[]:['-b',local_ip];
  const common=[...bind,'-o','BatchMode=yes','-o','StrictHostKeyChecking=yes','-o','UpdateHostKeys=no',
    '-o','ConnectTimeout=8','-o','ServerAliveInterval=4','-o','ServerAliveCountMax=3',cfg.target];
  if(remotePlatform==='darwin'){
    const script64=Buffer.from(script,'utf8').toString('base64');
    return [...common,`/bin/bash -c "$(printf %s '${script64}' | /usr/bin/base64 -D)"`];
  }
  return [...common,'powershell.exe','-NoProfile','-NonInteractive','-EncodedCommand',
    Buffer.from(script,'utf16le').toString('base64')];
}

function ssh(script,input,timeout=25_000){
  const args=remoteArgs(script);
  const done=spawnSync('ssh',args,{input,encoding:'utf8',windowsHide:true,timeout,maxBuffer:24<<20});
  if(done.status!==0){
    const stderr=done.stderr??'';
    const diagnostics=[
      [/Connection timed out|Operation timed out/i,'connection timed out'],
      [/Connection refused/i,'connection refused'],
      [/No route to host|Network is unreachable/i,'host unreachable'],
      [/Host key verification failed|REMOTE HOST IDENTIFICATION HAS CHANGED/i,'host key verification failed'],
      [/Permission denied \(publickey/i,'SSH authentication denied'],
      [/Bootstrap failed:/i,'launchd bootstrap failed'],
    ];
    const reason=diagnostics.find(([pattern])=>pattern.test(stderr))?.[1]??done.error?.code;
    throw Error('laboratory SSH command failed, exit '+done.status+(reason?' ('+reason+')':''));
  }
  return done.stdout.trim();
}

function physicalStart(){
  assert.match(cfg.target,/^[A-Za-z0-9._-]+@[A-Za-z0-9._-]+$/);
  assert.match(cfg.stage,/^[a-z0-9-]{1,64}$/);
  if(remotePlatform==='darwin'){
    assert.match(cfg.node_bin,/^[/][A-Za-z0-9_./-]+$/);
    const mode=cfg.mac_launch??'ssh_nohup';
    assert.ok(['app','terminal','launch_agent','ssh_nohup'].includes(mode));
    const terminalLauncher=Buffer.from([
      '#!/bin/bash',
      'set -eu',
      'root=$(cd -- "$(dirname -- "$0")" && pwd -P)',
      'printf "%s\n" "$$" > "$root/launcher.pid"',
      `exec '${cfg.node_bin}' "$root/storage-delivery-worker.mjs" "$root" "$root/startup.json" < /dev/null > "$root/worker.jsonl" 2> "$root/worker.stderr.txt"`,
    ].join('\n')+'\n').toString('base64');
    const launch=mode==='app'?macApplicationLaunch():mode==='launch_agent'?macUserAgentLaunch():mode==='terminal'?[
      'test "$(/usr/bin/stat -f %Su /dev/console)" = "$(/usr/bin/id -un)"',
      `printf %s '${terminalLauncher}' | /usr/bin/base64 -D > "$root/storage-lab.command"`,
      '/bin/chmod u+x "$root/storage-lab.command"',
      '/usr/bin/open -g -a /System/Applications/Utilities/Terminal.app "$root/storage-lab.command"',
      'for attempt in 1 2 3 4 5 6 7 8 9 10; do',
      '  if test -s "$root/launcher.pid"; then break; fi',
      '  /bin/sleep 1',
      'done',
      'pid=$(/bin/cat "$root/launcher.pid")',
      'case "$pid" in ""|*[!0-9]*) exit 1;; esac',
    ]:[
      `/usr/bin/nohup '${cfg.node_bin}' "$root/storage-delivery-worker.mjs" "$root" "$root/startup.json" < /dev/null > "$root/worker.jsonl" 2> "$root/worker.stderr.txt" &`,
      'pid=$!',
    ];
    const launched=JSON.parse(ssh([
      'set -eu', 'umask 077',
      macStage(),
      'actual=$(/usr/bin/shasum -a 256 "$root/worker_lab" | /usr/bin/awk \x27{print $1}\x27)',
      `test "$actual" = '${startup.binary_sha256}'`,
      `test "$(/bin/cat "$root/source-revision.txt")" = '${workerSource}'`,
      'test ! -e "$root/startup.json"',
      'IFS= read -r boot; test -n "$boot"; test "${#boot}" -le 32768',
      'printf %s "$boot" > "$root/startup.json"',
      ...launch,
      // Keep the bootstrap session until the Worker saves its initial pairing.
      // Approval and all later Worker activity happen after this session exits.
      'for attempt in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do',
      '  if test -f "$root/profile/worker-enrollment.json" || ! /bin/kill -0 "$pid" 2>/dev/null; then break; fi',
      '  /bin/sleep 1',
      'done',
      'paired=false; if test -f "$root/profile/worker-enrollment.json"; then paired=true; fi',
      `printf '{"host":"Mac","pid":%s,"source":"${workerSource}","worker_sha256":"%s","paired_before_detach":%s,"launch":"${mode==='terminal'?'console_terminal':mode}"}\n' "$pid" "$actual" "$paired"`,
    ].join('\n'),JSON.stringify(startup)+'\n'));
    assert.equal(launched.worker_sha256,startup.binary_sha256);
    return launched;
  }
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
    "if ((Get-Content -LiteralPath (Join-Path $root 'source-revision.txt') -Raw).Trim() -ne '"+workerSource+"') {throw 'Staged source differs'}",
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
    "[ordered]@{host=$env:COMPUTERNAME;pid=$p.ProcessId;source='"+workerSource+"';worker_sha256=$actual} | ConvertTo-Json -Compress",
  ].join('\n');
  const launched=JSON.parse(ssh(command,JSON.stringify(startup)+'\n'));
  assert.equal(launched.worker_sha256,startup.binary_sha256);
  return launched;
}

function macStage(){
  assert.match(cfg.stage,/^[a-z0-9-]{1,64}$/);
  const parent=cfg.mac_stage_under_target?'rust/target/kvalah-mac-lab/':'';
  return `root="$HOME/Developer/kvalah-rust-lab/${parent}${cfg.stage}"`;
}

function macUserAgentLaunch(){
  const launchName='com.kvalah.lab.'+cfg.stage;
  return [
    ...macApplicationSetup(),
    "domain=gui/$(/usr/bin/id -u)",
    "label='"+launchName+"'",
    'launch="$root/worker-launch.plist"',
    'test ! -e "$launch"',
    '/usr/bin/plutil -create xml1 "$launch"',
    '/usr/bin/plutil -insert Label -string "$label" "$launch"',
    '/usr/bin/plutil -insert RunAtLoad -bool YES "$launch"',
    '/usr/bin/plutil -insert AssociatedBundleIdentifiers -array "$launch"',
    '/usr/bin/plutil -insert AssociatedBundleIdentifiers.0 -string "$label" "$launch"',
    '/usr/bin/plutil -insert ProgramArguments -array "$launch"',
    '/usr/bin/plutil -insert ProgramArguments.0 -string "$app/Contents/MacOS/worker-launcher" "$launch"',
    '/usr/bin/plutil -insert ProgramArguments.1 -string "$root/storage-delivery-worker.mjs" "$launch"',
    '/usr/bin/plutil -insert ProgramArguments.2 -string "$root" "$launch"',
    '/usr/bin/plutil -insert ProgramArguments.3 -string "$root/startup.json" "$launch"',
    '/usr/bin/plutil -insert StandardOutPath -string "$root/worker.jsonl" "$launch"',
    '/usr/bin/plutil -insert StandardErrorPath -string "$root/worker.stderr.txt" "$launch"',
    '/bin/launchctl bootstrap "$domain" "$launch"',
    "for attempt in 1 2 3 4 5 6 7 8 9 10; do",
    '  pid=$(/bin/launchctl print "$domain/$label" | /usr/bin/awk \'$1=="pid" && $2=="=" {print $3;exit}\')',
    '  if test -n "$pid"; then break; fi; /bin/sleep 1',
    'done',
    'case "$pid" in ""|*[!0-9]*) exit 1;; esac',
  ];
}

function macApplicationSetup(){
  const plist=Buffer.from(`<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.kvalah.lab.${cfg.stage}</string>
<key>CFBundleName</key><string>Kvalah Storage Lab</string>
<key>CFBundleExecutable</key><string>worker-launcher</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>LSUIElement</key><true/>
<key>NSLocalNetworkUsageDescription</key><string>Exchange signed Storage assignments with the authorized Kvalah laboratory Coordinator.</string>
</dict></plist>`).toString('base64');
  return [
    'test "$(/usr/bin/stat -f %Su /dev/console)" = "$(/usr/bin/id -un)"',
    'app="$root/Kvalah Storage Lab.app"',
    'test ! -e "$app"',
    '/bin/mkdir -p "$app/Contents/MacOS"',
    `printf %s '${plist}' | /usr/bin/base64 -D > "$app/Contents/Info.plist"`,
    `/bin/cp '${cfg.node_bin}' "$app/Contents/MacOS/worker-launcher"`,
    '/usr/bin/codesign --force --sign - "$app" >&2',
    '/usr/bin/codesign --verify --deep --strict "$app"',
  ];
}

function macApplicationLaunch(){
  return [
    ...macApplicationSetup(),
    '/usr/bin/open -g -j "$app" --args "$root/mac-storage-app-worker.mjs" "$root"',
    'for attempt in 1 2 3 4 5 6 7 8 9 10; do',
    '  if test -s "$root/launcher.pid"; then break; fi',
    '  /bin/sleep 1',
    'done',
    'pid=$(/bin/cat "$root/launcher.pid")',
    'case "$pid" in ""|*[!0-9]*) exit 1;; esac',
  ];
}

async function gatherPhysical(){
  const remote=remotePlatform==='darwin'?
    `${macStage()}; /bin/cat "$root/worker.jsonl"`:[
    "$ProgressPreference='SilentlyContinue'",
    "$root=Join-Path $env:USERPROFILE 'Developer/kvalah-rust-lab/"+cfg.stage+"'",
    "$p=Join-Path $root 'worker.jsonl'",
    "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)",
    "if (Test-Path -LiteralPath $p) { $file=[IO.File]::Open($p,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::ReadWrite); try { $file.CopyTo([Console]::OpenStandardOutput()) } finally { $file.Dispose() } }",
  ].join('\n');
  const pending=receiver+'.incoming';
  for(let attempt=1;attempt<=3;attempt++){
    const child=spawn('ssh',remoteArgs(remote),{stdio:['ignore','pipe','ignore'],windowsHide:true});
    const closed=once(child,'close');
    const timer=setTimeout(()=>child.kill(),120_000);
    try{
      const [copied,status]=await Promise.allSettled([
        pipeline(child.stdout,fs.createWriteStream(pending,{flags:'wx'})),closed
      ]);
      if(copied.status==='rejected')throw copied.reason;
      if(status.status==='rejected')throw status.reason;
      assert.equal(status.value[0],0,'Worker evidence collection failed');
      const size=fs.statSync(pending).size;
      assert.ok(size>0,'Worker evidence was empty');
      if(fs.existsSync(receiver)){
        assert.ok(size>=fs.statSync(receiver).size,'Worker evidence shrank');
      }
      await readLines(pending);
      const last=Buffer.alloc(1);
      const tail=fs.openSync(pending,'r');
      try{fs.readSync(tail,last,0,1,size-1);}finally{fs.closeSync(tail);}
      assert.equal(last[0],10,'Worker evidence ended in a partial record');
      const fd=fs.openSync(pending,'r+');
      try{fs.fsyncSync(fd);}finally{fs.closeSync(fd);}
      fs.renameSync(pending,receiver);
      return;
    }catch(error){
      log('worker_evidence_read_failed',{attempt,reason:error.code??'unavailable'});
      if(attempt===3)throw error;
    }finally{
      clearTimeout(timer);
      fs.rmSync(pending,{force:true});
    }
    await sleep(attempt*2500);
  }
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
  result.trials[name]={...job,queued_at:Date.now(),queued_mono_ms:performance.now(),source_sha256:artifact.artifact};
  log('storage_enqueued',{name,...job,layout:artifact.layout,artifact:artifact.artifact});
  update();
  return job;
}

async function drainJournal(){
  for(;;){
    const page=await coordinator.command({op:'storage_observation_page',epoch:journalEpoch,after:journalCursor,limit:192});
    if(page.gap||journalEpoch&&journalEpoch!==page.epoch){
      log('observation_gap',{cursor:journalCursor,expected_epoch:journalEpoch,current_epoch:page.epoch,oldest:page.oldest});
      throw Error(`Coordinator observation gap after ${journalCursor}; oldest ${page.oldest}`);
    }
    assert.match(page.epoch,/^[0-9a-f-]{36}$/);
    journalEpoch=page.epoch;
    if(!page.events.length)return;
    const lines=[];
    let nextCursor=journalCursor;
    for(const event of page.events){
      assert.equal(event.journal_seq,++nextCursor,'non-contiguous Coordinator observations');
      lines.push(JSON.stringify({coordinator_pid:coordinator.pid,coordinator_epoch:journalEpoch,...event})+'\n');
      if(event.event==='part_requested'){
        const state=requests.get(event.id)??{first:event.at};
        state.last=event;
        requests.set(event.id,state);
      }
    }
    const fd=fs.openSync(journalPath,'a');
    try{fs.writeFileSync(fd,lines.join(''));fs.fsyncSync(fd);}finally{fs.closeSync(fd);}
    journalCursor=nextCursor;
    if(journalCursor===page.latest)return;
  }
}

async function readLines(file){
  if(!fs.existsSync(file))return [];
  const lines=createInterface({input:fs.createReadStream(file,{encoding:'utf8'}),crlfDelay:Infinity});
  const records=[];
  for await(const line of lines)if(line)records.push(JSON.parse(line));
  return records;
}

async function observe(name,job,cancel=false){
  let durable=0,received=0,lastProgress=performance.now(),lastLogged=0;
  const observerBudget=controlOnly?loadSampleWindow+stall+60_000:window.job_ms+15_000;
  await wait(async()=>{
    const status=await coordinator.command({op:'storage_status',id:job.id});
    const worker=await coordinator.command({op:'device',device});
    await drainJournal();
    const bytes=worker.metrics?.storage_delivery;
    if(bytes?.id===job.id&&(bytes.durable_bytes>durable||bytes.received_bytes>received)){
      durable=Math.max(durable,bytes.durable_bytes);
      received=Math.max(received,bytes.received_bytes);
      lastProgress=performance.now();
    }
    if(performance.now()-lastLogged>=10_000){
      lastLogged=performance.now();
      log('delivery_status',{name,...status,observed_durable_bytes:durable,observed_received_bytes:received});
      let target;
      do{
        const {decision_page:page,...pacing}=await coordinator.command({
          op:'storage_traffic',decision_epoch:pacingEpoch,decision_after:pacingCursor,decision_limit:128,
        });
        if(target===undefined)log('pacing',{id:job.id,...pacing});
        if(!page)break;
        if(page.gap||pacingEpoch!==undefined&&pacingEpoch!==page.epoch){
          log('pacing_observation_gap',{epoch:pacingEpoch,actual_epoch:page.epoch,cursor:pacingCursor,oldest:page.oldest,latest:page.latest});
          throw Error('Coordinator pacing decision gap');
        }
        pacingEpoch=page.epoch;
        target??=page.latest;
        for(const decision of page.decisions){
          assert.equal(decision.seq,++pacingCursor,'non-contiguous pacing decisions');
          log('pacing_decision',decision);
        }
        if(pacingCursor<target)assert.ok(page.decisions.length,'empty pacing page before target');
      }while(pacingCursor<target);
    }
    if(cancel&&status.state==='active'){
      const request=requests.get(job.id);
      const inFlight=request?.last?.index>=2&&Date.now()-request.first>=loadSampleWindow
        &&Date.now()-request.last.at<1500?request.last:null;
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
      Object.assign(result.trials[name],{coordinator:status,wall_ms:performance.now()-result.trials[name].queued_mono_ms});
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
    return worker.state==='active'&&worker.capabilities?.storage_delivery_v1;
  },75_000,'bootstrap BLOCKED before active signed Storage heartbeat');
  result.stage='saved_profile_ready';
  log('registered_worker_ready',{device});
  if(bootstrapOnly){
    const probe=await wait(async()=>{
      if(physical)await gatherPhysical();
      const evidence=await readLines(receiver);
      return evidence.find(event=>event.kind==='bootstrap_control');
    },25_000,'registered Worker did not record its signed Control probe');
    assert.ok(Number.isFinite(probe?.rtt_ms),'registered Worker did not complete its signed Control probe');
    result.registration={status:'PASS',device,control_rtt_ms:probe.rtt_ms};
    result.stage='complete';
  }else{
  const bounds=await coordinator.command({op:'storage_traffic'});
  if(physical)assert.equal(bounds.pacer?.automatic,true);
  if(sizeMiB>32){
    const measured=JSON.parse(fs.readFileSync(cfg.preflight_result,'utf8'));
    assert.equal(measured.source,source);
    assert.equal(measured.coordinator_sha256,workerHashes.coordinator_sha256);
    assert.equal(measured.worker_sha256,workerHashes.worker_sha256);
    assert.equal(measured.storage,'PASS');
    assert.equal(measured.physical,true);
    assert.equal(measured.remote_platform,remotePlatform);
    assert.equal(measured.receiver_host,result.bootstrap.host);
    const sample=measured.trials.normal;
    const goodput=sample.bytes*1000/sample.wall_ms;
    const eta_ms=Math.ceil(expected*1.25/goodput*1000);
    const registered=await coordinator.command({op:'device',device});
    const remainingTraffic=registered.metrics?.traffic_remaining;
    result.large_gate={goodput_bytes_s:goodput,eta_ms,reserve:1.25,signed_job_ms:window.job_ms,
      maximum_job_ms:bounds.maximum_job_ms,bytes:expected,
      signed_remaining_traffic_bytes:remainingTraffic??null};
    result.stage='size_preflight';
    if(!Number.isSafeInteger(remainingTraffic)||remainingTraffic<expected){
      throw Error('Signed Worker traffic budget cannot admit the planned file');
    }
    if(eta_ms>Math.min(window.job_ms,bounds.maximum_job_ms))throw Error('Measured goodput cannot meet the signed job deadline');
    if(cfg.disk_available_bytes<expected||fs.statfsSync(root).bavail*fs.statfsSync(root).bsize<expected*2){
      throw Error('Measured available disk does not fit the receiver and source CAS');
    }
  }
  result.receiver_host=result.bootstrap.host;
  const controlNames=Array.from({length:controlJobs},(_,i)=>i===0?'normal':'control-'+(i+1));
  const files=(single||controlOnly?controlNames:['normal','restart','cancel']).map(fixture);
  const artifacts=[];
  for(const file of files){
    const published=await coordinator.command({op:'storage_publish',file:file.file,chunk_bytes});
    assert.equal(published.artifact,file.sha256);
    assert.equal(published.bytes,expected);
    artifacts.push(published);
    log('replica_published',{...published,seed:file.seed});
  }
  result.replicas={sources:artifacts};
  if(sizeMiB<=32){
    const alternate=await coordinator.command({op:'storage_publish',file:files[0].file,chunk_bytes:4*2**20});
    assert.equal(alternate.artifact,artifacts[0].artifact);
    assert.notEqual(alternate.layout,artifacts[0].layout);
    result.replicas.coarse=alternate;
  }
  await sleep(idleSampleWindow);
  result.stage=controlOnly?'control_load':'normal';
  await observe('normal',await assigned('normal',artifacts[0]),controlOnly);
  if(!single&&!controlOnly){
    result.stage='restart';
    if(pairedDiagnostics)await sleep(6500);
    await observe('restart',await assigned('restart',artifacts[1]));
    result.stage='cancel';
    if(pairedDiagnostics)await sleep(6500);
    await observe('cancel',await assigned('cancel',artifacts[2]),true);
    result.stage='after_cancel';
    if(pairedDiagnostics)await sleep(6500);
    await observe('after_cancel',await assigned('after_cancel',artifacts[2]));
  }else if(controlJobs>1){
    for(let i=1;i<controlJobs;i++){
      if(pairedDiagnostics)await sleep(3000);
      result.stage=controlNames[i];
      await observe(controlNames[i],await assigned(controlNames[i],artifacts[i]));
    }
  }
  result.stage='worker_evidence';
  await sleep(4000);
  if(physical){
    try{await gatherPhysical();result.evidence_collection='PASS';}
    catch(error){result.evidence_collection='BLOCKED';throw error;}
  }
  else if(localChild.exitCode===null)await Promise.race([once(localChild,'exit'),sleep(15_000)]);
  result.stage='verify';
  await drainJournal();
  const events=await readLines(journalPath);
  if(sizeMiB<=32)fs.writeFileSync(path.join(root,'coordinator-events.json'),JSON.stringify(events,null,2)+'\n');
  const observations=await readLines(receiver);
  assert.ok(!observations.some(event=>event.kind==='observation_gap'),'Worker observation gap');
  const ledgers=observations.filter(event=>event.kind==='ledger_after_interrupt');
  assert.equal(ledgers.length,controlOnly?0:!single||cfg.restart_first?1:0);
  const delivered=controlOnly?[]:single?controlNames:['normal','restart','after_cancel'];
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
  }else if(verifyExpiry){
    assert.ok(normalEvents.some(event=>event.event==='grant_issued'&&event.at>normal.coordinator.first_lease_expires));
    assert.ok(normalEvents.some(event=>event.event==='part_rejected'&&event.code==='LEASE_EXPIRED'));
    assert.ok(normal.coordinator.finished_at>normal.coordinator.first_lease_expires);
    normal.old_grant_refused=true;
    normal.past_first_lease=true;
    normal.grants=normalEvents.filter(event=>event.event==='grant_issued').length;
  }
  if(!controlOnly&&(!single||cfg.restart_first)){
    const restart=result.trials[cfg.restart_first?'normal':'restart'];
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
    const verified=observations.find(event=>event.kind==='storage_file_verified'&&event.id===restart.id);
    restart.wall_after_restart_ms=verified.mono_ms-fresh[1].mono_ms;
    restart.durable_at_interrupt=ledger.indices;
    restart.reused_after_restart=reused;
  }
  if(!single&&!controlOnly){
    const cancelled=result.trials.cancel;
    assert.ok(cancelled.cancel&&cancelled.worker_cancel_observed_at);
    assert.ok(!events.some(event=>event.id===cancelled.id&&event.event==='part_requested'
      &&event.at>cancelled.cancel.at));
    assert.ok(observations.some(event=>event.kind==='storage_progress'&&event.transfer.id===cancelled.id
      &&event.transfer.phase==='cancelled'&&event.transfer.error==='STOPPED'));
  }
  if(cfg.ack_loss){
    const dropped=observations.find(event=>event.kind==='completion_ack_lost');
    const replayed=observations.find(event=>event.kind==='storage_progress'
      &&event.transfer.events.some(item=>item.event==='completion_replayed'));
    assert.ok(dropped&&replayed&&replayed.transfer.id===normal.id);
    const commits=normalEvents.filter(event=>event.event==='completed');
    assert.equal(commits.length,1);
    assert.ok(!normalEvents.some(event=>event.event==='part_requested'&&event.journal_seq>commits[0].journal_seq));
    result.ack_loss={status:'PASS',commits:1,requests_after_commit:0};
  }
  const p95=values=>values.sort((a,b)=>a-b)[Math.ceil(values.length*0.95)-1];
  const controls=group=>observations.filter(event=>event.kind==='control_rtt'&&event.group===group)
    .map(event=>event.rtt_ms).filter(Number.isFinite);
  const idle=controls('idle'),loaded=controls('loaded');
  result.control_gate='NOT RUN';
  if(samples){
    result.control={idle_n:idle.length,loaded_n:loaded.length};
    if(idle.length===samples&&loaded.length===samples){
      Object.assign(result.control,{idle_p95_ms:p95(idle),loaded_p95_ms:p95(loaded)});
      result.control.delta_ms=result.control.loaded_p95_ms-result.control.idle_p95_ms;
      result.control_gate=result.control.delta_ms<=250?'PASS':'FAIL';
    }else result.control_gate='BLOCKED';
  }
  if(!controlOnly)result.storage='PASS';
  result.stage='complete';
  if(['BLOCKED','FAIL'].includes(result.control_gate))process.exitCode=1;
  log('acceptance_complete',{physical,control:result.control,control_gate:result.control_gate,bytes:expected});
  }
}catch(error){
  const failed=['bootstrap','size_preflight','worker_evidence'].includes(result.stage)?'BLOCKED':'FAIL';
  if(bootstrapOnly)result.registration={status:failed};
  else if(controlOnly)result.control_gate=failed;
  else result.storage=failed;
  result.error=error.message;
  if(physical&&result.bootstrap)try{await gatherPhysical();}catch{}
  if(coordinator)try{await drainJournal();}catch{}
  log('acceptance_stopped',{stage:result.stage,status:failed,error:result.error});
  process.exitCode=1;
}finally{
  update();
  if(active&&coordinator)try{await coordinator.command({op:'storage_cancel',id:active});}catch{}
  if(physical&&result.bootstrap&&result.stage!=='complete'){
    try{
      if(remotePlatform==='darwin')ssh(`${macStage()}; /usr/bin/touch "$root/stop.flag"`);
      else ssh(`$root=Join-Path $env:USERPROFILE 'Developer/kvalah-rust-lab/${cfg.stage}'; [IO.File]::WriteAllText((Join-Path $root 'stop.flag'),'')`);
    }catch{}
  }
  if(physical&&remotePlatform==='darwin'&&cfg.mac_launch==='launch_agent'){
    try{
      ssh('/bin/launchctl bootout "gui/$(/usr/bin/id -u)/com.kvalah.lab.'+cfg.stage+'"');
    }catch{}
  }
  if(localChild?.exitCode===null){
    fs.writeFileSync(path.join(root,'receiver','stop.flag'),'');
    await Promise.race([once(localChild,'exit'),sleep(5000)]);
  }
  await coordinator?.stop();
}
