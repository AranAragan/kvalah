import assert from 'node:assert/strict';
import test from 'node:test';
import {checkDeviceList,inspectPlacement,placementArgs,selectCuda} from './pr11-gpu-selection.mjs';

const allowed='GPU-00000000-0000-0000-0000-000000000001';
const row='3,'+allowed+',00000000:03:00.0,NVIDIA Lab Card,555.99,8192,6040,43,5';
const other=row.replace(allowed,allowed.slice(0,-1)+'2').replace('3,','1,').replace(':03:',':01:');
test('selection follows UUID, not row or marketing name',()=>{
  const selected=selectCuda(row+'\n'+other,allowed);
  assert.deepEqual(selectCuda(other+'\n'+row,allowed),selected);
  assert.equal(selected.index,3);
  assert.equal(selected.freeVramMiB,6040);
  assert.throws(()=>selectCuda(row,undefined));
  assert.throws(()=>selectCuda(other,allowed));
  for(const duplicate of [row,other.replace(':01:',':03:'),other.replace('1,','3,')]){
    assert.throws(()=>selectCuda(row+'\n'+duplicate,allowed));
  }
  for(const invalid of ['43','555.99','6040','8192']){
    assert.throws(()=>selectCuda(row.replace(invalid,'N/A'),allowed));
  }
});
test('CPU generation, wrong ordinal and buffer-only placement are not proof',()=>{
  const selected=selectCuda(row,allowed);
  const right='  CUDA0: NVIDIA Lab Card (8192 MiB, 6000 MiB free)';
  assert.equal(checkDeviceList(right,selected),right.trim());
  for(const output of ['CPU: cpu',right.replace('CUDA0','CUDA1'),right.replace('Lab','Other'),right+'\n'+right]){
    assert.throws(()=>checkDeviceList(output,selected));
  }
  for(const device of ['CUDA0','MTL0']){
    const resident=device+' model buffer size = 301.25 MiB';
    const good='offloaded 25/25 layers to GPU\n'+resident;
    assert.equal(inspectPlacement(good,device).layers,25);
    for(const text of [resident,good.replace('25/','0/'),good.replace('301.25','0'),good.replace(device,'CPU')]){
      assert.equal(inspectPlacement(text,device),null);
    }
  }
});

test('both QA providers request the b12651 layer and allocation diagnostics',()=>{
  for(const name of ['CUDA0','MTL0']){
    assert.deepEqual(placementArgs(name,'lab log'),['--device',name,'--verbose','--log-file','lab log']);
    assert.equal(inspectPlacement('GET /health 200',name),null);
  }
  assert.throws(()=>placementArgs('CPU','lab log'));
  assert.throws(()=>placementArgs('CUDA0',''));
});
