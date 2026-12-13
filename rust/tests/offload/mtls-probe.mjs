// Isolated loopback authentication test. TLS secrets never enter argv, logs or disk.
import {spawn,execFileSync} from 'node:child_process';
import {createPrivateKey} from 'node:crypto';
import {readFileSync,mkdtempSync,unlinkSync,rmdirSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {once} from 'node:events';
import assert from 'node:assert/strict';
const [binary,openssl]=process.argv.slice(2);
const frame=v=>{const n=Buffer.alloc(4);n.writeUInt32BE(v.length);return Buffer.concat([n,v]);};
const d=mkdtempSync(join(tmpdir(),'kvalah-cert-'));
const parts=[];
for (const name of ['server','enrolled','unknown']){
 const path=join(d,name+'.der');
 const pem=execFileSync(openssl,['req','-x509','-newkey','rsa:2048','-nodes','-days','1','-subj','/CN='+name,'-keyout','-','-outform','DER','-out',path],{timeout:9000,windowsHide:true,stdio:['ignore','pipe','ignore']});
 const pk=createPrivateKey(pem).export({format:'der',type:'pkcs8'});
 parts.push(frame(readFileSync(path)),frame(pk));pk.fill(0);pem.fill(0);
 unlinkSync(path);
}
rmdirSync(d);
const payload=Buffer.concat(parts);for(const b of parts)b.fill(0);
const c=spawn(binary,[],{stdio:['pipe','inherit','inherit'],windowsHide:true,timeout:25000});
const result=once(c,'exit');
c.stdin.end(payload,()=>payload.fill(0));
assert.equal((await result)[0],0);
