import {createPrivateKey, randomBytes, randomUUID, X509Certificate} from 'node:crypto';
import {mkdir, readFile, writeFile} from 'node:fs/promises';
import {resolve, join} from 'node:path';
import {makeCertificate} from '../../compute/coordinator/tls.mjs';
import {newKeyPair, signJSON, verifyJSON} from '../../compute/protocol/sign.mjs';

// Disposable credentials for the signed synthetic data gate. Keep these two
// files inside the lab exclusively and never include them in evidence.
const [layoutPath, outPath, sender, receiver, rawPort, rawCapacity] = process.argv.slice(2);
if (layoutPath === 'refresh') {
  // Honor the original series deadline. Read the original request each time,
  // which also keeps the signed layout, peer pin and recipient immutable.
  const serve = JSON.parse(await readFile(join(outPath, 'serve.json'), 'utf8'));
  const request = JSON.parse(await readFile(join(outPath, 'receive.json'), 'utf8'));
  const previous = request.grant.manifest;
  const deadline = previous.expires + 15 * 60_000;
  const expires = Math.min(Date.now() + 120_000, deadline);
  if (expires <= Date.now() || request.authority !== serve.replica.authority
      || previous.kind !== 'storage-read' || previous.artifact !== request.layout.sha256
      || previous.fingerprint !== request.peer.fingerprint || previous.peer !== request.peer.id
      || previous.artifact !== serve.replica.checkpoint.manifest.artifact.sha256
      || previous.task !== request.task || previous.device !== request.device
      || !verifyJSON(request.authority, previous, request.grant.signature)) {
    throw Error('The original laboratory grant does not authorise a renewal');
  }
  const manifest = {...previous, expires};
  const signature = signJSON(serve.signer, manifest);
  if (!verifyJSON(request.authority, manifest, signature)) throw Error('The authority key changed');
  await writeFile(resolve(sender), JSON.stringify({...request, grant: {manifest, signature}}) + '\n',
    {flag: 'wx', mode: 0o600});
  console.log(JSON.stringify({artifact: previous.artifact, expires, series_deadline: deadline}));
  process.exit(0);
}
const privateIp = ip => /^(?:10\.|192\.168\.|172\.(?:1[6-9]|2[0-9]|3[01])\.)/.test(ip ?? '')
    && ip.split('.').length === 4 && ip.split('.').every(n => /^\d{1,3}$/.test(n) && Number(n) <= 255);
const loopback = sender === '127.0.0.1' && sender === receiver;
const port = Number(rawPort), data_path_bps = Number(rawCapacity);
if ((!loopback && (!privateIp(sender) || !privateIp(receiver) || sender === receiver))
    || !Number.isInteger(port) || port < 1024 || port > 65535
    || !Number.isSafeInteger(data_path_bps) || data_path_bps < 64_000 || data_path_bps > 10_000_000_000) {
  throw Error('Expected two explicit private IPv4 addresses, a port and a path capacity');
}
const authority = newKeyPair(), worker = newKeyPair();
const device = 'dev-' + randomBytes(16).toString('hex'), task = randomUUID();
const project = 'proj-' + randomBytes(6).toString('hex');
const {cert, key} = makeCertificate();
const leaf = new X509Certificate(cert);
const peer = {id: 'adaptive-gate', endpoint: `https://${sender}:${port}`,
  fingerprint: leaf.fingerprint256, artifacts: []};
const layout = JSON.parse(await readFile(resolve(layoutPath), 'utf8'));
if (![32, 512, 2048].includes(layout.bytes / (1 << 20))) {
  throw Error('The gate accepts the bounded synthetic fixture sizes only');
}
peer.artifacts.push(layout.sha256);
const envelope = data => {
  const manifest = {format: 'kvalah-expert-fusion/v1', ...data};
  return {manifest, signature: signJSON(authority.privateKey, manifest)};
};
const checkpoint = envelope({kind: 'storage-checkpoint', artifact: layout});
const grant = envelope({kind: 'storage-read', device, device_key: worker.publicKey,
  task, artifact: layout.sha256, peer: peer.id, fingerprint: peer.fingerprint, expires: Date.now() + 120_000});
const serve = {port, project, signer: authority.privateKey, cert: leaf.raw.toString('base64'),
  key: createPrivateKey(key).export({format: 'der', type: 'pkcs8'}).toString('base64'),
  replica: {id: peer.id, authority: authority.publicKey, consent: true, quota: layout.bytes * 2,
    checkpoint, source_file: 'source.bin'}};
if (!loopback) serve.network = {bind: sender, sources: [receiver], data_path_bps};
const receive = {peer, grant, authority: authority.publicKey, task, device,
  fixture_pkcs8: worker.privateKey, layout, budget: layout.bytes * 2, deadline_s: 115};
if (!loopback) receive.source_ip = receiver;
const out = resolve(outPath);
await mkdir(out, {mode: 0o700});
for (const [name, value] of [['serve', serve], ['receive', receive]]) {
  await writeFile(join(out, name + '.json'), JSON.stringify(value) + '\n', {flag: 'wx', mode: 0o600});
}
console.log(JSON.stringify({artifact: layout.sha256, bytes: layout.bytes, expires: grant.manifest.expires,
  receiver_key_is_fixture: true, tls_fingerprint: leaf.fingerprint256}));
