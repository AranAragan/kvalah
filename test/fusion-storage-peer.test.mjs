import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import {test} from 'node:test';
import {tmp} from './compute-helpers.mjs';
import {openFusion} from '../compute/fusion/registry.mjs';
import {createFusionStoragePeer,createStorageDownload,storageSources} from '../compute/fusion/storage-peer.mjs';
import {createStreamStore,indexStoredFile,readStoredPart} from '../compute/fusion/stream.mjs';
import {createClient} from '../compute/worker/client.mjs';
import {newKeyPair} from '../compute/protocol/sign.mjs';

test('three live TLS storage peers serve distinct verified chunks; invalid grants, quota and fallback stay scoped',async()=>{
  const root=tmp('fusion-storage-peer-');
  const registry=openFusion(path.join(root,'signer'));
  const bundle=path.join(root,'bundle');
  fs.mkdirSync(bundle);
  const source=path.join(bundle,'weights.safetensors');
  const partBytes=256*1024;
  fs.writeFileSync(source,Buffer.concat(Array.from({length:5},(_,i)=>Buffer.alloc(partBytes,i+1))));
  const artifact={kind:'expert',...indexStoredFile(source,{chunk:partBytes})};
  fs.writeFileSync(path.join(bundle,'storage-manifest.json'),JSON.stringify(registry.signed({kind:'storage-checkpoint',artifact})));
  const settings={bindIp:'127.0.0.1',consent:true,maxBytesPerDay:partBytes,publicKey:registry.publicKey,artifactDirs:[bundle]};
  assert.throws(()=>createFusionStoragePeer({...settings,id:'unapproved',root:path.join(root,'unapproved'),consent:false}),{code:'CONSENT_REQUIRED'});
  const devices=Array.from({length:2},(_,i)=>{
    const key=newKeyPair();
    return {device_id:'worker-'+i,private_key:key.privateKey,public_key:key.publicKey};
  });
  const [identity,outsider]=devices,certs=[],peers=[];
  let downloader;
  try{
    for(let i=0;i<3;i++){
      const peer=createFusionStoragePeer({...settings,id:'storage-'+i,root:path.join(root,'peer-'+i)});
      peers.push(peer);
      certs.push(await peer.start());
    }
    const task={id:'test-lease',device:identity.device_id,parent:artifact.sha256,expires:Date.now()+60000};
    const scope={device:identity.device_id,publicKey:identity.public_key,task,artifact};
    const sources=storageSources(registry,certs,scope);
    assert.equal(sources.length,3);
    assert.deepEqual(storageSources(registry,certs,{...scope,artifact:{...artifact,kind:'train'}}),[]);
    const route=`/v2/fusion/storage/${artifact.sha256}/parts/${artifact.parts[0].sha256}`;
    const signed=Buffer.from(JSON.stringify(sources[0].grant)).toString('base64url');
    const other=createClient({...sources[0],identity:outsider});
    try{
      await assert.rejects(other.get(route,{json:false}),{code:'UNAUTHORIZED'});
      await assert.rejects(other.get(route,{json:false,headers:{'x-kc-fusion-grant':signed}}),{code:'FORBIDDEN_SCOPE'});
    }finally{other.close();}
    let traffic=0,fallbacks=0;
    const events=[];
    downloader=createStorageDownload(sources,{key:registry.publicKey,task:task.id,artifact,identity,permit:()=>artifact.bytes-traffic,
      onTraffic:bytes=>{traffic+=bytes;},onEvent:(type,data)=>events.push({type,...data})});
    const store=createStreamStore(path.join(root,'downloads'),{quotaBytes:3*artifact.bytes});
    const downloaded=await store.receive(artifact,(part,i,opts)=>downloader.part(part,i,opts,()=>{
      fallbacks++;return readStoredPart(source,artifact,i);
    }),{permit:()=>artifact.bytes-traffic});
    assert.deepEqual(fs.readFileSync(downloaded.file),fs.readFileSync(source));
    assert.equal(traffic,3*partBytes);
    assert.equal(fallbacks,2);
    assert.deepEqual(events.filter(e=>e.type==='fusion.storage_part').map(e=>e.source),['storage-0','storage-1','storage-2']);
    assert.ok(events.some(e=>e.type==='fusion.storage_fallback'&&e.code==='TRAFFIC_CAP'));
    for(const peer of peers)assert.equal(peer.traffic.bytes,partBytes);
    assert.equal((await store.receive(artifact,()=>assert.fail('completed checkpoint should be reused'))).reused,5);
  }finally{
    downloader?.close();
    await Promise.all(peers.map(p=>p.stop()));
    registry.close();
  }
});
