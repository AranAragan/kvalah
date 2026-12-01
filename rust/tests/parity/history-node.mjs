import { readFileSync } from 'node:fs';
import { loadOracle } from './oracle.mjs';

const [root, mode, file] = process.argv.slice(2);
const oracle = await loadOracle(root, false);
const input = readFileSync(file);
let result;
if (mode === 'checkpoint') {
  const decoded = oracle.tensors.decode(input);
  const reencoded = oracle.tensors.encode(decoded.tensors, decoded.metadata);
  result = {
    sha256: oracle.hash.sha256(input),
    frozen: oracle.schema.frozenAHash(decoded.tensors),
    reencoded_sha256: oracle.hash.sha256(reencoded),
    bytes: input.length,
    same_bytes: input.equals(reencoded),
  };
} else if (mode === 'verify') {
  result = oracle.observations(JSON.parse(input));
} else {
  throw Error('usage: node history-node.mjs ORACLE checkpoint|verify FILE');
}
console.log(JSON.stringify(result));
