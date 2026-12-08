import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';
import { promisify } from 'node:util';
import { persistEvidence, rollingJournal } from './storage-journal.mjs';

const [mode, sourceRoot, ...args] = process.argv.slice(2);
const at = file => pathToFileURL(path.resolve(sourceRoot, file)).href;
const sha256 = bytes => createHash('sha256').update(bytes).digest('hex');
const shellQuote = value => "'" + value.replaceAll("'", "'\"'\"'") + "'";
const mib = Number(args[mode==='server' ? 2 : mode==='client' ? 5 : -1]??2);
assert.ok([2,32].includes(mib));
const bytes = Buffer.alloc(mib * 1024 * 1024, 0x65);
const digest = sha256(bytes);
const chunk = (mib===32?512:256)*1024;
const window = mib===32 ? { grant_ms:26000, lease_ms:85000, job_ms:480000 }
  : { grant_ms:26000, lease_ms:35000, job_ms:180000 };

async function bounded(label, ms, work) {
  let timer;
  try {
    return await Promise.race([work(),new Promise((_,reject)=>{
      timer=setTimeout(()=>reject(Error(label+' exceeded '+ms+' ms')),ms);
    })]);
  } finally {
    clearTimeout(timer);
  }
}

function evidencePath(ticket) {
  assert.match(ticket, /^[0-9a-f-]{36}$/);
  return path.resolve(sourceRoot, 'build', 'native-storage-lan', ticket);
}

async function tail(file, limit) {
  const log=await fs.open(file,'r').catch(error=>{
    if(error.code==='ENOENT')return null;
    throw error;
  });
  if(!log)return null;
  try {
    const {size}=await log.stat();
    const buffer=Buffer.alloc(Math.min(size,limit));
    const {bytesRead}=await log.read(buffer,0,buffer.length,size-buffer.length);
    return {text:buffer.subarray(0,bytesRead).toString('utf8'),truncated:size>limit};
  } finally {
    await log.close();
  }
}

// A stalled SSH session cannot shorten the signed assignment window or
// prevent the local observer from saving evidence before teardown.
export async function observe(server, device, job, cancelMs, checkpoint, jobMs=window.job_ms) {
  const started=performance.now();
  const deadline=started+jobMs+2000;
  let assignment,cancelIssued=false,error,commandLost=false;
  const call=(input,remaining)=> {
    if(commandLost)throw Error('local Coordinator command stream unavailable');
    return bounded(input.op,Math.min(remaining,4000),()=>server.command(input)).catch(error=>{
      if(!error.code)commandLost=true;
      throw error;
    });
  };
  const events = rollingJournal('events','journal_seq');
  const decisions = rollingJournal('decisions','seq');
  let checkpointError;
  let pendingCheckpoint;
  const journalPage = (epoch,after,remaining) => call({
    op:'storage_observation_page',epoch,after,limit:128,
  },remaining);
  const decisionPage = async (epoch,after,remaining) => (await call({
    op:'storage_traffic',decision_epoch:epoch,decision_after:after,decision_limit:128,
  },remaining)).decision_page;
  let nextSample = started;
  try {
    while(performance.now()<deadline) {
      const remaining=Math.max(1,deadline-performance.now());
      if(cancelMs!==null&&!cancelIssued&&performance.now()-started>=cancelMs){
        await call({op:'storage_cancel',id:job.id},remaining);
        cancelIssued=true;
      }
      assignment=await call({op:'storage_status',id:job.id},remaining);
      if(['completed','cancelled','expired'].includes(assignment.state))break;
      if(performance.now()>=nextSample){
        const sampleDeadline=Math.min(deadline,performance.now()+3000);
        const journal=await events.collect(journalPage,sampleDeadline);
        const pacing=await decisions.collect(decisionPage,sampleDeadline);
        if(!pendingCheckpoint) {
          const snapshot={job,assignment,journal,pacing,cancel_issued:cancelIssued,
            wall_ms:Math.round(performance.now()-started),terminal:false};
          pendingCheckpoint=Promise.resolve().then(()=>checkpoint(snapshot))
            .finally(()=>{pendingCheckpoint=undefined;});
          try {
            await bounded('rolling checkpoint',Math.min(1000,Math.max(1,deadline-performance.now())),
              ()=>pendingCheckpoint);
          } catch(failure) {
            checkpointError??=failure.message;
          }
        }
        nextSample=performance.now()+5000;
      }
      await sleep(250);
    }
    if(assignment?.state!=='completed'&&!(cancelIssued&&assignment?.state==='cancelled')) {
      error='Coordinator assignment ended in '+(assignment?.state??'unknown')+' state';
    }
  } catch(failure) {
    error=failure.message;
    // Losing the in-host observer cannot shorten the actual job.
    // An observer or command-stream failure has no authority to end the job.
    await sleep(Math.max(0,deadline-performance.now()));
  }
  const wallMs=Math.round(performance.now()-started);
  const captureDeadline=performance.now()+20000;
  const journal=await events.collect(journalPage,captureDeadline);
  const pacing=await decisions.collect(decisionPage,captureDeadline);
  const missing={};
  if(checkpointError)missing.rolling_checkpoint=checkpointError;
  const optional=async(key,input)=>{
    const remaining=Math.floor(captureDeadline-performance.now());
    if(remaining<=0){missing[key]='capture_deadline';return null;}
    try{return await call(input,remaining);}
    catch(failure){missing[key]=failure.message;return null;}
  };
  const quota=await optional('worker_quota',{op:'device',device});
  const pacer=await optional('pacer',{op:'storage_traffic'});
  return {job,assignment,cancel_issued:cancelIssued,wall_ms:wallMs,error:error??null,
    journal,pacing,worker_quota:quota?.metrics?.traffic_remaining,pacer,missing};
}

async function startServer() {
  const [binary, bindIp, , ticket] = args;
  assert.match(bindIp, /^192\.168\.\d{1,3}\.\d{1,3}$/);
  const evidence=evidencePath(ticket);
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'kvalah-lan-coordinator-'));
  const { keys, lab } = await import(at('rust/tests/rust04/lab.mjs'));
  const commands = createInterface({ input: process.stdin, crlfDelay: Infinity });
  process.stdout.on('error',error=>{if(error.code!=='EPIPE')process.exitCode=1;});
  process.on('SIGHUP',()=>{});
  let server;
  try {
    server = await lab(binary, path.join(root, 'profile'), { identity: { ...keys(), bind_ip:bindIp } });
    const ip = new URL(server.endpoint).hostname;
    assert.equal(ip, bindIp);
    const file = path.join(root, 'synthetic-storage.bin');
    await fs.writeFile(file, bytes);
    const asset = await server.command({ op:'storage_publish', file, chunk_bytes:chunk });
    assert.equal(asset.artifact, digest);
    const invite = await server.command({ op:'pair' });
    const { pairingString } = await import(at('compute/worker/client.mjs'));
    process.stdout.write(JSON.stringify({
      ready:true, endpoint:server.endpoint, layout:asset.layout, sha256:digest, bytes:bytes.length,
      pairing:pairingString({ ...server, code:invite.code }),
    })+'\n');
    for await (const line of commands) {
      const input = JSON.parse(line);
      if (input.op === 'finish') break;
      try {
        if (input.op === 'enqueue') {
          const cancelMs=input.cancel_after_ms;
          assert.ok(cancelMs===null||(Number.isSafeInteger(cancelMs)&&cancelMs>=1000&&cancelMs<window.job_ms));
          const value=await server.command({ op:'storage_enqueue', device:input.device,
            artifact:asset.artifact, layout:asset.layout, window });
          process.stdout.write(JSON.stringify({ value })+'\n');
          const proof=await observe(server,input.device,value,cancelMs,
            progress=>persistEvidence(evidence+'.checkpoint.json',{ticket,progress}));
          const stderr=await tail(evidence+'.stderr.log',2*1024*1024);
          const result={ticket,proof,stderr};
          await persistEvidence(evidence+'.json',result);
          process.stdout.write(JSON.stringify(result)+'\n');
          break;
        } else {
          assert.ok(['approve','device','storage_traffic'].includes(input.op));
          const value=await server.command(input);
          process.stdout.write(JSON.stringify({ value })+'\n');
        }
      } catch (error) {
        process.stdout.write(JSON.stringify({ error:error.code??'LAB_FAILURE' })+'\n');
      }
    }
  } finally {
    commands.close();
    if(server)await bounded('Coordinator cleanup',4000,()=>server.stop()).catch(async error=>{
      process.stderr.write('Coordinator cleanup: '+error.message+'\n');
      await server.crash().catch(()=>{});
    });
    await fs.rm(root, { recursive:true, force:true, maxRetries:5, retryDelay:100 })
      .catch(error=>process.stderr.write('Coordinator profile cleanup: '+error.code+'\n'));
  }
}

async function startClient() {
  const [executable, target, remoteRoot, bind, report, , cancelAfter] = args;
  assert.match(target, /^[A-Za-z0-9._-]+@192\.168\.\d{1,3}\.\d{1,3}$/);
  assert.match(bind, /^192\.168\.\d{1,3}\.\d{1,3}$/);
  assert.ok(remoteRoot.startsWith('/')&&!/[\r\n]/.test(remoteRoot));
  const cancelMs=cancelAfter===undefined?null:Number(cancelAfter);
  assert.ok(cancelMs===null||(Number.isSafeInteger(cancelMs)&&cancelMs>=1000&&cancelMs<window.job_ms));
  const { launch, until } = await import(at('scripts/compute-desktop-review.mjs'));
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'kvalah-lan-desktop-'));
  const node=shellQuote(process.env.KVALAH_LAB_REMOTE_NODE??'node');
  const ticket=randomUUID();
  const evidenceDir='build/native-storage-lan';
  const serverLog=evidenceDir+'/'+ticket+'.stderr.log';
  const remote = [
    'cd '+shellQuote(remoteRoot),
    'umask 077',
  ];
  const run = [...remote,
    'mkdir -p '+shellQuote(evidenceDir),
    'export KVALAH_LAB_PROFILE_PHASES=1',
    'exec /usr/bin/nohup '+node+' scripts/lab/native-storage-lan.mjs server "$PWD" "$PWD/build/release/examples/coordinator_lab" '+bind+' '+mib+' '+ticket+' 2>'+shellQuote(serverLog),
  ].join(' && ');
  const sshBind=process.env.KVALAH_LAB_SSH_BIND;
  if(sshBind)assert.match(sshBind,/^192\.168\.\d{1,3}\.\d{1,3}$/);
  const sshArgs=['-o','BatchMode=yes','-o','StrictHostKeyChecking=yes','-o','ConnectTimeout=8',
    ...(sshBind?['-b',sshBind]:[]),'-T',target];
  const control = spawn('ssh', [...sshArgs,run],
    { windowsHide:true, stdio:['pipe','pipe','pipe'] });
  const done = once(control, 'exit');
  done.catch(()=>{});
  control.stdin.on('error',()=>{});
  let diagnostic='';
  let stderrTruncated=false;
  control.stderr.setEncoding('utf8').on('data', text=> {
    diagnostic+=text;
    if(diagnostic.length>2*1024*1024){
      stderrTruncated=true;
      diagnostic=diagnostic.slice(-2*1024*1024);
    }
  });
  const lines = createInterface({ input:control.stdout, crlfDelay:Infinity })[Symbol.asyncIterator]();
  const milestones=[];
  const started=performance.now();
  const record=(phase,details={})=>milestones.push({phase,elapsed_ms:Math.round(performance.now()-started),...details});
  let app, job, proof, assignment, device, terminalError, serverStderr,workerSnapshot, usedPolicy;
  let controlBaseline=[];
  const workerEvents=new Map();
  let workerEventsTruncated=false;

  async function read(timeout=8000) {
    const line=await bounded('Coordinator management response',timeout,()=>lines.next());
    assert.ok(!line.done, 'Coordinator management exited');
    const response=JSON.parse(line.value);
    assert.ok(!response.error, response.error);
    return response;
  }
  async function command(input) {
    control.stdin.write(JSON.stringify(input)+'\n');
    return (await read()).value;
  }
  async function request(route, body) {
    const response=await app.evaluate(`(async()=>{
      const input=${JSON.stringify(body??null)};
      const options={headers:{'X-Local-Token':await window.kvalahDesktop.getToken()}};
      if(input!==null){options.method='POST';options.headers['Content-Type']='application/json';options.body=JSON.stringify(input);}
      const request=await fetch(${JSON.stringify('/api/compute/v2/'+route)},options);
      return {status:request.status,body:await request.json()};
    })()`);
    assert.equal(response.status,200,JSON.stringify(response.body));
    return response.body;
  }
  async function sampleWorker() {
    if(!app)return;
    try {
      workerSnapshot=await bounded('Worker diagnostics',3000,()=>request('diagnostics'));
      for(const event of workerSnapshot.storage_delivery?.events??[]){
        const key=JSON.stringify(event);
        if(workerEvents.has(key))continue;
        if(workerEvents.size===4096){workerEventsTruncated=true;break;}
        workerEvents.set(key,event);
      }
    } catch(error) {
      record('worker_diagnostic_error',{message:error.message});
    }
  }

  async function readEvidence(mode='terminal') {
    const fetch=[...remote,'exec '+node+' scripts/lab/native-storage-lan.mjs evidence "$PWD" '+ticket+
      (mode==='terminal'?'':' '+mode)].join(' && ');
    const {stdout}=await promisify(execFile)('ssh',[...sshArgs,fetch],{
      timeout:8000,windowsHide:true,maxBuffer:8*1024*1024,
    });
    const result=JSON.parse(stdout);
    assert.equal(result.ticket,ticket);
    return result;
  }

  async function waitForProof(queuedAt) {
    const deadline=queuedAt+window.job_ms+36000;
    let outcome;
    if(process.env.KVALAH_LAB_DROP_SSH==='1'){
      control.kill();
      outcome={error:Error('intentional management disconnect')};
    } else {
      read(Math.max(1,deadline-performance.now()-10000)).then(result=>{outcome={result};},error=>{outcome={error};});
    }
    let nextRecovery=0,error;
    while (performance.now()<deadline) {
      if(outcome?.result)return outcome.result;
      if(outcome?.error&&performance.now()>=nextRecovery) {
        if(!error)record('management_interrupted',{message:outcome.error.message});
        try {
          const recovered=await readEvidence();
          if(recovered.proof){record('evidence_recovered');return recovered;}
        } catch(failure){error=failure;}
        error??=outcome.error;
        nextRecovery=performance.now()+8000;
      }
      await sampleWorker();
      await sleep(1800);
    }
    throw error??Error('Coordinator terminal evidence missing after the assignment window');
  }
  try {
    const ready=await read();
    assert.equal(ready.sha256,digest);
    record('remote_asset_ready', { sha256:digest, bytes:bytes.length, layout:ready.layout });
    app=await launch(executable, { args:['--rust-storage'], env:{ KVALAH_TEST_ROOT:root } });
    await until(()=>app.evaluate('Boolean(window.kvalahDesktop&&window.kvCompute)'), 'ordinary Storage UI');
    await request('feature',{ enabled:true });
    const paired=await request('link/pair',{ pairing:ready.pairing });
    device=paired.link.device_id;
    assert.equal(paired.test_mode,false);
    record('enrolled',{ device });
    await command({ op:'approve',device });
    const allowed=await request('consent/accept',{ project_id:paired.link.project_id,
      text_revision:paired.consent.text.text_revision, compute:false, storage_delivery:true, prepare:false });
    const policy=await request('policy',{ revision:allowed.policy.revision,
      policy:{ profile:'custom', only_idle:false, pause_on_games:false } });
    assert.equal(allowed.policy.min_free_ram_gib,policy.policy.min_free_ram_gib);
    assert.equal(allowed.policy.daily_traffic_mb,policy.policy.daily_traffic_mb);
    usedPolicy=policy.policy;
    await sampleWorker();
    await until(async()=>{
      const state=await request('state');
      return state.worker?.transfer_ready&&!state.worker.transfer_blocking_reason;
    }, 'active Native Storage');
    const before=await command({ op:'device',device });
    record('heartbeat',{ available_ram_bytes:before.metrics.ram_available_bytes,
      ram_sample_age_ms:before.metrics.ram_sample_age_ms, quota_remaining:before.metrics.traffic_remaining });
    const baselineUntil=performance.now()+40000;
    while(performance.now()<baselineUntil&&controlBaseline.length<20){
      const page=(await command({op:'storage_traffic',decision_after:0,decision_limit:64})).decision_page;
      controlBaseline=(page?.decisions??[]).filter(event=>event.link_sample&&
        event.link_sample.data_in_flight===false&&event.reason!=='link_out_of_order');
      await sleep(1500);
    }
    record('control_baseline',{samples:controlBaseline.length,last_decision:controlBaseline.at(-1)?.seq});
    await sampleWorker();
    const workerBaseline=workerSnapshot?.worker_peak_rss_bytes;
    record('worker_memory_baseline',{peak_rss_bytes:workerBaseline});
    job=await command({op:'enqueue',device,cancel_after_ms:cancelMs});
    record('queued',{ id:job.id });
    const final=await waitForProof(performance.now());
    assert.equal(final.ticket,ticket);
    proof=final.proof;
    serverStderr=final.stderr;
    assert.equal(proof.job.id,job.id);
    assignment=proof.assignment;
    assert.ok(!proof.error,proof.error);
    assert.equal(assignment.artifact,digest);
    assert.equal(assignment.bytes,bytes.length);
    if(!proof.cancel_issued){
      assert.equal(assignment.state,'completed');
      assert.ok(Number.isFinite(proof.wall_ms)&&proof.wall_ms<=window.job_ms,
        'Completion exceeded the original Storage job window');
    }
    record(assignment.state,{id:job.id,generation:assignment.generation});
  } catch(error) {
    terminalError=error;
    record('failed',{message:error.message});
  } finally {
    try {
      await sampleWorker();
      if(!serverStderr)serverStderr=(await readEvidence('stderr').catch(()=>null))?.stderr;
      const retained=proof?null:(await readEvidence('checkpoint').catch(()=>null))?.progress;
      const missing={...proof?.missing};
      if(!workerSnapshot)missing.worker='not_available';
      if(!assignment)missing.assignment='not_available';
      if(proof?.worker_quota===undefined)missing.worker_quota??='not_available';
      const unavailable={pages:[],complete:false,reason:'Coordinator terminal evidence unavailable'};
      const diagnostics={assignment,worker:workerSnapshot,worker_events:[...workerEvents.values()],
        worker_events_truncated:workerEventsTruncated,worker_quota:proof?.worker_quota,
        journal:proof?.journal??retained?.journal??unavailable,
        pacing:proof?.pacing??retained?.pacing??unavailable,pacer:proof?.pacer,
        checkpoint_wall_ms:retained?.wall_ms,missing};
      const events=diagnostics.journal?.pages.flatMap(page=>page.events)??[];
      const requested=events.filter(event=>event.event==='part_requested').map(event=>event.index);
      const queued=milestones.find(event=>event.phase==='queued');
      const load=diagnostics.pacing?.pages.flatMap(page=>page.decisions)
        .filter(event=>event.seq>(controlBaseline.at(-1)?.seq??0)&&
          event.link_sample?.data_in_flight&&event.reason!=='link_out_of_order')??[];
      const p95=events=>{
        const sorted=events.map(event=>event.link_sample.control_rtt_ms).sort((a,b)=>a-b);
        return sorted.length>=10?sorted[Math.ceil(sorted.length*0.95)-1]:null;
      };
      const idleP95=p95(controlBaseline),loadedP95=p95(load);
      await fs.writeFile(report,JSON.stringify({
        status:terminalError?(proof?'FAIL':'BLOCKED'):proof.cancel_issued?'CANCELLED':'PASS',
        source:process.env.KVALAH_CANDIDATE_SHA, bytes:bytes.length, sha256:digest,
        data_plane:'signed pinned HTTPS',payload_via_ssh:false,chunk_bytes:chunk,window,policy:usedPolicy,
        control:{endpoint:'/v2/devices/link-sample',idle_probe_interval_ms:1500,active_probe_interval_ms:500,
          baseline:controlBaseline,under_load_samples:load.length,baseline_p95_ms:idleP95,
          under_load_p95_ms:loadedP95,additional_p95_ms:idleP95===null||loadedP95===null?null:loadedP95-idleP95},
        wall_ms:proof?.wall_ms??(queued?milestones.at(-1).elapsed_ms-queued.elapsed_ms:null),
        first_lease_crossed:assignment?.first_lease_expires==null?null:
          (assignment.finished_at??Date.now())>assignment.first_lease_expires,
        part_requests:requested.length,distinct_parts:new Set(requested).size,
        error:terminalError?.message??null,milestones,assignment,diagnostics,
        ticket,stderr_truncated:stderrTruncated||serverStderr?.truncated===true,
      },null,2)+'\n');
      await fs.writeFile(report+'.coordinator.stderr.log',diagnostic+(serverStderr?.text??''));
      const log=await tail(path.join(root,'rust-storage','logs','desktop.log'),256*1024);
      if(log)await fs.writeFile(report+'.worker.stderr.log',log.text);
    } catch(error) {
      process.stderr.write('Evidence capture: '+error.message+'\n');
      terminalError??=error;
    } finally {
      app?.quit();
      control.stdin.end('{"op":"finish"}\n');
      const watchdog=setTimeout(()=>control.kill(),4000);
      try{await done.catch(error=>process.stderr.write('Coordinator cleanup: '+error.message+'\n'));}
      finally{clearTimeout(watchdog);}
    }
    if(terminalError)throw terminalError;
  }
}

if(mode==='server')await startServer();
else if(mode==='client')await startClient();
else if(mode==='evidence'){
  const [ticket,mode]=args;
  const evidence=evidencePath(ticket);
  const result=await fs.readFile(evidence+(mode==='checkpoint'?'.checkpoint.json':'.json'),'utf8').catch(error=>{
    if(error.code!=='ENOENT')throw error;
    return null;
  });
  const stderr=result===null&&mode==='stderr'?await tail(evidence+'.stderr.log',2*1024*1024):null;
  process.stdout.write(result??JSON.stringify({ticket,stderr})+'\n');
} else if(import.meta.main) throw Error('Expected server, client, or evidence');
