// Storage-only Fusion peers serve immutable expert checkpoints over pinned HTTPS.
// The Coordinator signs short grants for its already authenticated workers.
import https from 'node:https';
import fs from 'node:fs';
import path from 'node:path';
import {isIPv4} from 'node:net';
import {X509Certificate} from 'node:crypto';
import {DatabaseSync} from 'node:sqlite';
import {canonicalJSON,isHex64,sha256} from '../protocol/hash.mjs';
import {validPublicKey,verifyBytes,requestPayload} from '../protocol/sign.mjs';
import {ComputeError,errorBody,fail} from '../protocol/errors.mjs';
import {defaultChunkSize} from '../protocol/transfer.mjs';
import {normFingerprint,coordinatorCertificate} from '../coordinator/tls.mjs';
import {createClient,parseEndpoint} from '../worker/client.mjs';
import {verifyEnvelope} from './registry.mjs';
import {checkStreamLayout,hashFile,indexStoredFile,readStoredPart} from './stream.mjs';

const base='/v2/fusion/storage';
const skew=120000;
const maxPeers=4;
const privateIp=ip=>isIPv4(ip)&&/^(?:10\.|127\.|192\.168\.|172\.(?:1[6-9]|2\d|3[01])\.)/.test(ip);
const payloadHash=sha256(Buffer.alloc(0));
const nameOK=name=>typeof name==='string'&&/^[a-zA-Z0-9_-]{1,48}$/.test(name);
const readJSON=file=>JSON.parse(fs.readFileSync(file,'utf8'));

export function registeredStoragePeer(raw){
  const {id,endpoint,fingerprint,artifacts}=raw??{};
  const target=parseEndpoint(endpoint);
  const pin=normFingerprint(fingerprint);
  if(!nameOK(id)||!privateIp(target.host)||pin.length!==95||!Array.isArray(artifacts)||artifacts.length>128||
    !artifacts.length||artifacts.some(hash=>!isHex64(hash)))
    fail('INVALID_SCHEMA','storage peer must name a pinned LAN endpoint and its replicated checkpoint hashes');
  return {id,endpoint:target.origin,fingerprint:pin,artifacts:[...new Set(artifacts)]};
}

export function storageManifest(registry,expert,version){
  const e=registry.get(expert,version);
  if(!e.checkpoint)fail('NOT_FOUND','expert checkpoint is unavailable');
  const file=registry.weightFile(e.checkpoint.hash),artifact=registry.weightLayout(e.checkpoint.hash)??indexStoredFile(file,{chunk:defaultChunkSize});
  if(artifact.sha256!==e.checkpoint.hash)fail('HASH_MISMATCH','storage export does not match the checkpoint');
  return {file,envelope:registry.signed({kind:'storage-checkpoint',artifact})};
}

export function storageSources(registry,peers,{device,publicKey,task,artifact,at=Date.now()}){
  if(artifact?.kind!=='expert'||!validPublicKey(publicKey)||task.device!==device||task.parent!==artifact.sha256||task.expires<=at)return [];
  return peers.filter(p=>p.artifacts.includes(artifact.sha256)).slice(0,maxPeers).map(peer=>({
    id:peer.id,endpoint:peer.endpoint,fingerprint:peer.fingerprint,
    grant:registry.signed({kind:'storage-read',device,device_key:publicKey,task:task.id,artifact:artifact.sha256,
      peer:peer.id,fingerprint:peer.fingerprint,expires:Math.min(task.expires,at+skew)})
  }));
}

export function createFusionStoragePeer({root,id,bindIp,port=0,publicKey,consent,maxBytesPerDay,artifactDirs,now=Date.now}){
  if(consent!==true)fail('CONSENT_REQUIRED','serving Fusion checkpoint bytes requires explicit local consent');
  if(!nameOK(id)||!privateIp(bindIp)||!Number.isInteger(port)||port<0||port>65535||
    !validPublicKey(publicKey)||!Number.isSafeInteger(maxBytesPerDay)||maxBytesPerDay<1||
    !Array.isArray(artifactDirs)||!artifactDirs.length||artifactDirs.length>128)
    fail('INVALID_SCHEMA','invalid storage-only peer settings');
  const entries=new Map();
  for(const directory of artifactDirs){
    const manifestFile=path.join(directory,'storage-manifest.json');
    if(fs.lstatSync(manifestFile).size>4*1024**2)fail('TOO_LARGE','storage checkpoint manifest exceeds its limit');
    const manifest=verifyEnvelope(readJSON(manifestFile),publicKey);
    if(manifest.kind!=='storage-checkpoint')fail('INVALID_SCHEMA','storage nodes accept only signed checkpoint manifests');
    const {artifact}=manifest,file=path.join(directory,'weights.safetensors');
    checkStreamLayout(artifact);
    if(hashFile(file,{expectedBytes:artifact.bytes})!==artifact.sha256)fail('HASH_MISMATCH','invalid storage checkpoint file');
    entries.set(artifact.sha256,{artifact,file,parts:new Map(artifact.parts.map((part,index)=>[part.sha256,index]))});
  }
  const cert=coordinatorCertificate(path.join(root,'storage-tls'),[bindIp]);
  const fingerprint=normFingerprint(new X509Certificate(cert.cert).fingerprint256);
  const db=new DatabaseSync(path.join(root,'storage-traffic.sqlite'));
  db.exec("PRAGMA busy_timeout=2000; PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS traffic(id INTEGER PRIMARY KEY CHECK(id=1),day TEXT NOT NULL,bytes INTEGER NOT NULL);");
  const nonces=new Map(),sockets=new Set();
  const ledger=()=>db.prepare('SELECT day,bytes FROM traffic WHERE id=1').get()??{day:'',bytes:0};
  let lastSweep=0;
  function account(bytes,at){
    const day=new Date(at).toISOString().slice(0,10);
    db.exec('BEGIN IMMEDIATE');
    try{
      const old=ledger(),used=day>old.day?0:old.bytes;
      if(used+bytes>maxBytesPerDay)fail('TRAFFIC_CAP','storage peer has reached its daily sharing limit');
      db.prepare('INSERT INTO traffic VALUES(1,?,?) ON CONFLICT(id) DO UPDATE SET day=excluded.day,bytes=excluded.bytes')
        .run(day>old.day?day:old.day,used+bytes);
      db.exec('COMMIT');
    }catch(error){db.exec('ROLLBACK');throw error;}
  }
  const server=https.createServer({cert:cert.cert,key:cert.key,minVersion:'TLSv1.2'},(req,res)=>{
    try{
      const match=/^\/v2\/fusion\/storage\/([a-f0-9]{64})\/parts\/([a-f0-9]{64})$/.exec(req.url);
      if(req.method!=='GET'||!match||Number(req.headers['content-length']??0)!==0||req.headers['transfer-encoding'])
        fail('NOT_FOUND','storage endpoint not found');
      const encoded=req.headers['x-kc-fusion-grant'];
      if(typeof encoded!=='string'||encoded.length>4096)fail('UNAUTHORIZED','storage grant required');
      let signed;
      try{signed=JSON.parse(Buffer.from(encoded,'base64url').toString('utf8'));}
      catch{fail('UNAUTHORIZED','invalid storage grant');}
      const grant=verifyEnvelope(signed,publicKey),at=now();
      const device=req.headers['x-kc-device'],ts=Number(req.headers['x-kc-ts']),nonce=req.headers['x-kc-nonce'];
      if(grant.kind!=='storage-read'||grant.peer!==id||grant.fingerprint!==fingerprint||grant.artifact!==match[1]||
        grant.device!==device||!validPublicKey(grant.device_key)||!Number.isSafeInteger(grant.expires)||grant.expires<=at||grant.expires>at+2*skew)
        fail('FORBIDDEN_SCOPE','storage grant is stale or does not cover these bytes');
      if(!Number.isSafeInteger(ts)||Math.abs(ts-at)>skew||typeof nonce!=='string'||!/^([a-f0-9]{32})$/.test(nonce)||
        !verifyBytes(grant.device_key,requestPayload({method:req.method,path:req.url,bodySha:payloadHash,ts,nonce,deviceId:device}),req.headers['x-kc-sig']))
        fail('BAD_SIGNATURE','storage request signature is invalid');
      if(at-lastSweep>=1000||nonces.size>=8192){
        for(const [key,until] of nonces)if(until<=at)nonces.delete(key);
        lastSweep=at;
      }
      const requestId=device+':'+nonce;
      if(nonces.has(requestId))fail('CONFLICT','storage request was replayed');
      if(nonces.size>=8192)fail('UNAVAILABLE','storage peer request queue is full');
      nonces.set(requestId,Math.min(at+2*skew,grant.expires));
      const stored=entries.get(match[1]),index=stored?.parts.get(match[2]);
      if(index===undefined)fail('NOT_FOUND','checkpoint block is unavailable at this peer');
      const bytes=readStoredPart(stored.file,stored.artifact,index);
      account(bytes.length,at);
      res.writeHead(200,{'content-type':'application/octet-stream','content-length':bytes.length,'cache-control':'no-store'});
      res.end(bytes);
    }catch(error){
      const e=error instanceof ComputeError?error:new ComputeError('INTERNAL','could not read storage checkpoint');
      if(res.headersSent){res.destroy();return;}
      res.writeHead(e.status,{'content-type':'application/json','cache-control':'no-store'});
      res.end(JSON.stringify(errorBody(e)));
    }
  });
  server.maxConnections=24;
  server.headersTimeout=5000;
  server.requestTimeout=10000;
  server.keepAliveTimeout=3000;
  server.on('connection',socket=>{sockets.add(socket);socket.on('close',()=>sockets.delete(socket));});
  return {
    async start(){
      await new Promise((resolve,reject)=>{server.once('error',reject);server.listen(port,bindIp,()=>{server.off('error',reject);resolve();});});
      return registeredStoragePeer({id,endpoint:`https://${bindIp}:${server.address().port}`,fingerprint,artifacts:[...entries.keys()]});
    },
    stop(){return new Promise(resolve=>{for(const s of sockets)s.destroy();server.close(()=>{db.close();resolve();});});},
    get traffic(){return ledger();}
  };
}

export function createStorageDownload(sources,{key,task,artifact,identity,permit,onTraffic,onEvent,now=Date.now}){
  const pool=(Array.isArray(sources)?sources.slice(0,maxPeers):[]).flatMap(source=>{
    try{
      const p=registeredStoragePeer({...source,artifacts:[artifact.sha256]}),g=verifyEnvelope(source.grant,key);
      if(artifact.kind!=='expert'||g.kind!=='storage-read'||g.peer!==p.id||g.fingerprint!==p.fingerprint||
        g.artifact!==artifact.sha256||g.device!==identity.device_id||g.task!==task||g.expires<=now())return [];
      const grant=Buffer.from(canonicalJSON(source.grant)).toString('base64url');
      return [{...p,grant,until:g.expires,failed:false,client:createClient({...p,identity,onTraffic,
        handshakeMs:2500,timeoutMs:5000,transferMs:5000})}];
    }catch{return [];}
  });
  return {
    async part(part,index,{signal},fallback){
      for(let attempt=0;attempt<pool.length;attempt++){
        signal?.throwIfAborted();
        const p=pool[(index+attempt)%pool.length];
        if(p.failed||p.until<=now()||permit()<part.bytes)continue;
        try{
          const {bytes}=await p.client.get(`${base}/${artifact.sha256}/parts/${part.sha256}`,{signal,payload:true,
            json:false,maxPayload:part.bytes,headers:{'x-kc-fusion-grant':p.grant}});
          if(bytes.length!==part.bytes||sha256(bytes)!==part.sha256)fail('CHUNK_RETRY','peer block did not match its digest');
          onEvent?.('fusion.storage_part',{source:p.id,bytes:bytes.length,index});
          return bytes;
        }catch(error){
          if(signal?.aborted)throw error;
          p.failed=true;
          onEvent?.('fusion.storage_fallback',{source:p.id,code:error.code??'UNAVAILABLE',index});
        }
      }
      return fallback();
    },
    close(){for(const p of pool)p.client.close();}
  };
}
