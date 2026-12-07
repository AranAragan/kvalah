import {createHash, createPrivateKey, X509Certificate} from 'node:crypto';
import {mkdir, writeFile} from 'node:fs/promises';
import {join, resolve} from 'node:path';
import {makeCertificate} from '../../compute/coordinator/tls.mjs';
import {newKeyPair} from '../../compute/protocol/sign.mjs';

const root = resolve(process.argv[2]);
await mkdir(root);
const tls = makeCertificate();
const device = newKeyPair();
const leaf = new X509Certificate(tls.cert).raw;
for (const [name, value] of [
  ['leaf.der', leaf],
  ['tls.key.der', createPrivateKey(tls.key).export({format: 'der', type: 'pkcs8'})],
  ['fixture.key', device.privateKey],
]) {
  await writeFile(join(root, name), value, {flag: 'wx', mode: 0o600});
}
console.log(createHash('sha256').update(leaf).digest('hex'));
