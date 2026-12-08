import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import {until} from '../../../scripts/compute-desktop-review.mjs';
import {hashJSON} from '../../../compute/protocol/hash.mjs';
import {verifyJSON} from '../../../compute/protocol/sign.mjs';

export async function exerciseTerminalRecovery(context) {
  const {result,profile,params,device,proxy,coordinator,open,close,read,compute,storage,scopes,executorLog,
    finish,setStage}=context;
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
  const place=async(label)=>{
    setStage(label);
    proxy.stagingFault('blocked');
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
    result.terminal_recovery.push({label,id,run,receipt:null,assignment,retirement,
      coordinator_public_key:evidence.coordinator_signing_key});
  };

  await cancelled('cancel_retry');
  await cancelled('cancel_reopen',{reopen:true});
  const release=await place('release_ack_lost');
  proxy.loseReleaseAck(release.id);
  proxy.stagingFault('terminal');
  await until(()=>event(release.id,'release_ack_dropped',release.when),'accepted release response discarded',30000);
  await signedRestart('release_ack_lost',release,30000);

  const expired=await place('renewable_expiry');
  proxy.holdRenewal(expired.id);
  await signedRestart('renewable_expiry',expired,115000);
  assert.ok(event(expired.id,'renew_503',expired.when));
  proxy.holdRenewal(null);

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

  setStage('next_authorized_assignment');
  proxy.stagingFault(null);
  await compute('consent/accept',scopes(await read(),true,true));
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
