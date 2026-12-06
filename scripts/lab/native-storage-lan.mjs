import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { pathToFileURL } from 'node:url';

const [mode, sourceRoot, ...args] = process.argv.slice(2);
const at = file => pathToFileURL(path.resolve(sourceRoot, file)).href;
const sha256 = bytes => createHash('sha256').update(bytes).digest('hex');
const shellQuote = value => "'" + value.replaceAll("'", "'\"'\"'") + "'";
const mib = Number(args[mode==='server' ? 2 : 5]??2);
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

async function startServer() {
  const [binary, bindIp] = args;
  assert.match(bindIp, /^192\.168\.\d{1,3}\.\d{1,3}$/);
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'kvalah-lan-coordinator-'));
  const { keys, lab } = await import(at('rust/tests/rust04/lab.mjs'));
  const commands = createInterface({ input: process.stdin, crlfDelay: Infinity });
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
          const value=await server.command({ op:'storage_enqueue', device:input.device,
            artifact:asset.artifact, layout:asset.layout, window });
          process.stdout.write(JSON.stringify({ value })+'\n');
        } else {
          assert.ok(['approve','device','storage_status','storage_cancel',
            'storage_observation_page','storage_traffic'].includes(input.op));
          const value=await server.command(input);
          process.stdout.write(JSON.stringify({ value })+'\n');
        }
      } catch (error) {
        process.stdout.write(JSON.stringify({ error:error.code??'LAB_FAILURE' })+'\n');
      }
    }
  } finally {
    commands.close();
    await server?.stop().catch(error=>process.stderr.write('Coordinator cleanup: '+error.message+'\n'));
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
  const run = [
    'cd '+shellQuote(remoteRoot),
    'export KVALAH_LAB_PROFILE_PHASES=1',
    'exec '+node+' scripts/lab/native-storage-lan.mjs server "$PWD" "$PWD/build/release/examples/coordinator_lab" '+bind+' '+mib,
  ].join(' && ');
  const control = spawn('ssh', ['-o','BatchMode=yes','-o','StrictHostKeyChecking=yes','-o','ConnectTimeout=8',target,run],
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
  let app, job, assignment, device, terminalError, cancelIssued=false, controlUnavailable=false;

  async function read() {
    const line=await bounded('Coordinator management response',8000,()=>lines.next()).catch(error=>{
      controlUnavailable=true;
      throw error;
    });
    assert.ok(!line.done, 'Coordinator management exited');
    const response=JSON.parse(line.value);
    assert.ok(!response.error, response.error);
    return response;
  }
  async function command(input) {
    if(controlUnavailable)throw Error('Coordinator management stream unavailable');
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
  async function collectPages(fetch, entries, sequence, deadline) {
    const pages=[];
    let epoch,after=0,latest;
    for(let count=0;count<128;count++){
      const remaining=Math.floor(deadline-performance.now());
      if(remaining<=0)return {pages,complete:false,reason:'capture_deadline'};
      let page;
      try{page=await bounded('Journal page',remaining,()=>fetch(epoch,after));}
      catch(error){controlUnavailable=true;return {pages,complete:false,reason:error.message};}
      if(!page)return {pages,complete:false,reason:'journal_unavailable'};
      pages.push(page);
      if(page.gap){
        if(epoch!==undefined||page.oldest<=1)return {pages,complete:false,reason:'journal_epoch_or_gap'};
        epoch=page.epoch;latest=page.latest;after=page.oldest-1;
        continue;
      }
      epoch=page.epoch; latest??=page.latest;
      after=page[entries].at(-1)?.[sequence]??after;
      if(after>=latest)return {pages,complete:pages.every(item=>!item.gap),reason:pages[0].gap?'journal_prefix_evicted':null};
      if(!page[entries].length)return {pages,complete:false,reason:'journal_stopped_progressing'};
    }
    return {pages,complete:false,reason:'page_limit'};
  }
  async function capture() {
    const value={},missing={};
    const deadline=performance.now()+20000;
    const probes={
      assignment:()=>job ? command({op:'storage_status',id:job.id}) : null,
      worker:()=>app ? request('diagnostics') : null,
      worker_quota:async()=>device ? (await command({op:'device',device})).metrics?.traffic_remaining : null,
      journal:()=>collectPages((epoch,after)=>command({op:'storage_observation_page',epoch,after,limit:128}),
        'events','journal_seq',deadline-25),
      pacing:()=>collectPages(async(epoch,after)=>(await command({
        op:'storage_traffic',decision_epoch:epoch,decision_after:after,decision_limit:128
      })).decision_page,'decisions','seq',deadline-25),
      pacer:()=>command({op:'storage_traffic'}),
    };
    for(const [key,probe] of Object.entries(probes)){
      const remaining=Math.floor(deadline-performance.now());
      if(remaining<=0){missing[key]='capture_deadline';continue;}
      try{
        const result=await bounded(key,remaining,async()=>probe());
        if(result===null||result===undefined)missing[key]='not_available';
        else value[key]=result;
      }catch(error){missing[key]=error.message;}
    }
    return {...value,missing};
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
    await until(async()=>{
      const state=await request('state');
      return state.worker?.transfer_ready&&!state.worker.transfer_blocking_reason;
    }, 'active Native Storage');
    const before=await command({ op:'device',device });
    record('heartbeat',{ available_ram_bytes:before.metrics.ram_available_bytes, quota_remaining:before.metrics.traffic_remaining });
    job=await command({op:'enqueue',device});
    record('queued',{ id:job.id });
    const queuedAt=performance.now();
    assignment=await until(async()=>{
      if(cancelMs!==null&&!cancelIssued&&performance.now()-queuedAt>=cancelMs){
        await command({op:'storage_cancel',id:job.id}); cancelIssued=true;
      }
      const task=await command({op:'storage_status',id:job.id});
      if(task.state==='cancelled'&&cancelIssued)return task;
      if(['cancelled','expired'].includes(task.state))throw Error('Storage assignment '+task.state);
      return task.state==='completed'&&task;
    }, 'signed Storage commit on the other host', window.job_ms+2000);
    assert.equal(assignment.artifact,digest);
    assert.equal(assignment.bytes,bytes.length);
    record(assignment.state,{id:job.id,generation:assignment.generation});
  } catch(error) {
    terminalError=error;
    record('failed',{message:error.message});
  } finally {
    try {
      const diagnostics=await capture();
      assignment??=diagnostics.assignment;
      const events=diagnostics.journal?.pages.flatMap(page=>page.events)??[];
      const requested=events.filter(event=>event.event==='part_requested').map(event=>event.index);
      const queued=milestones.find(event=>event.phase==='queued');
      await fs.writeFile(report,JSON.stringify({
        status:terminalError?(job?'FAIL':'BLOCKED'):cancelIssued?'CANCELLED':'PASS',
        source:process.env.KVALAH_CANDIDATE_SHA, bytes:bytes.length, sha256:digest,
        data_plane:'signed pinned HTTPS',payload_via_ssh:false,chunk_bytes:chunk,window,
        wall_ms:queued?milestones.at(-1).elapsed_ms-queued.elapsed_ms:null,
        first_lease_crossed:assignment?.first_lease_expires==null?null:
          (assignment.finished_at??Date.now())>assignment.first_lease_expires,
        part_requests:requested.length,distinct_parts:new Set(requested).size,
        error:terminalError?.message??null, milestones, assignment, diagnostics,stderr_truncated:stderrTruncated,
      },null,2)+'\n');
      await fs.writeFile(report+'.coordinator.stderr.log',diagnostic);
      const log=await fs.open(path.join(root,'rust-storage','logs','desktop.log'),'r').catch(()=>null);
      if(log){
        try{
          const size=(await log.stat()).size;
          const buffer=Buffer.alloc(Math.min(size,256*1024));
          const {bytesRead}=await log.read(buffer,0,buffer.length,size-buffer.length);
          await fs.writeFile(report+'.worker.stderr.log',buffer.subarray(0,bytesRead));
        }finally{await log.close();}
      }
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
else throw Error('Expected server or client');
