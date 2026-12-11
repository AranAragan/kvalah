// A disposable Windows Worker for the signed CPU transport fixture.
// Its owner stays local to the device after one-time deployment.
import {spawn, spawnSync} from 'node:child_process';
import {createHash, generateKeyPairSync} from 'node:crypto';
import {existsSync, readFileSync, writeFileSync} from 'node:fs';
import {once} from 'node:events';
import os from 'node:os';
import path from 'node:path';
import {createInterface} from 'node:readline';
import {setTimeout as sleep} from 'node:timers/promises';

const [root, startupPath] = process.argv.slice(2);
const boot = JSON.parse(readFileSync(startupPath,'utf8'));
const expected = boot.binary_sha256;
const bin = path.join(root,'worker_lab.exe');
const sha = input => createHash('sha256').update(input).digest('hex');
if (sha(readFileSync(bin)) !== expected || !/^[a-f0-9]{40}$/.test(boot.source)) {
  throw Error('unexpected laboratory Worker build');
}
const profile = path.join(root,'worker-profile');
const keyPath = path.join(root,'laboratory-identity.json');
if (!existsSync(keyPath)) {
  const keys = generateKeyPairSync('ed25519');
  writeFileSync(keyPath, JSON.stringify({
    device:boot.device,
    pkcs8:keys.privateKey.export({type:'pkcs8',format:'der'}).toString('base64'),
  }), {flag:'wx',mode:0o600});
}
const key = JSON.parse(readFileSync(keyPath,'utf8'));
if(key.device!==boot.device)throw Error('another Worker owns this fixture directory');
const pythonRoot = path.join(root,'compute','python');
const python = boot.python;
const model = path.join(root,'synthetic-model');
const env = {...process.env, PYTHONPATH:pythonRoot, CUDA_VISIBLE_DEVICES:'-1', KVALAH_COMPUTE_TEST:'1'};
if (!existsSync(path.join(model,'model.safetensors'))) {
  const built = spawnSync(python,[path.join(pythonRoot,'tests','tiny.py'),model,
    path.join(root,'compute','fixtures','smoke-sft-v1.jsonl')],{env,encoding:'utf8',timeout:45000,windowsHide:true});
  if(built.status!==0)throw Error('synthetic model build failed '+(built.stderr??'').slice(-1000));
}
const config = {...boot.config,python,python_root:pythonRoot,
  fusion_model:{...boot.config.fusion_model,directory:model}};
if (config.data_path_bps!==undefined) throw Error('physical fixture requires automatic pacing');
const emit = (kind, data={}) => console.log(JSON.stringify({at_ms:Date.now(),kind,...data}));
const sample = () => ({ram_available_bytes:os.freemem(),ram_observed_at:Date.now()});
const end = Date.now()+Math.min(600_000,Math.max(120_000,boot.wall_ms??360000));

async function worker(enroll, armFault) {
  const child = spawn(bin,[enroll?'new':'open',profile],{stdio:['pipe','pipe','pipe'],windowsHide:true,env});
  const exit = once(child,'exit');
  child.stdin.on('error',()=>{});
  child.stderr.setEncoding('utf8').on('data',data=>process.stderr.write(data));
  const lines=createInterface({input:child.stdout,crlfDelay:Infinity})[Symbol.asyncIterator]();
  async function read(){
    const line=await lines.next();
    if(line.done)throw Error('laboratory Worker exited early');
    const reply=JSON.parse(line.value);
    if(reply.error)throw Error(reply.error);
    return reply;
  }
  async function command(input){
    child.stdin.write(JSON.stringify(input)+'\n');
    return read();
  }
  const killer=setTimeout(()=>child.kill(),Math.max(1000,end-Date.now()+1000));
  try {
    child.stdin.write(JSON.stringify({...key,config,pairing:enroll?boot.pairing:undefined,
      alias:'Persistent physical transport fixture',enabled:true,sensors:sample(),fault:armFault?'after_commit':undefined})+'\n');
    const started=await read();
    if(!started.started||started.device_id!==key.device)throw Error('worker identity did not persist');
    emit('worker_started',{device:started.device_id,pid:started.pid,mode:enroll?'enroll':'reopen',
      source:boot.source,binary_sha256:expected,ram_source:'os.freemem',available_ram_bytes:sample().ram_available_bytes});
    let consent=false;
    let previous='';
    while(Date.now()<end){
      await command({op:'sensors',sample:sample()});
      const {status}=await command({op:'status'});
      if(status.ready&&!consent){
        await command({op:'fusion_consent',value:true});
        consent=true;
      }
      const marker=JSON.stringify([status.phase,status.last_error,status.accepted,status.committed,status.optimizer_steps,status.data_transfer]);
      if(marker!==previous||status.injected_fault){
        previous=marker;
        emit('worker_state',{phase:status.phase,connected:status.connected,ready:status.ready,
          accepted:status.accepted,committed:status.committed,steps:status.optimizer_steps,
          invocations:status.training_invocations,error:status.last_error,fault:status.injected_fault,
          task:status.active_task,bytes_out:status.bytes_out,bytes_in:status.bytes_in,renew_retries:status.download_renew_retries,
          control_rtt_ms:status.heartbeat_rtt_ms,renew_rtt_ms:status.renew_rtt_ms,data_transfer:status.data_transfer,
          staged_bytes:status.staged_received_bytes,staged_reused_parts:status.staged_reused_parts});
      }
      if(armFault&&status.injected_fault==='after_commit')return true;
      if(!armFault&&status.committed>0)return false;
      await sleep(500);
    }
    throw Error('finite laboratory fixture deadline elapsed');
  } finally {
    try {
      if(child.exitCode===null)await command({op:'stop'});
    } finally {
      child.stdin.end();
      await exit;
      clearTimeout(killer);
    }
  }
}

const first=!existsSync(profile);
const restart=await worker(first,first);
if(restart){
  emit('restarting_after_commit_before_ack');
  await worker(false,false);
}
emit('fixture_complete');
