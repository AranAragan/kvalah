import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {test} from 'node:test';
import {DatabaseSync} from 'node:sqlite';
import {scanStorage} from '../storage-inventory.mjs';

test('managed storage inventories indexed datasets, replicas and hard links without exposing paths',async t=>{
  const parent=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-storage-'));
  t.after(()=>fs.rm(parent,{recursive:true,force:true}));
  const root=path.join(parent,'data'),compute=path.join(root,'compute-v2'),hash='a'.repeat(64);
  const cas=path.join(compute,'coordinator','cas','aa'),dbDir=path.join(compute,'coordinator','db');
  const cache=path.join(compute,'worker','fusion-cache');
  const models=path.join(compute,'models');
  const external=path.join(parent,'external');
  for(const dir of [cas,dbDir,cache,models,external])await fs.mkdir(dir,{recursive:true});
  const data=path.join(cas,hash),copy=path.join(cache,hash);
  const file=Buffer.alloc(8192,1);
  await fs.writeFile(data,file);await fs.copyFile(data,copy);
  const hard=path.join(models,'shared.bin');
  await fs.link(data,hard);
  await fs.writeFile(path.join(external,'outside.bin'),file);
  let linked=true;
  try{await fs.symlink(external,path.join(models,'outside'),process.platform==='win32'?'junction':'dir');}
  catch(e){if(e.code!=='EPERM')throw e;linked=false;t.diagnostic('Sandbox denied junction creation');}
  const db=new DatabaseSync(path.join(dbDir,'coordinator.sqlite'));
  db.exec('CREATE TABLE datasets(manifest_hash TEXT,manifest TEXT); CREATE TABLE checkpoints(hash TEXT)');
  db.prepare('INSERT INTO datasets VALUES(?,?)').run('e'.repeat(64),JSON.stringify({shards:{train:[{sha256:hash}]}}));
  db.close();

  const r=await scanStorage(root),groups=Object.fromEntries(r.groups.map(group=>[group.id,group]));
  assert.ok(r.complete&&r.classifications_complete);
  assert.equal(r.skipped_links_or_mounts,Number(linked));
  assert.equal(groups.datasets.logical_bytes,file.length);
  assert.equal(groups.models.logical_bytes,file.length);
  assert.equal(groups.cache.logical_bytes,file.length);
  assert.equal(groups.datasets.allocated_bytes,0);
  assert.equal(groups.models.allocated_bytes,0);
  const allocation=async file=>Number((await fs.stat(file,{bigint:true})).blocks*512n);
  assert.equal(groups.shared.allocated_bytes,await allocation(data));
  assert.equal(groups.cache.allocated_bytes,await allocation(copy),'a physical replica has its own allocation');
  assert.equal(groups.outbox.logical_bytes,0);
  assert.ok(!JSON.stringify(r).includes('outside.bin')&&!JSON.stringify(r).includes('shared.bin'));
  assert.ok(r.volume==null||r.volume.total_bytes===r.volume.used_bytes+r.volume.free_bytes);

  const partial=await scanStorage(root,{maxEntries:1});
  if(process.env.KVALAH_RUST07_TEST_BINARY){
    const {openNativeDesktop}=await import('../rust/desktop/backend.mjs');
    await fs.writeFile(path.join(root,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
    const native=await openNativeDesktop(root,{KVALAH_TEST_ROOT:parent,KVALAH_RUST_DESKTOP_BINARY:path.resolve(process.env.KVALAH_RUST07_TEST_BINARY)});
    try{
      for(const maxEntries of [18000,1]){
        const options={maxEntries},ref=await scanStorage(root,options);
        const actual=await scanStorage(root,{...options,summarize:input=>native.call({op:'inventory',...input})});
        assert.deepEqual(actual.groups,ref.groups);assert.equal(actual.app_allocated_bytes,ref.app_allocated_bytes);
        assert.equal(actual.complete,ref.complete);assert.equal(actual.classifications_complete,ref.classifications_complete);
      }
    }finally{await native.close();}
  }
  assert.equal(partial.complete,false);
  assert.equal(partial.app_allocated_bytes,null);
  assert.ok(partial.groups.every(group=>group.logical_bytes===null));
});
