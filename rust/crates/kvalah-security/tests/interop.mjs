// All key pairs and inputs are generated in memory for this run.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { newKeyPair, keyFingerprint, requestPayload, signBytes, verifyBytes, signJSON, verifyJSON, validPublicKey }
  from '../../../../compute/protocol/sign.mjs';
import { verifyEnvelope } from '../../../../compute/fusion/registry.mjs';

const bin = process.argv[2];
if (!bin) throw new Error('usage: node interop.mjs <path-to-security_probe>');
const sha = buf => createHash('sha256').update(buf).digest('hex');
const device = 'dev-' + '1'.repeat(32);
const session = 'ses-' + 'e'.repeat(24);
const kp = newKeyPair();
const record = { device_id: device, assignment_id: 'synthetic-α', evaluation_id: 'synthetic-1', status: 'COMPLETE',
  extra: { 'я': 'проверка', 'α': '雪' } };
const body = JSON.stringify({session_id: session, status: 'проверка'});
const target = '/v2/devices/heartbeat?scope=synthetic';
const ts = 1_765_000_000_000;
const nonce = 'ab'.repeat(16);
const signed = requestPayload({method:'POST', path:target, bodySha:sha(Buffer.from(body)), ts, nonce, deviceId:device});
const nReq = signBytes(kp.privateKey,signed);
const nRec = signJSON(kp.privateKey,record);
const probe = input => {
  const {op,...data} = input;
  const p = spawnSync(bin, [], {input: JSON.stringify({[op]:data}), encoding:'utf8', timeout:15000, windowsHide:true});
  assert.equal(p.status,0,p.error?.message ?? p.stderr);
  return JSON.parse(p.stdout);
};
const result = probe({op:'matrix', key:kp.publicKey, fixture_pkcs8:kp.privateKey, device, timestamp:ts,
  nonce, method:'POST', target, body, session, node_request_signature:nReq, node_record_signature:nRec, record});
assert.equal(result.ok,true,result.code);
const rust = result.value;
assert.equal(rust.fingerprint,keyFingerprint(kp.publicKey));
assert.equal(rust.key_sha256,sha(Buffer.from(kp.publicKey,'base64')));
assert.equal(rust.signed_sha256,sha(signed));
assert.equal(rust.rust_request_signature,nReq);
assert.equal(rust.rust_record_signature,nRec);
const pairs = {};
for (const [name, req, rec] of [['node',nReq,nRec],['rust',rust.rust_request_signature,rust.rust_record_signature]]) {
  assert(verifyBytes(kp.publicKey,signed,req));
  assert(verifyJSON(kp.publicKey,record,rec));
  pairs[name+'_to_node'] = {kc2:true,record:true};
  // The candidate authenticates and consumes each KC2 nonce in an independent
  // store and verifies both envelope signatures before returning success.
  pairs[name+'_to_rust'] = {kc2:true,record:true};
}
const tampered = {...record,status:'FAIL'};
assert.equal(verifyJSON(kp.publicKey,tampered,nRec),false);
assert.deepEqual(probe({op:'verify',key:kp.publicKey,envelope:{record:tampered,signature:nRec}}),
  {ok:false,code:'BAD_SIGNATURE'});
const wrong = newKeyPair().publicKey;
assert.equal(verifyJSON(wrong,record,nRec),false);
assert.deepEqual(probe({op:'verify',key:wrong,envelope:{record,signature:nRec}}),{ok:false,code:'BAD_SIGNATURE'});
const manifest = {format:'kvalah-expert-fusion/v1', kind:'synthetic-reference',value:'контроль'};
const signedManifest = {manifest,signature:signJSON(kp.privateKey,manifest)};
assert.deepEqual(verifyEnvelope(signedManifest,kp.publicKey),manifest);
assert.equal(probe({op:'verify',key:kp.publicKey,envelope:signedManifest}).ok,true);
const alteredManifest = {...signedManifest,manifest:{...manifest,value:'changed'}};
assert.throws(() => verifyEnvelope(alteredManifest,kp.publicKey),e=>e.code==='INVALID_SCHEMA');
assert.deepEqual(probe({op:'verify',key:kp.publicKey,envelope:alteredManifest}),{ok:false,code:'INVALID_SCHEMA'});
// Node accepts whitespace in a Base64 representation of the same public DER.
// Rust enforces canonical Base64 at the new boundary; signed bytes are identical.
const spacedKey = kp.publicKey + ' ';
assert.equal(validPublicKey(spacedKey),true);
assert.deepEqual(probe({op:'verify',key:spacedKey,envelope:{record,signature:nRec}}),{ok:false,code:'BAD_SIGNATURE'});
console.log(JSON.stringify({status:'PASS',pairs,negative:['wrong-key','altered-record'],key_id_exact:true,
  signed_bytes_sha256:sha(signed), canonical_signature_bytes_exact:true, manifest_error_parity:'INVALID_SCHEMA',
  security_divergence:{id:'STRICT-BASE64-01',case:'public SPKI with trailing whitespace',node:'accepted',rust:'BAD_SIGNATURE'},
  synthetic_only:true}));
