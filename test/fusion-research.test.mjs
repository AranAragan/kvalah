import assert from 'node:assert/strict';
import path from 'node:path';
import {spawnSync} from 'node:child_process';
import {test} from 'node:test';
import {python,ROOT,PY_ROOT} from './compute-helpers.mjs';
import {engramBucket} from '../compute/fusion/engram-address.mjs';

test('Engram addresses agree between Node and the local Python implementation',()=>{
  const py=python(['torch','safetensors']);
  const vectors=[
    {tokens:[0,1],order:2,buckets:257,seed:0},
    {tokens:[1,12345,0xffffffff],order:3,buckets:97,seed:0xffffffff},
    {tokens:[0x80000000,0x12345678],order:2,buckets:65521,seed:0x811c9dc5}
  ];
  const actual=vectors.map(v=>engramBucket(v.tokens,v));
  assert.throws(()=>engramBucket([-1,1],vectors[0]),{code:'INVALID_SCHEMA'});
  if(!py)return;
  const result=spawnSync(py,[path.join(PY_ROOT,'tests','check_fusion_research.py'),'--hash-vectors'],{
    cwd:ROOT,env:{...process.env,PYTHONPATH:PY_ROOT,CUDA_VISIBLE_DEVICES:'-1'},input:JSON.stringify(vectors),encoding:'utf8'
  });
  assert.equal(result.status,0,result.stderr);
  assert.deepEqual(actual,JSON.parse(result.stdout));
});

const py=python(['torch','safetensors']);
test('local CPU references preserve identity, train sparse rows and constrain residual mixing',{skip:!py},()=>{
  const result=spawnSync(py,[path.join(PY_ROOT,'tests','check_fusion_research.py')],{
    cwd:ROOT,env:{...process.env,PYTHONPATH:PY_ROOT,CUDA_VISIBLE_DEVICES:'-1'},encoding:'utf8',timeout:40000
  });
  assert.equal(result.status,0,result.stderr+'\n'+result.stdout);
  if(result.stdout.trim())process.stdout.write(result.stdout);
});
