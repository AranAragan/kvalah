import { readFileSync } from 'node:fs';
import { loadOracle } from './oracle.mjs';

const [root, fixture, iterationsArg] = process.argv.slice(2);
const oracle = await loadOracle(root, false);
const { canonical, hash_bytes, tensor_side, ed25519 } = JSON.parse(readFileSync(fixture, 'utf8'));
const iterations = Number(iterationsArg);
if (!Number.isSafeInteger(iterations) || iterations < 1 || iterations > 100000) throw Error('invalid iteration count');
const bytes = Buffer.alloc(hash_bytes);
for (let i = 0; i < bytes.length; i++) bytes[i] = (i * 131 + 17) & 255;
const shape = [tensor_side, tensor_side];
const numbers = Float32Array.from({ length: tensor_side ** 2 }, (_, i) => (i % 251 - 125) / 16);
const model = { 'bench.A': { shape, data: numbers }, 'bench.B': { shape, data: numbers } };
const { canonicalJSON, sha256 } = oracle.hash;
const format = () => Buffer.from(canonicalJSON(JSON.parse(canonical)));
const write = () => {
  for (const tensor of Object.values(model)) {
    for (const value of tensor.data) {
      if (!Number.isFinite(value)) throw Error('nonfinite benchmark tensor');
    }
  }
  return oracle.tensors.encode(model);
};
const serialized = write();
const read = () => oracle.tensors.parseHeader(serialized, { maxBytes: 1 << 20 });
const decode = () => oracle.tensors.decode(serialized, { maxBytes: 1 << 20 });
const signedMessage = Buffer.from(ed25519.message_b64, 'base64');
const verify = () => {
  if (!oracle.sign.verifyBytes(ed25519.key, signedMessage, ed25519.signature)) {
    throw Error('invalid benchmark signature');
  }
  return true;
};
const envelope = Buffer.concat([
  Buffer.from(ed25519.key), Buffer.alloc(1), Buffer.from(ed25519.signature), Buffer.alloc(1), signedMessage,
]);
function measure(op) {
  let latest;
  for (let i = 0; i < 50; i++) latest = op();
  const times = [];
  const start = process.hrtime.bigint();
  for (let i = 0; i < iterations; i++) {
    const begin = process.hrtime.bigint();
    latest = op();
    times.push(Number(process.hrtime.bigint() - begin));
  }
  if (latest === undefined) throw Error('missing benchmark value');
  const wall_ns = Number(process.hrtime.bigint() - start);
  times.sort((a, b) => a - b);
  const at = p => times[Math.ceil(iterations * p / 100) - 1];
  return { iterations, p50_ns: at(50), p95_ns: at(95), p99_ns: at(99), wall_ns, ops_per_second: iterations * 1e9 / wall_ns };
}
console.log(JSON.stringify({
  inputs: { canonical_sha256: sha256(format()), hash_sha256: sha256(bytes), tensor_sha256: sha256(serialized),
    signature_fixture_sha256: sha256(envelope), hash_bytes: bytes.length, tensor_bytes: serialized.length },
  operations: { canonical_json: measure(format), sha256: measure(() => sha256(bytes)),
    legacy_write: measure(write), legacy_header_read: measure(read), legacy_decode: measure(decode),
    ed25519_verify: measure(verify) },
}));
