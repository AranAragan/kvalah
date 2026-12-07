import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const destination = process.argv[2];
if (!destination) throw Error('usage: node fuzz-corpus.mjs DESTINATION');
const root = resolve(destination);
const fixtures = name => JSON.parse(readFileSync(new URL('../fixtures/' + name, import.meta.url)));
const cases = fixtures('cases.json');
const golden = fixtures('golden.json').observations;
const parts = new Map(golden.map(({ id, outcome }) => [id, outcome.value?.bytes_b64]));
const seedLimit = 8192;
const nul = Buffer.alloc(1);

function seed(target, id, bytes) {
  if (bytes.length <= seedLimit) {
    const directory = join(root, target);
    mkdirSync(directory, { recursive: true });
    writeFileSync(join(directory, id), bytes);
  }
}

for (const item of cases) {
  const { id, op, data_b64, target, key, signature } = item;
  const bytes = Buffer.from(data_b64 ?? parts.get(id) ?? '', 'base64');
  if (op === 'canonical' || op === 'canonical_hash') seed('json', id, bytes);
  if (op === 'tensor_header' || op === 'tensor_verify' || op === 'tensor_write' && bytes.length) {
    seed('tensors', id, bytes);
  }
  if (op === 'dto') seed('wire', id, bytes);
  if (op === 'target') seed('wire', id, Buffer.from(target));
  if (op === 'ed25519' && !item.canonical) {
    seed('wire', id, Buffer.concat([Buffer.from(key), nul, Buffer.from(signature), nul, bytes]));
  }
}
