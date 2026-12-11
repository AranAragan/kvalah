import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import {setTimeout as sleep} from 'node:timers/promises';
import {createComputeHost} from '../compute/host-client.mjs';
import {createCoordinatorService} from '../compute/coordinator/service.mjs';
import {createGovernor} from '../compute/governor/governor.mjs';
import {createWorker} from '../compute/worker/worker.mjs';
import {createIdentity,fileSecretBox} from '../compute/worker/identity.mjs';
import {pairWithCoordinator} from '../compute/worker/pair.mjs';
import {tmp} from './compute-helpers.mjs';

async function until(check,description,timeout=15000){
  const expiry=Date.now()+timeout;
  while(Date.now()<expiry){
    const value=await check();
    if(value)return value;
    await sleep(50);
  }
  assert.fail('Timed out: '+description);
}

test('Compute IPC exposes state before a slow device startup finishes', {timeout:15000},async t=>{
  const dir=tmp('kc-early-state-');
  let finish;
  const secretReady=new Promise(resolve=>{finish=resolve;});
  const host=createComputeHost({dir,onSecret:()=>secretReady});
  t.after(async()=>{finish(false);await host.close();fs.rmSync(dir,{recursive:true,force:true});});
  const early=await host.request('GET','state',{},{signal:AbortSignal.timeout(5000)});
  assert.equal(early.startup,'CHECKING_RUNTIME');
  assert.equal(early.participation,false);
  finish(false);
  const ready=await until(async()=>{
    const state=await host.request('GET','state',{});
    return !state.startup&&state;
  },'boot complete');
  assert.ok(ready.revision>early.revision);
});

test('signed heartbeat recovers across a TLS listener outage and respects local Governor pause', {timeout:65000},async t=>{
  const dir=tmp('kc-link-recovery-');
  const svc=createCoordinatorService({dir:path.join(dir,'coord')});
  const info=await svc.start({bindIp:'127.0.0.1',port:0});
  const identity=await createIdentity(path.join(dir,'identity'),fileSecretBox);
  const link=await pairWithCoordinator({pairing:svc.createPairing().pairing,identity,alias:'Recovery fixture'});
  svc.coord.approveDevice(identity.device_id);
  const workerDir=path.join(dir,'worker');
  const governor=createGovernor({stateDir:workerDir,policy:{only_idle:false,only_ac:false,pause_on_games:false}});
  governor.setEnabled(true);governor.setManualPause(true);
  governor.setSensors({ram_free_bytes:16*2**30});
  let probes=0;
  const worker=createWorker({stateDir:workerDir,identity,link,governor,
    refreshRuntime:async()=>{probes++;return true;},
    capabilities:()=>({backend:'torch-cpu-test',runtime_version:'fixture'}),
    startSidecar:()=>assert.fail('A connection check must not start a compute job.')});
  t.after(async()=>{await worker.stop();await svc.close();fs.rmSync(dir,{recursive:true,force:true});});
  const registered=()=>svc.coord.authDevice(identity.device_id);
  worker.start();
  await until(()=>worker.state.connection.state==='CONNECTED'&&worker.state.state==='PAUSED','first authenticated heartbeat');
  const session=registered().session_id,first=registered().last_heartbeat;
  assert.equal(registered().public_key,identity.public_key);
  await svc.stop();
  const fault=await until(()=>worker.state.connection.error,'the heartbeat transport failed');
  assert.equal(fault.code,'UNAVAILABLE');
  assert.equal(fault.source,'transport');
  assert.equal(worker.state.connection.state,'RETRY_WAIT');
  const port=Number(new URL(info.endpoint).port);
  await svc.start({bindIp:'127.0.0.1',port});
  await until(()=>worker.state.connection.state==='CONNECTED'&&registered().last_heartbeat>first,'signed recovery');
  assert.equal(registered().session_id,session);
  assert.equal(registered().public_key,identity.public_key);
  assert.equal(registered().state,'active');
  assert.equal(JSON.parse(registered().status).eligible,false);
  assert.equal(probes,0,'local manual pause still blocks the runtime probe');

  governor.setManualPause(false);
  governor.setSensors({ram_free_bytes:16*2**30});
  await until(()=>probes===1,'one runtime metadata verification after recovery');
  const other=svc.coord.startSession(identity.device_id);
  await until(()=>worker.state.connection.state==='BLOCKED','supersession is terminal');
  assert.equal(worker.state.connection.error.code,'SESSION_SUPERSEDED');
  assert.equal(registered().session_id,other.session_id,'the older Worker does not replace the newer session');
});

test('a registered Worker opens a replacement session only after a genuine missing-session response', {timeout:15000},async t=>{
  const dir=tmp('kc-session-recovery-'),opened=[];
  const governor=createGovernor({stateDir:dir,policy:{only_idle:false,only_ac:false,pause_on_games:false}});
  governor.setEnabled(true);governor.setManualPause(true);
  const signals=[];
  const worker=createWorker({stateDir:dir,identity:{device_id:'recovery-fixture'},governor,
    link:{endpoint:'https://127.0.0.1:1',project_id:'fixture',fingerprint:'fixture'},
    capabilities:()=>({runtime_version:'fixture'}),makeClient:()=>({
      bytes:{in:0,out:0},syncTime:async({signal})=>signals.push(signal),
      post:async(route,body)=>{
        if(route==='/v2/devices/session'){
          const id='session-'+opened.length;
          opened.push(id);
          return {session_id:id,state:'active'};
        }
        assert.equal(route,'/v2/devices/heartbeat');
        if(body.session_id===opened[0])throw Object.assign(Error('server has no recorded session'),{code:'SESSION_REQUIRED',httpStatus:409});
        return {state:'active'};
      }
    })});
  t.after(async()=>{await worker.stop();fs.rmSync(dir,{recursive:true,force:true});});
  worker.start();
  await until(()=>worker.state.connection.state==='CONNECTED','replacement authenticated session');
  assert.deepEqual(opened,['session-0','session-1']);
  assert.equal(signals.length,2);
  assert.equal(worker.state.connection.error,null);
  assert.equal(worker.state.connection.retry_at,null);
});
