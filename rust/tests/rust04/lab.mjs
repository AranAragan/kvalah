import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createPrivateKey,randomBytes,X509Certificate} from 'node:crypto';
import {once} from 'node:events';
import {createInterface} from 'node:readline';
import {setTimeout as sleep} from 'node:timers/promises';
import {makeCertificate} from '../../../compute/coordinator/tls.mjs';
import {newKeyPair} from '../../../compute/protocol/sign.mjs';

export function keys(){
  const tls=makeCertificate({days:2});
  return {project:'proj-'+randomBytes(6).toString('hex'),signer:newKeyPair().privateKey,
    cert:new X509Certificate(tls.cert).raw.toString('base64'),
    key:createPrivateKey(tls.key).export({format:'der',type:'pkcs8'}).toString('base64')};
}

export async function lab(binary,profile,{mode='new',identity=keys(),port=0,fixed_time=null,adjustable_time=false}={}){
  const child=spawn(binary,[mode,profile],{stdio:['pipe','pipe','pipe'],windowsHide:true});
  const closed=once(child,'exit');
  let stderr='';
  child.stderr.setEncoding('utf8').on('data',data=>{
    stderr=(stderr+data).slice(-4096);
    if(process.env.KVALAH_LAB_PROFILE_PHASES)process.stderr.write(data);
  });
  child.stdin.on('error',()=>{});
  const lines=createInterface({input:child.stdout,crlfDelay:Infinity})[Symbol.asyncIterator]();
  async function response(){
    const {value,done}=await lines.next();
    assert.ok(!done,'laboratory Coordinator exited: '+stderr);
    return JSON.parse(value);
  }
  child.stdin.write(JSON.stringify({...identity,port,fixed_time,...(adjustable_time?{adjustable_time}:{})})+'\n');
  const ready=await response();
  assert.equal(ready.ready,true);
  async function command(input){
    child.stdin.write(JSON.stringify(input)+'\n');
    const reply=await response();
    if(reply.error) throw Object.assign(Error(reply.message),{code:reply.error});
    return reply.data;
  }
  return {...ready,identity,command,pid:child.pid,
    async stop(){
      if(child.exitCode!==null||child.signalCode!==null)return;
      await command({op:'shutdown'}).catch(()=>{});
      child.stdin.end();
      const [code]=await closed;
      assert.equal(code,0,stderr);
    },
    async crash(){
      child.kill('SIGKILL');
      await closed;
    },
  };
}

export async function eventually(check,message,timeout=35000){
  const end=Date.now()+timeout;
  while(Date.now()<end){
    const found=await check();
    if(found)return found;
    await sleep(100);
  }
  assert.fail('Timeout: '+message);
}
