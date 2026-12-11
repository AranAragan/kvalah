import test from 'node:test';
import assert from 'node:assert/strict';
import { compareCase, compareSuite } from './compare.mjs';

const observe = value => ({ok:true,value});
test('numeric comparison only tolerates declared unsigned fields',()=>{
  const fixture = {compare:'numeric',numeric_paths:{'/nested/loss':0.0001}};
  const a=observe({nested:{loss:1.2},rows:12});
  const b=observe({nested:{loss:1.20005},rows:12});
  assert.equal(compareCase(fixture,a,b),'NUMERIC_MATCH');
  assert.equal(compareCase(fixture,a,{...b,value:{...b.value,rows:13}}),'UNEXPECTED_DIFFERENCE');
  assert.equal(compareCase({...fixture,signed:true},a,b),'SECURITY_DIVERGENCE');
});
test('semantic comparison preserves causal order on each lane',()=>{
  const c={compare:'semantic_events',event_lane:'id'};
  const x={id:'a',type:'queued'},y={id:'b',type:'queued'},z={id:'a',type:'complete'};
  assert.equal(compareCase(c,observe([x,y,z]),observe([y,x,z])),'EXPECTED_DIFFERENCE');
  assert.equal(compareCase(c,observe([x,y,z]),observe([z,x,y])),'UNEXPECTED_DIFFERENCE');
});
test('complete coverage, error code/status, deliberate asymmetry and missing evidence',()=>{
  const c={id:'test',compare:'error_status'};
  const a={ok:false,code:'INVALID_SCHEMA',status:422}, b={...a,status:403};
  assert.equal(compareCase(c,a,b),'UNEXPECTED_DIFFERENCE');
  assert.equal(compareCase({...c,expected_difference:{reason:'fixture policy',candidate:b}},a,b),'EXPECTED_DIFFERENCE');
  assert.equal(compareCase(c,null,b),'BLOCKED');
  assert.equal(compareCase(c,a,null),'NOT_RUN');
  assert.throws(()=>compareSuite([c],[{id:'different',outcome:a}],[]),/IDs/);
});
