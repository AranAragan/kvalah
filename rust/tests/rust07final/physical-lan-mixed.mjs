import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { startNative } from '../rust07completion/http-client.mjs';
import { HEARTBEAT_INTERVAL_MS } from './lab-session.mjs';
import { checkInterface, lanAddress, product, quiesced, setup, waitFor } from './physical-lan.mjs';

const configuration = await fs.readFile(process.argv[2], 'utf8');
const spec = JSON.parse(configuration.replace(/^\uFEFF/, ''));
const scenario = spec.scenario ?? 'smoke';
assert.ok(['smoke', 'before-token', 'in-flight', 'multi-loss'].includes(scenario));
assert.ok([1, 2].includes(spec.workers.length));
assert.equal(new Set([spec.address, ...spec.workers.map(row => row.address)]).size, spec.workers.length + 1);
const backends = spec.workers.map(row => row.backend);
assert.ok(backends.every(backend => ['cuda', 'metal'].includes(backend)));
assert.equal(new Set(backends).size, spec.workers.length);
if (scenario === 'multi-loss') assert.equal(spec.workers.length, 2);
assert.match(spec.model_sha256, /^[0-9a-f]{64}$/);
assert.ok(Number.isInteger(spec.context) && spec.context >= 1024 && spec.context <= 32768);
checkInterface(spec.address);
spec.workers.forEach(row => lanAddress(row.address));

function remote(config) {
  const child = spawn('ssh', config.ssh, { windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'] });
  const closed = once(child, 'close');
  closed.catch(() => {});
  let stderr = '';
  child.stderr.on('data', chunk => { stderr = (stderr + chunk).slice(-4_000); });
  child.stdin.on('error', () => {});
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const send = value => { if (child.stdin.writable) child.stdin.write(value + '\n'); };
  send('heartbeat');
  const heartbeat = setInterval(() => send('heartbeat'), HEARTBEAT_INTERVAL_MS).unref();
  return {
    config, send,
    async receive() {
      const entry = await Promise.race([
        lines.next(), closed.then(() => { throw Error(`${config.name} controller exited: ${stderr}`); }),
        sleep(28_000, undefined, { ref: false }).then(() => { throw Error(`${config.name} controller timeout`); }),
      ]);
      assert.equal(entry.done, false, stderr);
      return JSON.parse(entry.value);
    },
    async close() {
      clearInterval(heartbeat);
      if (child.stdin.writable) child.stdin.end('quit\n');
      const [status] = await Promise.race([closed, sleep(22_000, undefined, { ref: false }).then(() => {
        child.kill();
        throw Error(`${config.name} controller shutdown timeout`);
      })]);
      assert.equal(status, 0, stderr);
    },
  };
}

const lab = await setup(spec.engine, spec.backend, spec.address, spec.workers[0].address,
  String(spec.discovery_port), spec.discovery, spec.output, spec.model, spec.model_sha256);
const recorded = { status: 'FAIL', scenario, discovery: spec.discovery, model_sha256: spec.model_sha256,
  context_requested: spec.context, runtime: 'native Rust Desktop', host_backend: spec.backend,
  host_gpu_requested: spec.local_gpu === true, peers: [] };
const controls = [];
let app;

function peerUrl(entry, port = entry.port) { return `http://${entry.control.config.address}:${port}`; }
function peer(state, entry) { return state.nodes.find(row => row.id === entry.id); }
async function profile() { return JSON.parse(await fs.readFile(path.join(lab.data, 'devices.json'), 'utf8')); }
function authority(node) { return createHash('sha256').update(JSON.stringify([node.token, node.endpointProofKey])).digest('hex'); }

async function pool(entries) {
  const begin = performance.now();
  await product(app, '/pool/start', { workers: entries.map(row => row.id), localGpu: spec.local_gpu === true,
    ctx: spec.context, model: lab.model });
  const ready = await waitFor(async () => {
    const { pool: status } = await product(app);
    assert.notEqual(status.state, 'error', status.error);
    return status.state === 'running' && status;
  }, 'admitted physical inference pool', 75_000);
  const active = ready.result;
  assert.ok(entries.every((_, index) => active.placements.some(line => line.includes(`assigned to device RPC${index},`))));
  if (spec.local_gpu === true && spec.backend === 'cuda') {
    assert.ok(active.placements.some(line => /assigned to device CUDA\d,/i.test(line)), 'No layer on the local CUDA GPU');
  }
  assert.equal((await product(app, '/pool/use', {})).poolInUse, true);
  return { active, ready_ms: performance.now() - begin };
}

async function response(active) {
  const endpoint = new URL('/v1/chat/completions', active.baseUrl);
  assert.equal(endpoint.hostname, '127.0.0.1');
  assert.equal(endpoint.protocol, 'http:');
  const settings = JSON.parse(await fs.readFile(path.join(lab.data, 'settings.json'), 'utf8'));
  assert.equal(settings.baseUrl, active.baseUrl);
  assert.ok(typeof settings.apiKey === 'string' && settings.apiKey.length > 0);
  const started = performance.now();
  const reply = await fetch(endpoint, { method: 'POST', redirect: 'error', signal: AbortSignal.timeout(45_000),
    headers: { Authorization: `Bearer ${settings.apiKey}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ model: 'pool', stream: true,
      stream_options: { include_usage: true }, chat_template_kwargs: { enable_thinking: false }, temperature: 0, seed: 42, max_tokens: 8,
      messages: [{ role: 'user', content: 'Continue this phrase in a few words: Once upon a time' }] }) });
  assert.equal(reply.status, 200);
  const decoder = new TextDecoder();
  let buffer = '', text = '', ttft, usage, timings;
  for await (const bytes of reply.body) {
    buffer += decoder.decode(bytes, { stream: true });
    let end;
    while ((end = buffer.indexOf('\n')) !== -1) {
      const line = buffer.slice(0, end).trim();
      buffer = buffer.slice(end + 1);
      if (!line.startsWith('data:') || line.slice(5).trim() === '[DONE]') continue;
      const chunk = JSON.parse(line.slice(5));
      const delta = chunk.choices?.[0]?.delta?.content;
      if (delta) { ttft ??= performance.now() - started; text += delta; }
      usage = chunk.usage ?? usage;
      timings = chunk.timings ?? timings;
    }
  }
  assert.ok(text.trim() && ttft !== undefined);
  const { pool: after } = await product(app);
  const traffic = active.tunnels.map((row, index) => ({ slot: index,
    bytes_up: after.tunnels[index].stats.bytesUp - row.stats.bytesUp,
    bytes_down: after.tunnels[index].stats.bytesDown - row.stats.bytesDown }));
  assert.ok(traffic.every(row => row.bytes_up > 0 && row.bytes_down > 0));
  return { context: active.ctx, placements: active.placements, traffic, ttft_ms: ttft,
    completion_ms: performance.now() - started, text_bytes: Buffer.byteLength(text),
    usage: usage ?? null, engine_timings: timings ?? null };
}

async function turn(afterFirst, cancel = false, afterStart) {
  const chat = await app.api('/api/chats', {});
  assert.equal(chat.status, 200);
  let first = false;
  const records = await app.turn({ chatId: chat.body.id, text: 'Tell a long story beginning Once upon a time.', agent: false },
    async event => {
      if (event.type === 'delta' && event.text && !first) { first = true; afterFirst?.(); }
      if (event.type === 'start') {
        afterStart?.();
        if (cancel) assert.equal((await app.api('/api/cancel', { id: event.runId })).status, 200);
      }
    }, '/api/chat', { timeout: 45_000 });
  return { first_text: first, terminal: records.at(-1).type, code: records.at(-1).code, reason: records.at(-1).reason };
}

try {
  app = await startNative(path.resolve(spec.desktop), lab);
  await product(app, '/discover', {});
  for (const config of spec.workers) controls.push(remote(config));
  const entries = await Promise.all(controls.map(async control => ({ ...await control.receive(), control })));
  assert.equal(new Set(entries.map(entry => entry.id)).size, spec.workers.length);
  for (const entry of entries) {
    assert.equal(entry.backend_observed, true);
    const state = await product(app, '/pair', { address: peerUrl(entry), code: entry.code, id: entry.id });
    assert.equal(peer(state, entry).status.connected, true);
    entry.pinned = authority(peer(await profile(), entry));
    recorded.peers.push({ name: entry.control.config.name, backend: entry.control.config.backend, signed: true });
  }
  const discovery = await waitFor(async () => {
    const { discovered } = await product(app, '/discover', {});
    return entries.every(entry => discovered.some(row => row.id === entry.id && row.address === entry.control.config.address));
  }, 'direct discovery of all physical workers');
  recorded.discovery_after_pair_ms = discovery.elapsed_ms;
  const { active, ready_ms } = await pool(entries);
  recorded.pool_ms = ready_ms;
  recorded.generation = await response(active);
  recorded.cancellation = await turn(undefined, true);
  assert.ok(recorded.cancellation.code === 'MODEL_CANCELLED' || recorded.cancellation.reason === 'cancelled');

  if (scenario !== 'smoke') {
    const lost = entries.slice(0, scenario === 'multi-loss' ? 2 : 1);
    const offline = () => lost.forEach(entry => entry.control.send('offline'));
    if (scenario === 'before-token') {
      recorded.loss = await turn(undefined, false, offline);
      await Promise.all(lost.map(async entry => assert.equal((await entry.control.receive()).offline, true)));
      assert.equal(recorded.loss.first_text, false);
      assert.equal(recorded.loss.code, 'MODEL_CONNECTION_LOST');
    } else {
      recorded.loss = await turn(offline);
      assert.equal(recorded.loss.first_text, true);
      assert.equal(recorded.loss.code, 'MODEL_STREAM_INTERRUPTED');
      await Promise.all(lost.map(async entry => assert.equal((await entry.control.receive()).offline, true)));
    }
    await product(app, '/pool/stop', {});
    await quiesced(lab.data);
    lost.forEach(entry => entry.control.send('restart'));
    for (const entry of lost) {
      const worker = await entry.control.receive();
      assert.equal(worker.id, entry.id);
      assert.notEqual(worker.port, entry.port);
      entry.port = worker.port;
    }
    recorded.recovery_ms = (await waitFor(async () => {
      const state = await product(app);
      return entries.every(entry => peer(state, entry)?.status.connected && peer(state, entry).url === peerUrl(entry));
    }, 'authenticated mixed peer recovery', 30_000)).elapsed_ms;
    for (const entry of entries) assert.equal(authority(peer(await profile(), entry)), entry.pinned);
    await app.stop();
    app = await startNative(path.resolve(spec.desktop), lab);
    const restored = await product(app, '/check', {});
    assert.ok(entries.every(entry => peer(restored, entry)?.status.connected));
    const reopened = await pool(entries);
    recorded.after_recovery = await response(reopened.active);
  }
  await product(app, '/pool/stop', {});
  recorded.host_ownership = await quiesced(lab.data);
  recorded.status = 'PASS';
} catch (error) {
  recorded.error = error.message;
  throw error;
} finally {
  const stops = await Promise.allSettled([...controls.map(control => control.close()), app?.stop()]);
  const cleanupErrors = stops.filter(row => row.status === 'rejected').map(row => String(row.reason));
  recorded.cleanup_errors = cleanupErrors;
  if (cleanupErrors.length) recorded.status = 'FAIL';
  await fs.writeFile(spec.output, JSON.stringify(recorded, null, 2) + '\n');
  if (!cleanupErrors.length) await fs.rm(lab.root, { recursive: true, force: true, maxRetries: 5 });
}
assert.equal(recorded.status, 'PASS');
