import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
import electron from 'electron';
import {mockModel} from '../../../test/helpers.mjs';

const [executable,output,mode='rust-lab']=process.argv.slice(2);
const root=fileURLToPath(new URL('../../../',import.meta.url)),binary=await fs.realpath(executable);
const lab=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-electron-07-'));
const data=path.join(lab,'data');await fs.mkdir(data);
await fs.writeFile(path.join(data,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
const provider=await mockModel(()=>({content:'fixture'}));
try{
  const env={...process.env,KVALAH_TEST_ROOT:lab,KVALAH_DESKTOP_BACKEND:mode,KVALAH_RUST_DESKTOP_BINARY:binary,KVALAH_SMOKE_TEST:'1',
    OLLAMA_URL:provider.url,KVALAH_PEER_BIND:'127.0.0.1',KVALAH_COMPUTE_LINK:'0'};
  delete env.ELECTRON_RUN_AS_NODE;
  const app=spawn(electron,['--disable-gpu',path.join(root,'desktop.cjs')],{env,cwd:root,windowsHide:true,stdio:['ignore','ignore','pipe']});
  let log='';app.stderr.on('data',b=>{log=(log+b.toString()).slice(-3000);});
  const timer=setTimeout(()=>app.kill(),90000);
  try{assert.equal(await new Promise((resolve,reject)=>{app.once('error',reject);app.once('exit',resolve);}),0,log);}
  finally{clearTimeout(timer);}
  const smoke=JSON.parse(await fs.readFile(path.join(lab,'smoke-result.json'),'utf8'));
  assert.ok(smoke.composer&&smoke.review);
  if(mode==='rust-native-lab'){
    assert.equal(smoke.backend.header,'rust');
    assert.equal(smoke.backend.owner.backend,'rust');
    assert.equal(smoke.backend.parentPid,app.pid);
    assert.notEqual(smoke.backend.owner.pid,app.pid);
  }
  await fs.access(path.join(data,'.kvalah-desktop-writer'));
  await fs.writeFile(output,JSON.stringify({status:'PASS',native_profile_opened:true,composer:smoke.composer,review:smoke.review,
    platform:process.platform,arch:process.arch,gpu:'disabled',profile:'temporary',
    ...(smoke.backend?{observed_backend:smoke.backend}:{})},null,2)+'\n');
  console.log('PASS real Electron renderer and Rust backend in one isolated profile');
}finally{await provider.close();await fs.rm(lab,{recursive:true,force:true,maxRetries:5});}
