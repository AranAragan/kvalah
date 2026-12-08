import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import {until} from '../../../scripts/compute-desktop-review.mjs';
import {hashJSON} from '../../../compute/protocol/hash.mjs';
import {verifyJSON} from '../../../compute/protocol/sign.mjs';

export function assertAuthoritativeExpiry({deadline,lastRenew,coordinatorAt,observedAt,reason,acceptedReleases}){
  assert.ok(Number.isSafeInteger(deadline)&&deadline>0);
  assert.equal(lastRenew?.body?.expires,deadline,'deadline must match the final acknowledged renewal');
  assert.equal(acceptedReleases,0,'administrative release reached the Coordinator');
  assert.equal(reason,'LEASE_EXPIRED');
  assert.ok(Number.isSafeInteger(coordinatorAt)&&coordinatorAt>=deadline,'Coordinator retired before the renewable deadline');
  assert.ok(observedAt>=coordinatorAt,'status observation predates Coordinator retirement');
}

export async function exerciseTerminalRecovery(context) {
  const {result,profile,params,device,proxy,coordinator,open,close,read,compute,storage,scopes,executorLog,
    finish,setStage,expiryOnly=false}=context;
  result.evidence_kind='Packaged Windows signed HTTPS and durable outbox with controlled numerical executor';
  result.terminal_recovery=[];
  const storageRoot=path.join(profile,'rust-storage');
  const stores=(await fs.readdir(storageRoot,{withFileTypes:true})).filter(entry=>
    entry.isDirectory()&&/^compute-rust-worker(?:-[0-9a-f]{64})?$/.test(entry.name));
  assert.equal(stores.length,1,'the isolated profile must contain exactly one Worker store');
  const reservation=path.join(storageRoot,stores[0].name,'fusion-evaluation-outbox','evaluation-reservation');
  const executorCount=async()=> (await fs.readFile(executorLog,'utf8')).trim().split('\n').length;
  const initialInvocations=await executorCount();
  const exists=async file=>fs.access(file).then(()=>true,error=>{
    if(error.code==='ENOENT')return false;
    throw error;
  });
  const confirmed=(id,status,after)=>proxy.trace.find(event=>event.at>=after
    && event.event==='status_confirmed'&&event.body.assignment_id===id&&event.body.status===status);
  const event=(id,kind,after)=>proxy.trace.find(entry=>entry.at>=after&&entry.event===kind
    && entry.path.includes('/'+id+'/'));
  const waitReady=()=>until(async()=>{
    const state=await read();
    return state.worker?.connection_ready&&state.roles.evaluation.approved_preflights>0&&state;
  },'evaluation consent, runtime and approved calibration restored',135000);
  const place=async(label,retrySeconds=2)=>{
    setStage(label);
    proxy.stagingFault('blocked',retrySeconds);
    const when=Date.now();
    const run=await coordinator.command({op:'start_evaluation',request:{...params,operation:'evaluate'}});
    const state=await until(async()=>{
      const snapshot=await read();
      const compute=snapshot.worker?.lanes.compute;
      return compute?.phase==='STAGING'&&compute.assignment&&event(compute.assignment,'staging_blocked',when)&&snapshot;
    },'assigned Worker reached signed staging part',25000);
    const id=state.worker.lanes.compute.assignment;
    const context=JSON.parse(await fs.readFile(path.join(reservation,'reconciliation.json'),'utf8'));
    assert.equal(context.assignment.manifest.assignment_id,id);
    assert.equal(context.assignment.manifest.evaluation_id,run.id);
    assert.equal(state.worker.python_pid,null);
    return {id,run:run.id,when,context,started:state.worker.evaluation_invocations};
  };
  const cancelled=async(label,{reopen=false}={})=>{
    const current=await place(label);
    const {id,run,when}=current;
    proxy.failTerminalStatus(id,reopen?40:1);
    await coordinator.command({op:'control_evaluation',id,device,action:'cancel'});
    await until(()=>event(id,'status_503',when),'authenticated reconcile sees temporary HTTP 503',25000);
    const independent=await storage(device,label+'-storage');
    await until(async()=>(await coordinator.command({op:'storage_status',id:independent.id})).state==='completed',
      'Storage committed while Evaluation recovery was pending',30000);
    if(reopen){
      await fs.access(path.join(reservation,'reconciliation.json'));
      await close();
      await fs.access(path.join(reservation,'reconciliation.json'));
      proxy.failTerminalStatus(id,0);
      await open('--rust-native-preview');
    }
    const terminal=await until(()=>confirmed(id,'CANCELLED',when),'server confirms cancellation',30000);
    await until(async()=>!await exists(reservation),'matching empty reservation removed',25000);
    const evidence=await coordinator.command({op:'evaluation_evidence',id:run});
    const state=await waitReady();
    assert.equal(state.link.device_id,device);
    assert.equal(state.roles.evaluation.consented,true);
    assert.equal(state.worker.python_pid,null);
    assert.equal(state.worker.evaluation_invocations,reopen?0:current.started);
    assert.equal(evidence.attempts.length,1);
    assert.equal(evidence.attempts[0].receipt,null);
    const retries=proxy.trace.filter(entry=>entry.event==='status_503'&&entry.path.includes('/'+id+'/')).length;
    if(!reopen)assert.equal(retries,1);
    result.terminal_recovery.push({label,id,run,retries,reopen,terminal:terminal.body,
      original_session:current.context.original_session,storage:independent,receipt:null});
  };
  const signedRestart=async(label,current,timeout)=>{
    const {id,run,when}=current;
    const terminal=await until(()=>confirmed(id,'RESTART_REQUIRED',when),'signed restart arrives',timeout);
    await until(async()=>!await exists(reservation),'signed restart retires the matching empty reservation',25000);
    const evidence=await coordinator.command({op:'evaluation_evidence',id:run});
    const retirement=terminal.body.retirement;
    assert.ok(verifyJSON(evidence.coordinator_signing_key,retirement.manifest,retirement.signature));
    const assignment=current.context.assignment;
    assert.ok(verifyJSON(evidence.coordinator_signing_key,assignment.manifest,assignment.signature));
    assert.equal(retirement.manifest.assignment_sha256,hashJSON(assignment.manifest));
    assert.equal(retirement.manifest.assignment_generation,assignment.manifest.lease_expires_at);
    assert.equal(retirement.manifest.device_id,device);
    assert.equal(evidence.attempts.length,1);
    assert.equal(evidence.attempts[0].receipt,null);
    const state=await read();
    assert.equal(state.worker.python_pid,null);
    assert.equal(state.worker.evaluation_invocations,current.started);
    const proof={label,id,run,receipt:null,assignment,retirement,coordinator_public_key:evidence.coordinator_signing_key};
    result.terminal_recovery.push(proof);
    return {proof,terminal,evidence};
  };

  if(!expiryOnly){
  await cancelled('cancel_retry');
  await cancelled('cancel_reopen',{reopen:true});
  const release=await place('release_ack_lost');
  proxy.loseReleaseAck(release.id);
  proxy.stagingFault('terminal');
  await until(()=>event(release.id,'release_ack_dropped',release.when),'accepted release response discarded',30000);
  await signedRestart('release_ack_lost',release,30000);
  }

  proxy.expiryObservation('*');
  const expired=await place('renewable_expiry',30);
  await until(()=>event(expired.id,'renew_confirmed',expired.when),'a normal renewal succeeded before fencing new renewals',50000);
  proxy.holdRenewal(expired.id);
  const active=await coordinator.command({op:'evaluation_evidence',id:expired.run});
  const deadline=active.attempts[0].renewable_expires_at;
  assert.equal(active.attempts[0].status,'LEASED');
  const independent=await storage(device,'during-renewable-expiry');
  await until(async()=>(await coordinator.command({op:'storage_status',id:independent.id})).state==='completed',
    'Storage commits while Evaluation renew and release are fenced by the fixture',30000);
  const {proof,terminal,evidence}=await signedRestart('renewable_expiry',expired,120000);
  const lastRenew=proxy.trace.filter(entry=>entry.event==='renew_confirmed'&&entry.path.includes('/'+expired.id+'/')).at(-1);
  const expiry={deadline,lastRenew,coordinatorAt:evidence.run.updated_at,observedAt:terminal.at,
    reason:evidence.run.reason,acceptedReleases:proxy.trace.filter(entry=>entry.event==='release_accepted'
      &&entry.path.includes('/'+expired.id+'/')).length};
  assert.equal(evidence.attempts[0].renewable_expires_at,deadline);
  assertAuthoritativeExpiry(expiry);
  assert.ok(event(expired.id,'renew_503',expired.when)||event(expired.id,'expiry_release_blocked',expired.when));
  Object.assign(proof,{expiry,storage:independent});
  proxy.holdRenewal(null);
  proxy.expiryObservation(null);

  if(!expiryOnly){
  const revoked=await place('consent_revoked');
  proxy.failTerminalStatus(revoked.id,40);
  const before=await read();
  await compute('consent/accept',scopes(before,true,false));
  const after=await until(async()=>{
    const state=await read();
    return state.roles.evaluation.consented===false&&state.worker?.connection_ready&&state;
  },'revoke keeps the registered Worker online',25000);
  assert.equal(after.link.device_id,device);
  await coordinator.command({op:'control_evaluation',id:revoked.id,device,action:'cancel'});
  proxy.failTerminalStatus(revoked.id,0);
  await until(async()=>!await exists(reservation),'administrative reconciliation after revoke',25000);
  assert.equal((await read()).roles.evaluation.consented,false);
  const afterRevoke=await storage(device,'after-revoked-cleanup');
  await until(async()=>(await coordinator.command({op:'storage_status',id:afterRevoke.id})).state==='completed',
    'signed Storage commits after revoke',25000);
  const ended=await coordinator.command({op:'evaluation_evidence',id:revoked.run});
  assert.equal(ended.attempts.length,1);
  assert.equal(ended.attempts[0].receipt,null);
  result.terminal_recovery.push({label:'consent_revoked',id:revoked.id,run:revoked.run,receipt:null,
    consent:false,storage:afterRevoke});
  }

  setStage('next_authorized_assignment');
  proxy.stagingFault(null);
  if(!expiryOnly)await compute('consent/accept',scopes(await read(),true,true));
  await waitReady();
  const next=await coordinator.command({op:'start_evaluation',request:{...params,operation:'evaluate'}});
  assert.equal(await executorCount(),initialInvocations);
  const delivered=await finish(next);
  assert.equal(await executorCount(),initialInvocations+1);
  assert.ok(delivered.receipt_sha256);
  result.terminal_recovery.push({label:'next_authorized_assignment',receipt_sha256:delivered.receipt_sha256,
    interrupted_executor_invocations:0,successful_executor_invocations:1,
    heartbeat_requests:proxy.trace.filter(event=>event.event==='control'&&event.path==='/v2/devices/heartbeat').length});
}
