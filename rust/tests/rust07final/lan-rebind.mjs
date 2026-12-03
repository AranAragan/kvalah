import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { createSocket } from 'node:dgram';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { freePort, tempDir } from '../../../test/helpers.mjs';
import { startNative } from '../rust07completion/http-client.mjs';

const [binaryInput, output] = process.argv.slice(2);
assert.ok(binaryInput && output);
const binary = await fs.realpath(binaryInput);
const lab = await tempDir('kvalah-rebind-');
const loopback = '127.0.0.1';
// Hosted Darwin runners failed to deliver the loopback broadcast fixture.
// Send the same discovery record over loopback unicast on a dedicated port.
const unicast = process.platform === 'darwin' || process.env.KVALAH_LAB_DISCOVERY_DATAGRAM === '1';
async function boundSocket() {
  const socket = createSocket('udp4');
  socket.bind(0, loopback);
  await once(socket, 'listening');
  return socket;
}
const socket = await boundSocket();
const discoveryPort = socket.address().port;
const peerSocket = unicast ? await boundSocket() : null;
const peerDiscoveryPort = peerSocket?.address().port;
if (peerSocket) await new Promise(resolve => peerSocket.close(resolve));
await new Promise(resolve => socket.close(resolve));
const announcer = unicast ? await boundSocket() : null;
const env = {
  KVALAH_PEER_BIND: loopback, KVALAH_DISCOVERY_TARGET: unicast ? loopback : '127.255.255.255',
  KVALAH_DISCOVERY_PORT: String(discoveryPort), CUDA_VISIBLE_DEVICES: '-1',
  KVALAH_RUST07_LAN_TRACE: '1',
  OLLAMA_URL: 'http://127.0.0.1:1',
};
const ports = new Set();
while (ports.size < 2) ports.add(await freePort());
const [initial, moved] = ports;
const observations = {};
const address = port => `http://${loopback}:${port}`;
let viewer, peer, unusedEndpoint;

async function boot(name) {
  const workspace = path.join(lab, name, 'workspace');
  await fs.mkdir(workspace, { recursive: true });
  const options = name === 'peer' && unicast ? { ...env, KVALAH_DISCOVERY_PORT: String(peerDiscoveryPort) } : env;
  return startNative(binary, { data: path.join(lab, name, 'data'), env: options });
}

function announce(identity, port) {
  if (!announcer) return;
  const bytes = Buffer.from(JSON.stringify({ kvalah: 1, type: 'announce', id: identity.id, name: identity.name,
    version: identity.version, platform: identity.platform, port, modes: { tasks: false, rpc: false }, links: [] }));
  return new Promise((resolve, reject) => announcer.send(bytes, discoveryPort, loopback, error => error ? reject(error) : resolve()));
}

async function device(app, suffix = '', input) {
  const response = await app.api('/api/devices' + suffix, input);
  assert.equal(response.status, 200, JSON.stringify({ route: suffix, code: response.body.code, error: response.body.error }));
  return response.body;
}

function sharing(app, port) {
  return device(app, '/share', { enabled: true, tasks: false, rpc: false, port });
}

async function waitFor(f, timeout) {
  const begin = performance.now();
  do {
    const result = await f();
    if (result) return { result, elapsed: performance.now() - begin };
    await sleep(200);
  } while (performance.now() - begin < timeout);
  throw Error('Timed out waiting for observed native peer state');
}

async function localRegistration() {
  const filename = path.join(lab, 'viewer', 'data', 'devices.json');
  const profile = JSON.parse(await fs.readFile(filename, 'utf8'));
  return { filename, profile };
}

let status = 'FAIL';
try {
  viewer = await boot('viewer');
  const viewerId = (await device(viewer)).self.id;
  peer = await boot('peer');
  const offer = await sharing(peer, initial);
  const id = offer.self.id;
  const seen = await waitFor(async () => {
    await announce(offer.self, initial);
    return (await device(viewer, '/discover', {})).discovered.find(row => row.id === id && row.port === initial);
  }, 6000);
  assert.equal(seen.result.address, loopback);
  const paired = await device(viewer, '/pair', { address: address(initial), code: offer.share.code, id });
  const node = state => state.nodes.find(row => row.id === id);
  assert.ok(node(paired).status.connected && node(paired).status.info.id === id);
  assert.equal(node(paired).token, undefined);
  const original = node((await localRegistration()).profile);
  assert.match(original.endpointProofKey, /^[0-9a-f]{64}$/);
  const pinned = original.endpointProofKey;
  const credential = createHash('sha256').update(original.token).digest('hex');
  observations.discovery_and_first_pairing = { selected_source: loopback, paired_once: true, key_enrolled: true };

  // Model an old registration from before endpoint proofs. This is a copy in a disposable profile.
  await viewer.stop(); viewer = null;
  const legacy = await localRegistration();
  delete node(legacy.profile).endpointProofKey;
  await fs.writeFile(legacy.filename, JSON.stringify(legacy.profile));
  viewer = await boot('viewer');
  assert.equal((await device(viewer)).self.id, viewerId);
  assert.equal(node(await device(viewer, '/check', {})).status.connected, true);
  assert.equal(node((await localRegistration()).profile).endpointProofKey, pinned);
  observations.existing_registration_upgraded_at_trusted_address = true;

  await peer.stop(); peer = null;
  const offline = node(await device(viewer, '/check', {}));
  assert.equal(offline.status.online, false);
  assert.ok(offline.status.lastConfirmed.at);
  const observed = [];
  unusedEndpoint = http.createServer((req, res) => {
    observed.push({ route: req.url, bearer: 'x-kvalah-token' in req.headers });
    req.resume();
    res.writeHead(401).end();
  });
  unusedEndpoint.listen(initial, loopback);
  await once(unusedEndpoint, 'listening');
  const rejected = node(await device(viewer, '/check', {}));
  assert.equal(rejected.status.connected, false);
  assert.equal(rejected.url, address(initial));
  assert.ok(observed.length && observed.every(row => row.route === '/peer/endpoint-proof' && !row.bearer));
  observations.identity_refusal_at_prior_endpoint = { rejected: true, calls: observed, retained_snapshot: true };

  const expired = await waitFor(async () => !(await device(viewer)).discovered.some(row => row.id === id), 42_000);
  observations.stale_discovery = { expired: true, elapsed_ms: expired.elapsed, registration_retained: true };
  // Restart immediately before changing the port so a periodic check cannot hide an event-driven regression.
  await viewer.stop(); viewer = await boot('viewer');
  await device(viewer);
  peer = await boot('peer');
  assert.equal((await device(peer)).self.id, id);
  const reopened = await sharing(peer, moved);
  assert.ok(reopened.share.hosts.some(row => row.id === viewerId));
  // Passive GET polling makes no explicit authenticated recovery requests.
  const restored = await waitFor(async () => {
    await announce(reopened.self, moved);
    const row = node(await device(viewer));
    return row?.status.connected && row.status.info.id === id && row.url === address(moved) && row;
  }, 10_000);
  assert.equal(node((await localRegistration()).profile).endpointProofKey, pinned);
  assert.equal(createHash('sha256').update(node((await localRegistration()).profile).token).digest('hex'), credential);
  assert.equal((await device(viewer)).nodes.filter(row => row.id === id).length, 1);
  assert.ok(viewer.log().split(/\r?\n/).some(line => line.includes('"stage":"endpoint_persisted"')
    && line.includes('"rebound":true')));
  observations.port_change_and_peer_restart = { background_reconnected: true, elapsed_ms: restored.elapsed,
    same_id: true, same_credential: true, persisted_endpoint: true, duplicate_registrations: 0 };

  await viewer.stop(); viewer = null;
  viewer = await boot('viewer');
  assert.equal((await device(viewer)).self.id, viewerId);
  assert.equal(node((await localRegistration()).profile).url, address(moved));
  assert.equal(node(await device(viewer, '/check', {})).status.connected, true);
  observations.desktop_restart = { persisted_endpoint: true, authenticated_without_pairing: true };
  await device(peer, '/hosts/revoke', { id: viewerId });
  const revoked = node(await device(viewer, '/check', {}));
  assert.equal(revoked.status.connected, false);
  assert.equal(revoked.url, address(moved));
  assert.ok(revoked.status.lastConfirmed.at);
  observations.revoked_registration = { rejected: true, snapshot_preserved: true };
  status = 'PASS';
  console.log('PASS isolated signed LAN endpoint recovery, offline/revoke, and durable registration');
} finally {
  if (announcer) await new Promise(resolve => announcer.close(resolve));
  if (unusedEndpoint) {
    const closed = new Promise(resolve => unusedEndpoint.close(resolve));
    unusedEndpoint.closeAllConnections();
    await closed;
  }
  await Promise.allSettled([viewer?.stop(), peer?.stop()]);
  await fs.writeFile(output, JSON.stringify({ status, observations, platform: process.platform,
    arch: process.arch, binary_sha256: createHash('sha256').update(await fs.readFile(binary)).digest('hex'),
    scope: unicast ? 'local processes and synthetic unicast discovery' : 'local processes and UDP loopback broadcast',
    physical_interfaces: 'NOT_RUN', address_family_change: 'NOT_RUN' }, null, 2) + '\n');
  await fs.rm(lab, { recursive: true, force: true, maxRetries: 5 });
}
