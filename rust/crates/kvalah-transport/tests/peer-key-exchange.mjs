import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash, createPrivateKey, X509Certificate } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { makeCertificate } from '../../../../compute/coordinator/tls.mjs';
import { newKeyPair } from '../../../../compute/protocol/sign.mjs';

const [binary, output] = process.argv.slice(2).map(value => resolve(value));
const scratch = await mkdtemp(join(tmpdir(), 'kvalah-peer-exchange-'));
const material = makeCertificate();
const modes = { hybrid: 'hybrid-preferred', strict: 'hybrid-required', classical: 'classical-compat' };
const trace = value => value.split(/\r?\n/u).filter(line => line.startsWith('{')).map(JSON.parse)
  .filter(entry => entry.event === 'peer_tls');
const report = {
  scope: 'synthetic product transport over loopback',
  binary_sha256: createHash('sha256').update(await readFile(binary)).digest('hex'),
  base: process.env.KVALAH_CANDIDATE_SHA,
  platform: process.platform,
  status: 'FAIL',
  cases: [],
};

function launch(args, mode) {
  const child = spawn(binary, args, {
    env: { ...process.env, KVALAH_PEER_TLS: mode, KVALAH_PEER_TLS_TRACE: '1' },
    stdio: ['pipe', 'pipe', 'pipe'],
    windowsHide: true,
    timeout: 25000,
  });
  const result = { out: '', err: '', child, exit: once(child, 'close') };
  child.stdout.setEncoding('utf8').on('data', chunk => { result.out += chunk; });
  child.stderr.setEncoding('utf8').on('data', chunk => { result.err += chunk; });
  child.stdin.on('error', () => {});
  return result;
}

async function sample(name, serverMode, clientMode, expected, faultPin) {
  const server = launch(['server', scratch], modes[serverMode]);
  const ready = createInterface({ input: server.child.stdout });
  try {
    const [{ endpoint }] = await Promise.race([
      once(ready, 'line').then(([line]) => [JSON.parse(line)]),
      server.exit.then(() => { throw Error('Native TLS listener exited'); }),
    ]);
    const args = [expected ? 'peer-key-exchange' : 'tls-fault', endpoint, faultPin ?? material.fingerprint];
    if (faultPin) args.push('pin');
    const client = launch(args, modes[clientMode]);
    client.child.stdin.end();
    const [code] = await client.exit;
    assert.equal(code, 0, client.err);
    const result = JSON.parse(client.out);
    const client_trace = trace(client.err);
    if (expected) {
      assert.equal(client_trace.length, 2, 'one Control and one Data handshake');
      assert.deepEqual(client_trace.map(event => event.group), [expected, expected]);
      if (clientMode === 'hybrid') {
        assert.ok(client_trace.every(event => event.compatibility_fallback === (expected !== 'X25519MLKEM768')));
      }
      assert.deepEqual(result.data_reuse, [false, true, true, true]);
    } else {
      assert.equal(result.rejected, true);
      assert.equal(client_trace.length, 0);
      if (faultPin) assert.equal(result.wire, 'UNAUTHORIZED');
    }
    server.child.stdin.end();
    const [serverCode] = await server.exit;
    assert.equal(serverCode, 0, server.err);
    const server_trace = trace(server.err);
    if (expected) assert.deepEqual(server_trace.map(event => event.group), [expected, expected]);
    report.cases.push({ name, serverMode, clientMode, result, client_trace, server_trace });
  } finally {
    ready.close();
    server.child.stdin.end();
    await server.exit;
  }
}

try {
  await writeFile(join(scratch, 'leaf.der'), new X509Certificate(material.cert).raw);
  await writeFile(join(scratch, 'key.der'), createPrivateKey(material.key).export({ format: 'der', type: 'pkcs8' }), { mode: 0o600 });
  await writeFile(join(scratch, 'spki'), newKeyPair().publicKey);
  for (let pair = 1; pair <= 3; pair++) {
    const hybrid = () => sample('hybrid-' + pair, 'hybrid', 'hybrid', 'X25519MLKEM768');
    const classical = () => sample('classical-' + pair, 'classical', 'classical', 'X25519');
    if (pair % 2) { await hybrid(); await classical(); }
    else { await classical(); await hybrid(); }
  }
  await sample('preferred-to-classical', 'classical', 'hybrid', 'X25519');
  await sample('classical-to-preferred', 'hybrid', 'classical', 'X25519');
  await sample('strict-to-preferred', 'hybrid', 'strict', 'X25519MLKEM768');
  await sample('strict-client-denies-classical', 'classical', 'strict');
  await sample('strict-server-denies-classical', 'strict', 'classical');
  await sample('strict-still-checks-pin', 'strict', 'strict', undefined, '00'.repeat(32));
  report.status = 'PASS';
} catch (error) {
  report.failure = String(error.stack ?? error);
  throw error;
} finally {
  await writeFile(output, JSON.stringify(report, null, 2) + '\n');
  await rm(scratch, { recursive: true });
}
