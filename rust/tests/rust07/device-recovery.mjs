import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import {pathToFileURL} from 'node:url';
import {createRegistry} from '../../../nodes.mjs';
import {openNativeDesktop} from '../../desktop/backend.mjs';

const [binary,oracleFile,output]=process.argv.slice(2);
if(!output)throw Error('Usage: device-recovery.mjs NATIVE_BINARY PINNED_NODES_MJS RESULT_JSON');
const pinned=await import(pathToFileURL(await fs.realpath(oracleFile)));
const lab=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-device-recovery-'));
const profile=path.join(lab,'data');await fs.mkdir(profile);await fs.writeFile(path.join(profile,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
const native=await openNativeDesktop(profile,{KVALAH_TEST_ROOT:lab,KVALAH_RUST_DESKTOP_BINARY:await fs.realpath(binary)});
const id='loopback-peer-01';
let models=[],up=true,clock=1700000000000;
const server=http.createServer((req,res)=>{res.writeHead(up?200:503);res.end(JSON.stringify({models}));});
await new Promise(r=>server.listen(0,'127.0.0.1',r));
const url='http://127.0.0.1:'+server.address().port;
const config={id,url,kind:'ollama',model:'tiny'};
const providerFor=node=>({async probe(){const r=await fetch(node.url,{signal:AbortSignal.timeout(3000)});if(!r.ok)throw Error('HTTP '+r.status);return r.json();}});
const options={providerFor,now:()=>clock};
try{
  const old=pinned.createRegistry(options);old.add(config);await old.check(id);
  const pinned_empty_was_ready=old.available(old.get(id),'tiny');
  models=['tiny:latest'];await old.check(id);const saved=old.serialize();old.load(saved);
  const recovered_old_models=old.get(id).status.models;
  assert.equal(pinned_empty_was_ready,true);assert.deepEqual(recovered_old_models,[]);
  const cases=[];
  for(const engine of ['Node','Rust']){
    const observe=engine==='Rust'?observation=>native.call({op:'device_observation',observation}):undefined;
    const create=()=>createRegistry({...options,observe});let registry=create();
    const state=()=>registry.publicList()[0].status;
    models=[];up=true;registry.add(config);await registry.check(id);
    assert.equal(state().connected,true);assert.equal(state().runtimeVerified,true);assert.equal(state().ready,false);
    assert.equal(registry.available(registry.get(id),'tiny'),false);
    models=['tiny:latest'];await registry.check(id);assert.equal(state().ready,true);
    const file=path.join(lab,engine+'.json');await fs.writeFile(file,JSON.stringify(registry.serialize()));
    up=false;await registry.check(id);assert.equal(state().stale,true);assert.equal(state().ready,false);assert.deepEqual(state().models,models);
    registry=create();registry.load(JSON.parse(await fs.readFile(file)));
    assert.equal(state().online,null);assert.equal(state().stale,true);assert.deepEqual(state().models,models);
    up=true;const start=performance.now();await registry.check(id);const reconnect_ms=performance.now()-start;
    assert.equal(state().ready,true);
    clock+=60001;assert.equal(state().stale,true);assert.equal(registry.available(registry.get(id),'tiny'),false);
    await registry.check(id);registry.update(id,{url:url+'/new'});assert.equal(state().ready,false);
    await registry.check(id);assert.equal(state().ready,true);
    cases.push({engine,reconnect_ms,empty_inventory_admitted:false,offline_snapshot:true,reopened_stale:true,
      expired_excluded:true,changed_address_rechecked:true,restored_models:state().models});
  }
  await fs.writeFile(output,JSON.stringify({status:'PASS',scope:'registered loopback provider and serialized registry',pinned_empty_was_ready,recovered_old_models,cases},null,2)+'\n');
  console.log('PASS pinned readiness and restart defects reproduced, six state transitions per backend');
}finally{server.closeAllConnections();await new Promise(r=>server.close(r));await native.close();await fs.rm(lab,{recursive:true,force:true,maxRetries:3});}
