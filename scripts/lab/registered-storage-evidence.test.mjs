import assert from 'node:assert/strict';
import test from 'node:test';
import { reconcile } from './registered-storage-evidence.mjs';

const build={source:'a'.repeat(40),worker_sha256:'2'.repeat(64),coordinator_sha256:'3'.repeat(64)};
const digest='f'.repeat(64);
const coordinator={
  source:build.source,status:'PASS',physical:true,artifact:digest,
  coordinator_sha256:build.coordinator_sha256,
  transfer:{assignment:{id:'fixture-assignment',generation:2,artifact:digest,bytes:1024,state:'completed'},
    journal:{complete:true,pages:[{events:[{event:'completed',id:'fixture-assignment',artifact:digest,bytes:1024}]}]}},
};
const worker={
  source:build.source,status:'PASS',service_sha256:build.worker_sha256,script_operation_executed:true,
  worker_progress:{phase:'committed',assignment:'fixture-assignment',generation:2,artifact_sha256:digest,
    durable_bytes:1024,total_bytes:1024},
};

test('reconciles one matching terminal receipt and leaves signature review separate',()=>{
  const result=reconcile(worker,coordinator,build);
  assert.equal(result.scenario_verdict,'PASS');
  assert.equal(result.signature_verification,'not_independently_verified');
});
test('refuses another generation, artifact, duplicate event or wrong executable',()=>{
  for (const patch of [{generation:1},{artifact_sha256:'d'.repeat(64)},{durable_bytes:512}]) {
    assert.equal(reconcile({...worker,worker_progress:{...worker.worker_progress,...patch}},coordinator,build).scenario_verdict,'FAIL');
  }
  const duplicate=structuredClone(coordinator);
  duplicate.transfer.journal.pages.push(duplicate.transfer.journal.pages[0]);
  assert.equal(reconcile(worker,duplicate,build).scenario_verdict,'FAIL');
  assert.equal(reconcile({...worker,service_sha256:'0'.repeat(64)},coordinator,build).scenario_verdict,'FAIL');
});
test('separates unstarted, started without commit and mutually contradictory records',()=>{
  assert.equal(reconcile({}, {}, build).scenario_verdict,'NOT RUN');
  const denied={...coordinator,status:'BLOCKED',transfer:{}};
  const started={...worker,status:'BLOCKED',worker_progress:null};
  assert.equal(reconcile(started,denied,build).scenario_verdict,'BLOCKED');
  assert.equal(reconcile(worker,denied,build).scenario_verdict,'FAIL');
});
