// Installation identity (spec §9.1): random device_id + Ed25519 key pair generated on first enable.
// Never derived from MAC/serial/IP/username. The private key is sealed by the OS credential store
// (Electron safeStorage → DPAPI / Keychain) when the desktop shell provides it; headless CLI falls back
// to an owner-only file and reports that in diagnostics.
import fs from 'node:fs';
import path from 'node:path';
import {randomBytes} from 'node:crypto';
import {newKeyPair,keyFingerprint} from '../protocol/sign.mjs';
export async function loadIdentity(dir,secretBox,{requireSealed=false}={}){
  const f=path.join(dir,'identity.json');
  if(requireSealed){
    if(!secretBox?.available)throw Error('OS credential store is required for Native Storage');
    try{
      const info=fs.lstatSync(f);
      if(!info.isFile()||info.size>8192)throw Error('Invalid Native Storage identity file');
    }catch(error){if(error.code==='ENOENT')return null;throw error;}
  }
  if(fs.existsSync(f)){
    const v=JSON.parse(fs.readFileSync(f,'utf8'));
    if(requireSealed&&(v.sealed!==true||!secretBox?.available))throw Error('OS credential store is required for Native Storage');
    const priv=v.sealed?await secretBox.open(v.private_key):v.private_key;
    return {device_id:v.device_id,public_key:v.public_key,private_key:priv,secret_store:v.sealed?secretBox.scheme:'file-0600',key_fingerprint:keyFingerprint(v.public_key),created_at:v.created_at};
  }
  return null;
}
export async function createIdentity(dir,secretBox,{requireSealed=false}={}){
  if(requireSealed&&!secretBox?.available)throw Error('OS credential store is required for Native Storage');
  fs.mkdirSync(dir,{recursive:true});
  const kp=newKeyPair(),device_id='dev-'+randomBytes(16).toString('hex');
  const sealed=secretBox?.available?await secretBox.seal(kp.privateKey):null;
  if(requireSealed&&!sealed)throw Error('OS credential store could not protect the Worker key');
  const rec={version:1,device_id,public_key:kp.publicKey,private_key:sealed??kp.privateKey,sealed:!!sealed,created_at:Date.now()};
  const f=path.join(dir,'identity.json'),tmp=f+'.tmp';
  if(requireSealed){
    const stage=f+'.stage-'+randomBytes(8).toString('hex');
    const file=fs.openSync(stage,'wx',0o600);
    try{fs.writeFileSync(file,JSON.stringify(rec));fs.fsyncSync(file);}
    finally{fs.closeSync(file);}
    try{fs.linkSync(stage,f);}
    catch(error){if(error.code!=='EEXIST')throw error;}
    finally{fs.unlinkSync(stage);}
    return loadIdentity(dir,secretBox,{requireSealed:true});
  }
  fs.writeFileSync(tmp,JSON.stringify(rec),{mode:0o600});fs.renameSync(tmp,f);
  return loadIdentity(dir,secretBox,{requireSealed});
}
export const fileSecretBox={available:false,scheme:'file-0600',seal:async s=>s,open:async s=>s};
