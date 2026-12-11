import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { sign, createPrivateKey } from 'node:crypto';
const root = process.argv[2];
if (!root) throw Error('missing corpus root');
function put(target, name, input) {
  mkdirSync(join(root,target),{recursive:true});
  writeFileSync(join(root,target,name),input);
}
const cases = JSON.parse(readFileSync(new URL('../fixtures/cases.json',import.meta.url)));
const obs = JSON.parse(readFileSync(new URL('../fixtures/golden.json',import.meta.url))).observations;
for (const c of cases.filter(c=>c.op==='kc2')) {
  const encoded = obs.find(x=>x.id===c.id)?.outcome?.value?.bytes_b64;
  if (encoded) put('kc2',c.id,Buffer.from(encoded,'base64'));
}
const spki = cases.find(c=>c.op==='ed25519').key;
put('der_base64','rfc8032',spki);
// Public RFC 8032 section 7.1 vector, never an enrolled device identity.
const seed = '9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60';
const key = createPrivateKey({format:'der',type:'pkcs8',key:Buffer.from('302e020100300506032b657004220420'+seed,'hex')});
const record = {fixture:'synthetic'};
put('envelope','record',JSON.stringify({record,signature:sign(null,Buffer.from(JSON.stringify(record)),key).toString('base64')}));
const dto = Buffer.from(JSON.stringify({version:1,id:1,command:{op:'hello',scope:'desktop.read'}}));
const prefix = Buffer.alloc(4);prefix.writeUInt32BE(dto.length);put('ipc_frame','hello',Buffer.concat([prefix,dto]));
put('jsonl_stream','result',Buffer.from('{"id":"q1","type":"result","data":"Привет"}\n'));
put('transport_response','rate-limit',Buffer.concat([Buffer.from([1,173]),Buffer.from('{"error":{"code":"RATE_LIMITED"}}')]));

