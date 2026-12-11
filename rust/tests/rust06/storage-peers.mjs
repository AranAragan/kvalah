import assert from 'node:assert/strict';
import {randomUUID} from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {sha256} from '../../../compute/protocol/hash.mjs';
import {newKeyPair,signJSON} from '../../../compute/protocol/sign.mjs';
import {FORMAT} from '../../../compute/fusion/registry.mjs';
import {encode} from '../../../compute/protocol/safetensors.mjs';
import {indexStoredFile} from '../../../compute/fusion/stream.mjs';
import {createFusionStoragePeer,createStorageDownload,registeredStoragePeer,storageSources} from '../../../compute/fusion/storage-peer.mjs';
import {keys,lab} from '../rust04/lab.mjs';

const [executable,output]=process.argv.slice(2);
assert.ok(executable&&output);
const binary=path.resolve(executable), temp=fs.realpathSync.native(os.tmpdir());
const root=fs.mkdtempSync(path.join(temp,'kvalah-rust06-replica-'));
const authority=newKeyPair(), worker=newKeyPair(), device='dev-'+randomUUID().replaceAll('-','');
const registry={signed(fields){
  const manifest={format:FORMAT,...fields};
  return {manifest,signature:signJSON(authority.privateKey,manifest)};
}};
const workerIdentity={private_key:worker.privateKey,public_key:worker.publicKey,device_id:device};
const cas=path.join(root,'input');
fs.mkdirSync(cas);
const weights=encode({fixture:{shape:[80000],data:Float32Array.from({length:80000},(_,i)=>i%17)}});
const file=path.join(cas,'weights.safetensors');
fs.writeFileSync(file,weights);
const layout=indexStoredFile(file,{chunk:256*1024});
assert.equal(layout.parts.length,2);
const checkpoint=registry.signed({kind:'storage-checkpoint',artifact:layout});
fs.writeFileSync(path.join(cas,'storage-manifest.json'),JSON.stringify(checkpoint));
const artifact={...layout,kind:'expert'}, quota=2*weights.length, cases=[];
let reader;
try{
  reader=await lab(binary,path.join(root,'consumer'));
  for(const implementation of ['Node','Rust']){
    const id=implementation.toLowerCase()+'-replica';
    let peer;
    try {
      let registration;
      if(implementation==='Node'){
        peer=createFusionStoragePeer({root:path.join(root,id),id,bindIp:'127.0.0.1',port:0,publicKey:authority.publicKey,
          consent:true,maxBytesPerDay:quota,artifactDirs:[cas]});
        registration=await peer.start();
      }else{
        peer=await lab(binary,path.join(root,id),{identity:{...keys(),replica:{id,authority:authority.publicKey,
          consent:true,quota,checkpoint,bytes:weights.toString('base64')}}});
        registration=registeredStoragePeer({id,endpoint:peer.endpoint,fingerprint:peer.fingerprint,artifacts:[layout.sha256]});
      }
      const task={id:randomUUID(),device,parent:layout.sha256,expires:Date.now()+120_000};
      const sources=storageSources(registry,[registration],{device,publicKey:worker.publicKey,task,artifact});
      const grant=sources[0].grant;
      const remote=(index,extra={})=>reader.command({op:'read_peer',request:{peer:registration,grant,authority:authority.publicKey,
        task:task.id,device,fixture_pkcs8:worker.privateKey,layout,index,budget:quota,...extra}});
      await assert.rejects(remote(0,{budget:0}),{code:'TRAFFIC_CAP'});
      await assert.rejects(remote(0,{task:randomUUID()}),{code:'FORBIDDEN_SCOPE'});
      const reports=[];
      const download=createStorageDownload(sources,{key:authority.publicKey,task:task.id,artifact,identity:workerIdentity,
        permit:()=>quota,onEvent:(event,value)=>reports.push({event,...value})});
      try{
        const parts=[];
        for(const [index,part] of layout.parts.entries()){
          parts.push(await download.part(part,index,{signal:AbortSignal.timeout(8000)},()=>assert.fail('Unexpected fallback '+JSON.stringify(reports))));
        }
        assert.equal(sha256(Buffer.concat(parts)),layout.sha256);
      }finally{download.close();}
      for(const [index,part] of layout.parts.entries()) assert.deepEqual(await remote(index),part);
      await assert.rejects(remote(0),{code:'TRAFFIC_CAP'});
      cases.push({peer:implementation,clients:['Node','Rust'],parts:layout.parts.length,checkpoint:layout.sha256,bytes:weights.length,
        status:'PASS',wrong_assignment:'FORBIDDEN_SCOPE',local_budget:'TRAFFIC_CAP',peer_quota:'TRAFFIC_CAP'});
    }finally{await peer?.stop();}
  }
  fs.writeFileSync(output,JSON.stringify({status:'PASS',scope:'loopback TLS, synthetic signed checkpoint and generated identities',
    source:process.env.KVALAH_CANDIDATE_SHA??null,cases},null,2)+'\n');
}finally{
  await reader?.stop();
  if(path.dirname(fs.realpathSync.native(root))===temp && path.basename(root).startsWith('kvalah-rust06-replica-'))
    fs.rmSync(root,{recursive:true});
}
