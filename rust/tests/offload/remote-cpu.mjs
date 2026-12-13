// Test-side launcher, never loads production profiles or enrolls a real worker.
// Only a pin, the lab public identities and an endpoint cross this bootstrap.
// TLS key goes over the local child's stdin; all application data uses HTTPS.
import {createPrivateKey,createHash} from 'node:crypto';
import {execFileSync,spawn} from 'node:child_process';
import {createInterface} from 'node:readline';
import {readFileSync,writeFileSync,renameSync,existsSync,mkdirSync} from 'node:fs';
import {join,resolve} from 'node:path';
import assert from 'node:assert/strict';
import {once} from 'node:events';
import {setTimeout as wait} from 'node:timers/promises';
const [program,openssl,directory,source,peer]=process.argv.slice(2);
const local=source==='127.0.0.1' && peer===source;
const direct=process.argv[7]==='direct';
if(!/^OpenSSL 3\./.test(execFileSync(openssl,['version'],{windowsHide:true,encoding:'utf8'})))throw Error('OpenSSL 3 required for in-memory test signing');
assert(openssl && directory && source && peer);
const bin=resolve(program),dir=resolve(directory);
const run=(...args)=>spawn(bin,args,{windowsHide:true,stdio:['pipe','pipe','inherit']});
const frame=b=>{const n=Buffer.alloc(4);n.writeUInt32BE(b.length);return Buffer.concat([n,b]);};
const file=name=>join(dir,name);
const emit=v=>console.log(JSON.stringify(v));
const read=async(proc,type,check)=>{
 const lines=createInterface({input:proc.stdout});
 for await (const line of lines){
   const v=JSON.parse(line);
   emit({role:type,...v});
   await check(v);
 }
};
if(local)mkdirSync(dir);
emit({event:'binary',sha256:createHash('sha256').update(readFileSync(bin)).digest('hex')});
let ready,reply,workerResult,originResult,denied;
if(local){
 const w=run(direct?'origin-synthetic':'worker-synthetic',source,file('bootstrap.json'));
 const pem=execFileSync(openssl,['req','-x509','-newkey','rsa:2048','-nodes','-days','1','-subj','/CN=Kvalah-Client','-keyout','-','-outform','DER','-out',file('client.der')],{timeout:5000,windowsHide:true,stdio:['ignore','pipe','ignore']});
 const bytes=createPrivateKey(pem).export({format:'der',type:'pkcs8'});
 const framed=Buffer.concat([frame(readFileSync(file('client.der'))),frame(bytes)]);
 w.stdin.end(framed,()=>framed.fill(0));pem.fill(0);bytes.fill(0);
 const terminal=once(w,'exit');
 workerResult=Promise.all([terminal,read(w,direct?'origin':'worker',v=>{
    if(v.event===(direct?'issuer':'ready'))ready=v;
    if(v.event===(direct?'committed':'reconciled'))reply=v;
 })]);
 for(let i=0;i<100&&!ready&&w.exitCode===null;i++)await wait(100);
}else{
 ready=JSON.parse(readFileSync(file('ready.json'),'utf8').split(/\r?\n/)[0]);
}
if(direct?ready?.event!=='issuer':!ready?.admission){emit({status:'BLOCKED',denial:ready?.denial});process.exitCode=2;}
else{
 assert.match(ready.spki,/^[A-Za-z0-9+/=]{50,120}$/);
 if(!direct)assert.match(ready.policy,/^[a-f0-9]{64}$/);
 assert(!existsSync(file('bootstrap.json'))&&!existsSync(file('cert.der')));
 const privatePem=execFileSync(openssl,['req','-x509','-newkey','rsa:2048','-nodes','-days','1','-subj','/CN=Kvalah-Lab','-keyout','-','-outform','DER','-out',file('cert.der')],{timeout:5000,windowsHide:true,stdio:['ignore','pipe','ignore']});
 const der=createPrivateKey(privatePem).export({format:'der',type:'pkcs8'});
 assert.match(ready.clientPin,/^[a-f0-9]{64}$/);
 const s=run(direct?'listen-synthetic':'serve-synthetic',source,peer,ready.spki,ready.policy??'',ready.clientPin);
 const terminal=once(s,'exit');
 const listen=read(s,direct?'worker':'origin',v=>{
    if(v.event==='denied'){
      denied=v.denial;
      if(local)writeFileSync(file('bootstrap.json'),JSON.stringify({blocked:true}),{flag:'wx'});
    }
    if(v.event==='enroll'){
      const {pin,spki,endpoint}=v;
      writeFileSync(file('bootstrap.part'),JSON.stringify({pin,spki,endpoint}),{flag:'wx'});
      renameSync(file('bootstrap.part'),file('bootstrap.json'));
    }
    if(v.event===(direct?'worker_done':'origin_done'))originResult=v;
 });
 s.stdin.end(Buffer.concat([frame(readFileSync(file('cert.der'))),frame(der)]));
 privatePem.fill(0);der.fill(0);
 await Promise.all([terminal,listen,workerResult]);
 if(denied){emit({status:'BLOCKED',denial:denied});process.exitCode=2;}
 else if(direct){assert(originResult?.acknowledged); if(local){assert.equal(reply?.commits,1);assert.equal(reply.duplicates,1);}}else{
 assert.equal(originResult?.commits,1);
 assert.equal(originResult.duplicates,1);
 if(local)assert(reply?.released);
}
}
