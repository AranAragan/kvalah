import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {randomBytes} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs';
import path from 'node:path';
import {createInterface} from 'node:readline';
import {newKeyPair} from '../../../compute/protocol/sign.mjs';

export function testIdentity(){
  const keys=newKeyPair();
  return {device:'dev-'+randomBytes(16).toString('hex'),pkcs8:keys.privateKey};
}

export const sensors=()=>({ram_available_bytes:8*2**30,ram_observed_at:Date.now(),
  on_battery:false,game:false,memory_pressure:'normal'});

export function workerConfig(python,mode='auto',pythonRoot='compute/python'){
  return {python:path.resolve(python),python_root:path.resolve(pythonRoot),
    app_version:'v0.10.0-fusion.1.dev.8',transfer_mode:mode,disk_available_bytes:4*2**30,
    policy:{profile:'full',cpu_target_pct:50,gpu_target_pct:100,only_idle:false,only_ac:false,
      pause_on_games:false,pause_on_local_ai:false},
    capacity:{cpu_millicores:1000,gpu_slots:0,ram_bytes:8*2**30,unified_bytes:0,vram_bytes:0,
      traffic_bytes:2**30,transfers:1}};
}

export async function rustWorker(binary,profile,{keys,config,pairing,alias='Synthetic Worker',fault,evaluationFixture,sample=sensors,enabled=true}){
  const child=spawn(binary,[pairing?'new':'open',path.resolve(profile)],{stdio:['pipe','pipe','pipe'],windowsHide:true});
  const exited=once(child,'exit');
  let diagnostics='';
  child.stderr.setEncoding('utf8').on('data',text=>{diagnostics=(diagnostics+text).slice(-2048);});
  child.stdin.on('error',()=>{});
  const lines=createInterface({input:child.stdout,crlfDelay:Infinity})[Symbol.asyncIterator]();
  const read=async()=>{
    const {value,done}=await lines.next();
    assert.ok(!done,'Rust Worker exited '+diagnostics);
    const reply=JSON.parse(value);
    assert.ok(!reply.error,'Rust Worker rejected startup or command: '+reply.error);
    return reply;
  };
  child.stdin.write(JSON.stringify({device:keys.device,pkcs8:keys.pkcs8,config,enabled,
    sensors:sample(),pairing,alias,fault,evaluation_fixture:evaluationFixture})+'\n');
  let started;
  try{
    started=await read();
    assert.equal(started.started,true);
    assert.equal(started.device_id,keys.device);
  }catch(error){
    child.kill();
    await exited;
    throw error;
  }
  let queue=Promise.resolve();
  function command(frame){
    const work=queue.then(async()=>{
      assert.equal(child.exitCode,null);
      child.stdin.write(JSON.stringify(frame)+'\n');
      return read();
    });
    queue=work.catch(()=>{});
    return work;
  }
  return {pid:started.pid,profile,command,diagnostics:()=>diagnostics,
    async sample(){
      await command({op:'sensors',sample:sample()});
      return (await command({op:'status'})).status;
    },
    async stop(){
      if(child.exitCode!==null||child.signalCode!==null)return;
      const result=await command({op:'stop'});
      child.stdin.end();
      const [code]=await exited;
      assert.equal(code,0,diagnostics);
      assert.equal(result.stopped,true);
      return result.status;
    },
    async crash(){
      child.kill('SIGKILL');
      await exited;
    }};
}

export function outbox(profile,{previous=false}={}){
  const dir=path.join(profile,'outbox');
  return fs.readdirSync(dir).filter(id=>/^[0-9a-f]{64}$/.test(id)).map(id=>{
    const home=path.join(dir,id);
    const record=JSON.parse(fs.readFileSync(path.join(home,'meta.json'),'utf8'));
    const bytes=fs.readFileSync(path.join(home,'update.safetensors'));
    if(!previous)return {record,bytes};
    let prior;
    try{prior=JSON.parse(fs.readFileSync(path.join(home,'previous.json'),'utf8'));}
    catch(error){if(error.code!=='ENOENT')throw error;}
    return {record,bytes,previous:prior};
  });
}
