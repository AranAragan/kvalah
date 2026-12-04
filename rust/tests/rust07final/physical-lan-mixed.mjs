import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { startNative } from '../rust07completion/http-client.mjs';
import { HEARTBEAT_INTERVAL_MS, PHYSICAL_LAN } from './lab-session.mjs';
import { readInferenceTrace } from './rpc-observation.mjs';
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
  const pinned = ['-o', 'HostName=' + config.address, '-o', 'StrictHostKeyChecking=yes',
    '-o', 'BatchMode=yes'];
  const child = spawn('ssh', [...pinned, ...config.ssh], { windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'] });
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
        sleep(PHYSICAL_LAN.sshResponseMs, undefined, { ref: false }).then(() => { throw Error(`${config.name} controller timeout`); }),
      ]);
      assert.equal(entry.done, false, stderr);
      return JSON.parse(entry.value);
    },
    async close() {
      clearInterval(heartbeat);
      if (child.stdin.writable) child.stdin.end('quit\n');
      const [status] = await Promise.race([closed, sleep(PHYSICAL_LAN.sshShutdownMs, undefined, { ref: false }).then(() => {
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
  host_gpu_requested: spec.local_gpu === true, peers: [], deadlines_ms: PHYSICAL_LAN };
const log = spec.rpc_diagnostics === true ? path.join(lab.root, 'engine-trace.log') : undefined;
if (log) Object.assign(lab.env, { GGML_RPC_DEBUG: '3', LLAMA_ARG_LOG_FILE: log });
const signal = AbortSignal.timeout(PHYSICAL_LAN.coordinatorMs);
const controls = [];
let app;
let stage = 'coordinator_start';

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
  }, 'admitted physical inference pool', PHYSICAL_LAN.engineMs);
  const active = ready.result;
  assert.ok(entries.every((_, index) => active.placements.some(line => line.includes(`assigned to device RPC${index},`))));
  if (spec.local_gpu === true && spec.backend === 'cuda') {
    assert.ok(active.placements.some(line => /assigned to device CUDA\d,/i.test(line)), 'No layer on the local CUDA GPU');
  }
  assert.equal((await product(app, '/pool/use', {})).poolInUse, true);
  return { active, ready_ms: performance.now() - begin };
}

async function response(active, evidence) {
  const endpoint = new URL('/v1/chat/completions', active.baseUrl);
  assert.equal(endpoint.hostname, '127.0.0.1');
  assert.equal(endpoint.protocol, 'http:');
  const settings = JSON.parse(await fs.readFile(path.join(lab.data, 'settings.json'), 'utf8'));
  assert.equal(settings.baseUrl, active.baseUrl);
  assert.ok(typeof settings.apiKey === 'string' && settings.apiKey.length > 0);
  const started = performance.now();
  const reply = await fetch(endpoint, { method: 'POST', redirect: 'error', signal: AbortSignal.timeout(PHYSICAL_LAN.generationMs),
    headers: { Authorization: `Bearer ${settings.apiKey}`, 'Content-Type': 'application/json' },
    body: JSON.stringify({ model: 'pool', stream: true,
      stream_options: { include_usage: true }, chat_template_kwargs: { enable_thinking: false }, temperature: 0, seed: 42, max_tokens: 8,
      messages: [{ role: 'user', content: 'Continue this phrase in a few words: Once upon a time' }] }) });
  evidence.http_status = reply.status;
  assert.equal(reply.status, 200);
  const decoder = new TextDecoder();
  let buffer = '', text = '';
  for await (const bytes of reply.body) {
    evidence.first_body_ms ??= performance.now() - started;
    buffer += decoder.decode(bytes, { stream: true });
    let end;
    while ((end = buffer.indexOf('\n')) !== -1) {
      const line = buffer.slice(0, end).trim();
      buffer = buffer.slice(end + 1);
      if (!line.startsWith('data:')) continue;
      if (line.slice(5).trim() === '[DONE]') { evidence.done = true; continue; }
      const chunk = JSON.parse(line.slice(5));
      if (chunk.error) throw Error('Inference engine returned a stream error');
      const choice = chunk.choices?.[0];
      const delta = choice?.delta?.content;
      const reasoning = choice?.delta?.reasoning_content ?? choice?.delta?.reasoning;
      if (typeof delta === 'string' && delta) {
        evidence.ttft_ms ??= performance.now() - started;
        evidence.visible_bytes = (evidence.visible_bytes ?? 0) + Buffer.byteLength(delta);
        text += delta;
      }
      if (typeof reasoning === 'string' && reasoning) {
        evidence.first_reasoning_ms ??= performance.now() - started;
        evidence.reasoning_bytes = (evidence.reasoning_bytes ?? 0) + Buffer.byteLength(reasoning);
      }
      if (choice?.finish_reason) evidence.finish_reason = choice.finish_reason;
      if (chunk.usage) evidence.usage = chunk.usage;
      if (chunk.timings) evidence.engine_timings = chunk.timings;
    }
  }
  evidence.stream_closed = true;
  assert.ok(text.trim() && evidence.ttft_ms !== undefined,
    evidence.reasoning_bytes ? 'Engine produced reasoning without visible text' : 'Stream closed without visible text');
  const { pool: after } = await product(app);
  const traffic = active.tunnels.map((row, index) => ({ slot: index,
    bytes_up: after.tunnels[index].stats.bytesUp - row.stats.bytesUp,
    bytes_down: after.tunnels[index].stats.bytesDown - row.stats.bytesDown }));
  assert.ok(traffic.every(row => row.bytes_up > 0 && row.bytes_down > 0));
  Object.assign(evidence, { context: active.ctx, placements: active.placements, traffic,
    completion_ms: performance.now() - started, text_bytes: Buffer.byteLength(text) });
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
    }, '/api/chat', { timeout: PHYSICAL_LAN.generationMs });
  return { first_text: first, terminal: records.at(-1).type, code: records.at(-1).code, reason: records.at(-1).reason };
}

try {
  app = await startNative(path.resolve(spec.desktop), { ...lab, signal });
  await product(app, '/discover', {});
  stage = 'ssh_control_start';
  for (const config of spec.workers) controls.push(remote(config));
  const entries = await Promise.all(controls.map(async control => ({ ...await control.receive(), control })));
  assert.equal(new Set(entries.map(entry => entry.id)).size, spec.workers.length);
  stage = 'signed_pairing';
  for (const entry of entries) {
    assert.equal(entry.backend_observed, true);
    const state = await product(app, '/pair', { address: peerUrl(entry), code: entry.code, id: entry.id });
    assert.equal(peer(state, entry).status.connected, true);
    entry.pinned = authority(peer(await profile(), entry));
    recorded.peers.push({ name: entry.control.config.name, backend: entry.control.config.backend, signed: true });
  }
  stage = 'discovery';
  const discovery = await waitFor(async () => {
    const { discovered } = await product(app, '/discover', {});
    return entries.every(entry => discovered.some(row => row.id === entry.id && row.address === entry.control.config.address));
  }, 'direct discovery of all physical workers');
  recorded.discovery_after_pair_ms = discovery.elapsed_ms;
  stage = 'engine_start';
  const { active, ready_ms } = await pool(entries);
  recorded.pool_ms = ready_ms;
  recorded.pool_ready = { context: active.ctx, placements: active.placements, devices: active.observedDevices };
  stage = 'generation';
  recorded.generation = {};
  await response(active, recorded.generation);
  stage = 'cancellation';
  recorded.cancellation = await turn(undefined, true);
  assert.ok(recorded.cancellation.code === 'MODEL_CANCELLED' || recorded.cancellation.reason === 'cancelled');

  if (scenario !== 'smoke') {
    stage = 'worker_loss';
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
    stage = 'ssh_control_restart';
    lost.forEach(entry => entry.control.send('restart'));
    for (const entry of lost) {
      const worker = await entry.control.receive();
      assert.equal(worker.id, entry.id);
      assert.notEqual(worker.port, entry.port);
      entry.port = worker.port;
    }
    stage = 'authenticated_rebind';
    recorded.recovery_ms = (await waitFor(async () => {
      const state = await product(app);
      return entries.every(entry => peer(state, entry)?.status.connected && peer(state, entry).url === peerUrl(entry));
    }, 'authenticated mixed peer recovery', PHYSICAL_LAN.rebindMs)).elapsed_ms;
    for (const entry of entries) assert.equal(authority(peer(await profile(), entry)), entry.pinned);
    stage = 'coordinator_restart';
    await app.stop();
    app = await startNative(path.resolve(spec.desktop), { ...lab, signal });
    const restored = await product(app, '/check', {});
    assert.ok(entries.every(entry => peer(restored, entry)?.status.connected));
    stage = 'engine_restart';
    const reopened = await pool(entries);
    stage = 'generation_after_recovery';
    recorded.after_recovery = {};
    await response(reopened.active, recorded.after_recovery);
  }
  await product(app, '/pool/stop', {});
  recorded.host_ownership = await quiesced(lab.data);
  recorded.status = 'PASS';
} catch (error) {
  recorded.error = error.message;
  recorded.failure_stage = stage;
  if (app) {
    try {
      const { pool: failedPool } = await product(app, '', undefined, 1_000);
      recorded.last_pool = { state: failedPool.state, context: failedPool.ctx,
        placements: failedPool.placements, tunnels: failedPool.tunnels?.map(row => row.stats) };
    } catch { /* The stage and original error remain the authoritative failure. */ }
  }
  throw error;
} finally {
  const stops = await Promise.allSettled([...controls.map(control => control.close()), app?.stop()]);
  const cleanupErrors = stops.filter(row => row.status === 'rejected').map(row => String(row.reason));
  recorded.cleanup_errors = cleanupErrors;
  if (cleanupErrors.length) recorded.status = 'FAIL';
  if (log) recorded.engine_trace = await readInferenceTrace(log);
  await fs.writeFile(spec.output, JSON.stringify(recorded, null, 2) + '\n');
  if (!cleanupErrors.length) await fs.rm(lab.root, { recursive: true, force: true, maxRetries: 5 });
}
assert.equal(recorded.status, 'PASS');
