import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { createReadStream } from 'node:fs';
import fs from 'node:fs/promises';
import { isIPv4 } from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';
import { freePort } from '../../../test/helpers.mjs';
import { startNative } from '../rust07completion/http-client.mjs';
import { HEARTBEAT_INTERVAL_MS, labSession, PHYSICAL_LAN } from './lab-session.mjs';

const MODEL_SHA = '270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d';
const digest = bytes => createHash('sha256').update(bytes).digest('hex');
const route = '/api/devices';

function lanAddress(value) {
  assert.ok(isIPv4(value) && /^(10\.|192\.168\.|172\.(1[6-9]|2\d|3[01])\.)/.test(value), 'Expected a private LAN IPv4 address');
}

function checkInterface(address) {
  lanAddress(address);
  assert.ok(Object.values(os.networkInterfaces()).flat().some(row => row.address === address && !row.internal),
    'Requested LAN address is not on this device');
}

async function product(app, suffix = '', body, timeout = 20000) {
  const response = await app.api(route + suffix, body, { timeout });
  assert.equal(response.status, 200, `${suffix || '/'}: ${response.body.detail ?? response.body.error ?? response.body.code}`);
  return response.body;
}

async function waitFor(read, description, limit = 25_000) {
  const start = performance.now();
  do {
    const result = await read();
    const elapsed = performance.now() - start;
    if (elapsed > limit) break;
    if (result) return { result, elapsed_ms: elapsed };
    await sleep(Math.min(200, limit - elapsed));
  } while (performance.now() - start < limit);
  throw Error(`Timed out waiting for ${description}`);
}

async function setup(engines, backend, address, other, discovery, mode, output, model, expectedDigest = MODEL_SHA) {
  checkInterface(address);
  lanAddress(other);
  assert.notEqual(address, other);
  assert.ok(['metal', 'cpu', 'cuda'].includes(backend));
  assert.ok(['broadcast', 'unicast'].includes(mode));
  assert.ok(/^\d+$/.test(discovery) && Number(discovery) >= 1024 && Number(discovery) <= 65535);
  const root = await fs.mkdtemp(path.join(path.dirname(path.resolve(output)), 'physical-lan-'));
  const data = path.join(root, 'data');
  const engine = path.join(data, 'llama.cpp', `b12651-${backend}`);
  try {
    await fs.mkdir(path.join(root, 'workspace'));
    await fs.cp(path.resolve(engines), engine, { recursive: true, verbatimSymlinks: true });
    let localModel;
    if (model) {
      const hash = createHash('sha256');
      for await (const bytes of createReadStream(model)) hash.update(bytes);
      assert.equal(hash.digest('hex'), expectedDigest);
      const store = path.join(data, 'ollama-models');
      await fs.mkdir(store);
      localModel = path.join(store, path.basename(model).endsWith('.gguf') ? path.basename(model) : 'fixture.gguf');
      await fs.copyFile(model, localModel);
    }
    return { root, data, model: localModel, env: {
      KVALAH_PEER_BIND: undefined, KVALAH_DISCOVERY_PORT: discovery,
      KVALAH_DISCOVERY_TARGET: mode === 'unicast' ? other : undefined,
      KVALAH_RUST07_CPU_ENGINE_DIR: undefined, KVALAH_RUST07_CPU_MODEL_DIR: undefined,
      KVALAH_RUST07_RPC_TRACE: '1', KVALAH_RUST07_LAN_TRACE: '1',
      CUDA_VISIBLE_DEVICES: backend === 'cuda' ? process.env.CUDA_VISIBLE_DEVICES : '-1',
      OLLAMA_URL: 'http://127.0.0.1:1',
    } };
  } catch (error) {
    await fs.rm(root, { recursive: true, force: true, maxRetries: 5 });
    throw error;
  }
}

async function quiesced(data, allowMissing = false) {
  let fence;
  try { fence = JSON.parse(await fs.readFile(path.join(data, 'resource-ownership.json'), 'utf8')); }
  catch (error) {
    if (allowMissing && error.code === 'ENOENT') return { quiesced: true, generation: null };
    throw error;
  }
  assert.equal(fence.owner, null);
  return { quiesced: true, generation: fence.generation };
}

async function worker([binary, engines, backend, address, host, discovery, mode, output, ...ports]) {
  assert.ok(output);
  assert.ok(ports.length === 0 || ports.length === 2, 'Specify both fixed TCP ports');
  const fixedPorts = ports.map(value => {
    assert.match(value, /^\d+$/);
    const port = Number(value);
    assert.ok(port >= 1024 && port <= 65535);
    return port;
  });
  assert.equal(new Set(fixedPorts).size, fixedPorts.length, 'Fixed TCP ports must differ');
  const lab = await setup(engines, backend, address, host, discovery, mode, output);
  const control = labSession(process.stdin, { lifetimeMs: PHYSICAL_LAN.workerMs });
  const observations = { platform: process.platform, arch: process.arch, backend, starts: [], stops: [],
    deadlines_ms: PHYSICAL_LAN };
  const send = value => process.stdout.write(JSON.stringify(value) + '\n');
  let app, previousPort, stopping;
  function stop() {
    if (!app) return Promise.resolve();
    if (stopping) return stopping;
    const active = app;
    stopping = (async () => {
      if (!control.signal.aborted) {
        try { observations.rpc_log = (await product(active, '', undefined, 1_000)).rpc.log; }
        catch { observations.rpc_log = active.log().split(/\r?\n/).slice(-20); }
      }
      await active.stop();
      observations.stops.push(await quiesced(lab.data, observations.starts.length === 0));
      app = null;
    })().finally(() => { stopping = null; });
    return stopping;
  }
  const onControlLoss = () => { void stop().catch(() => {}); };
  control.signal.addEventListener('abort', onControlLoss, { once: true });
  const signals = (process.platform === 'win32' ? ['SIGINT', 'SIGTERM'] : ['SIGINT', 'SIGTERM', 'SIGHUP'])
    .map(signal => [signal, () => control.stop(signal)]);
  const onOutputError = () => control.stop('output_closed');
  for (const [signal, handler] of signals) process.on(signal, handler);
  process.stdout.on('error', onOutputError);
  async function start() {
    control.signal.throwIfAborted();
    app = await startNative(path.resolve(binary), { ...lab, signal: control.signal });
    control.signal.throwIfAborted();
    let port;
    if (fixedPorts.length) {
      port = fixedPorts[observations.starts.length % fixedPorts.length];
    } else {
      port = await freePort();
      while (port === previousPort) port = await freePort();
    }
    previousPort = port;
    const begin = performance.now();
    const state = await product(app, '/share', { enabled: true, tasks: false, rpc: true, port });
    assert.equal(state.rpc.running, true);
    assert.equal(state.rpc.build, 'b12651');
    const fence = JSON.parse(await fs.readFile(path.join(lab.data, 'resource-ownership.json'), 'utf8'));
    assert.equal(fence.owner, 'distributed_inference');
    const backendObserved = backend === 'cpu' || state.rpc.log.some(line => (
      backend === 'metal' ? /using device MTL\d|\bMTL0\b|ggml_metal_init: GPU name:/i : /using device CUDA\d|ggml_cuda_init: found/i
    ).test(line));
    observations.starts.push({ readiness_ms: performance.now() - begin, port,
      build: state.rpc.build, backend_observed: backendObserved,
      id_sha256: digest(state.self.id), owner: fence.owner });
    return { id: state.self.id, code: state.share.code, port, backend_observed: backendObserved };
  }
  let quit = false;
  try {
    send(await start());
    for await (const line of control.lines) {
      if (control.signal.aborted) break;
      if (line === 'heartbeat') continue;
      if (line === 'offline') { await stop(); send({ offline: true }); }
      else if (line === 'restart' && !app) send(await start());
      else if (line === 'quit') { quit = true; break; }
      else throw Error('Invalid lab worker control message');
    }
    if (!quit) {
      control.signal.throwIfAborted();
      throw Error('Worker control closed without shutdown acknowledgement');
    }
    observations.status = 'PASS';
  } catch (error) {
    observations.status = 'FAIL';
    observations.error = error.message;
    throw error;
  } finally {
    control.stop('completed');
    observations.control_closed = control.signal.reason.message;
    process.stdin.pause();
    try {
      await stop();
      if (observations.starts.length) observations.final_ownership = await quiesced(lab.data);
    } catch (error) {
      observations.status = 'FAIL';
      observations.cleanup_error = error.message;
      observations.disposable_profile_retained = true;
      throw error;
    } finally {
      for (const [signal, handler] of signals) process.removeListener(signal, handler);
      await fs.writeFile(output, JSON.stringify(observations, null, 2) + '\n');
      if (!observations.disposable_profile_retained) {
        await fs.rm(lab.root, { recursive: true, force: true, maxRetries: 5 });
      }
    }
  }
}

async function host([binary, engines, backend, model, address, workerAddress, discovery, mode, output, executable, ...args], inFlight) {
  assert.ok(executable && output);
  const lab = await setup(engines, backend, address, workerAddress, discovery, mode, output, model);
  const evidence = { status: 'FAIL', platform: process.platform, arch: process.arch, discovery: mode,
    scope: 'Physical LAN, direct product TCP and UDP. SSH carries worker control only.', model_sha256: MODEL_SHA,
    deadlines_ms: PHYSICAL_LAN };
  const signal = AbortSignal.timeout(PHYSICAL_LAN.coordinatorMs);
  let stage = 'coordinator_start';
  let app, child, lines, exit, heartbeat;
  let stderr = '';
  async function remote() {
    const record = await Promise.race([
      lines.next(), exit.then(() => { throw Error(`Worker controller exited: ${stderr}`); }),
      sleep(PHYSICAL_LAN.sshResponseMs, undefined, { ref: false }).then(() => { throw Error('Worker controller timeout'); }),
    ]);
    assert.equal(record.done, false, `Worker controller closed stdout: ${stderr}`);
    return JSON.parse(record.value);
  }
  const workerUrl = port => `http://${workerAddress}:${port}`;
  const startupTrace = () => app.log().split(/\r?\n/).filter(line => line.startsWith('{') && line.includes('"event":"rpc_startup"')).map(line => JSON.parse(line));
  const ownership = async () => JSON.parse(await fs.readFile(path.join(lab.data, 'resource-ownership.json'), 'utf8'));
  async function registration(id) {
    return JSON.parse(await fs.readFile(path.join(lab.data, 'devices.json'), 'utf8')).nodes.find(row => row.id === id);
  }
  async function generation(text, cancel = false, afterFirstText) {
    const chat = await app.api('/api/chats', {});
    assert.equal(chat.status, 200);
    const started = performance.now();
    let firstText;
    const events = await app.turn({ chatId: chat.body.id, text, agent: false }, async event => {
      if (event.type === 'delta' && event.text && firstText === undefined) {
        firstText = performance.now() - started;
        afterFirstText?.();
      }
      if (cancel && event.type === 'start') assert.equal((await app.api('/api/cancel', { id: event.runId })).status, 200);
    }, '/api/chat', { timeout: PHYSICAL_LAN.generationMs });
    const last = events.at(-1);
    return { type: last.type, code: last.code, reason: last.reason, error: last.type === 'error' ? last.message : undefined,
      first_text_ms: firstText ?? null,
      completion_ms: performance.now() - started,
      text_bytes: Buffer.byteLength(events.filter(row => row.type === 'delta').map(row => row.text).join('')) };
  }
  async function boundedGeneration(base) {
    const endpoint = new URL(base);
    assert.equal(endpoint.hostname, '127.0.0.1');
    assert.equal(endpoint.protocol, 'http:');
    assert.equal(endpoint.pathname, '/v1');
    const settings = JSON.parse(await fs.readFile(path.join(lab.data, 'settings.json'), 'utf8'));
    assert.equal(settings.baseUrl, base);
    const started = performance.now();
    const response = await fetch(`${base}/chat/completions`, {
      method: 'POST', redirect: 'error', signal: AbortSignal.timeout(25_000),
      headers: { Authorization: `Bearer ${settings.apiKey}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ model: 'pool', max_tokens: 8, temperature: 0,
        messages: [{ role: 'user', content: 'Continue: Once upon a time' }] }),
    });
    assert.equal(response.status, 200);
    const body = await response.json();
    const choice = body.choices?.[0];
    const text = choice?.message?.content;
    const tokens = body.usage?.completion_tokens;
    assert.ok(text?.trim() && tokens > 0 && tokens <= 8);
    return { completion_ms: performance.now() - started, text_bytes: Buffer.byteLength(text),
      tokens, finish_reason: choice.finish_reason };
  }
  try {
    app = await startNative(path.resolve(binary), { ...lab, signal });
    const before = await app.api('/api/state');
    await product(app, '/discover', {});
    stage = 'ssh_control_start';
    child = spawn(executable, args, { stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
    child.stderr.on('data', bytes => { stderr = (stderr + bytes).slice(-5000); });
    child.stdin.on('error', () => {});
    const pulse = () => { if (child.stdin.writable) child.stdin.write('heartbeat\n'); };
    pulse();
    heartbeat = setInterval(pulse, HEARTBEAT_INTERVAL_MS).unref();
    exit = once(child, 'close');
    lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
    const offer = await remote();
    const peer = state => state.nodes.find(row => row.id === offer.id);
    evidence.worker_backend_observed = offer.backend_observed;
    stage = 'signed_pairing';
    const paired = await product(app, '/pair', { address: workerUrl(offer.port), code: offer.code, id: offer.id });
    assert.equal(peer(paired).status.connected, true);
    const saved = await registration(offer.id);
    assert.match(saved.endpointProofKey, /^[0-9a-f]{64}$/);
    evidence.direct_pairing = { pass: true, endpoint_proof_key_pinned: true };
    stage = 'discovery';
    const seen = (await product(app, '/discover', {})).discovered.some(row => row.id === offer.id && row.address === workerAddress);
    evidence.discovery_from_remote_interface = seen;
    stage = 'engine_start';
    await product(app, '/pool/start', { workers: [offer.id], localGpu: false, ctx: 2048, model: lab.model });
    const ready = await waitFor(async () => {
      const { pool } = await product(app);
      assert.notEqual(pool.state, 'error', pool.error);
      return pool.state === 'running' && pool;
    }, 'native RPC pool', PHYSICAL_LAN.engineMs);
    const active = ready.result;
    evidence.pool_ready_ms = ready.elapsed_ms;
    evidence.startup_trace = startupTrace();
    assert.equal((await ownership()).owner, 'distributed_inference');
    assert.ok(active.placements.some(line => line.includes('assigned to device RPC0,')));
    assert.equal((await product(app, '/pool/use', {})).poolInUse, true);
    stage = 'generation';
    const generated = await boundedGeneration(active.baseUrl);
    const { pool: after } = await product(app);
    const initial = active.tunnels[0].stats, final = after.tunnels[0].stats;
    evidence.pool = { context: active.ctx, placements: active.placements, generated,
      bytes_up: final.bytesUp - initial.bytesUp, bytes_down: final.bytesDown - initial.bytesDown };
    assert.ok(evidence.pool.bytes_up > 0 && evidence.pool.bytes_down > 0);
    evidence.cancellation = await generation('Tell a long story about a forest.', true);
    assert.ok(evidence.cancellation.reason === 'cancelled' || evidence.cancellation.code === 'MODEL_CANCELLED');
    assert.equal((await ownership()).owner, 'distributed_inference');
    stage = 'worker_loss';
    if (inFlight) {
      evidence.worker_loss = await generation('Tell a long story beginning Once upon a time.', false, () => {
        evidence.worker_loss_during_stream = true;
        child.stdin.write('offline\n');
      });
      assert.equal(evidence.worker_loss_during_stream, true);
      assert.equal((await remote()).offline, true);
      assert.equal(evidence.worker_loss.code, 'MODEL_STREAM_INTERRUPTED');
    } else {
      child.stdin.write('offline\n');
      assert.equal((await remote()).offline, true);
      evidence.worker_loss = await generation('A new request after the worker stopped.');
      assert.equal(evidence.worker_loss.code, 'MODEL_CONNECTION_LOST');
    }
    await product(app, '/pool/stop', {});
    const restored = (await app.api('/api/state')).body.settings;
    assert.equal(restored.poolInUse, false);
    assert.equal(restored.provider, before.body.settings.provider);
    assert.equal(restored.model, before.body.settings.model);
    evidence.pool_settings_restored = true;
    evidence.host_ownership_released = await quiesced(lab.data);
    assert.equal(peer(await product(app, '/check', {})).status.online, false);
    stage = 'ssh_control_restart';
    child.stdin.write('restart\n');
    const moved = await remote();
    assert.equal(moved.id, offer.id);
    assert.notEqual(moved.port, offer.port);
    stage = 'authenticated_rebind';
    const rebound = await waitFor(async () => {
      const state = await product(app);
      const entry = peer(state);
      return entry?.status.connected && entry.url === workerUrl(moved.port) && entry;
    }, 'authenticated rebind over physical LAN', PHYSICAL_LAN.rebindMs);
    const updated = await registration(offer.id);
    assert.equal(updated.token, saved.token);
    assert.equal(updated.endpointProofKey, saved.endpointProofKey);
    assert.equal((await product(app)).nodes.filter(row => row.id === offer.id).length, 1);
    evidence.lan_trace = app.log().split(/\r?\n/).filter(line => line.includes('"event":"lan_recovery"'));
    stage = 'coordinator_restart';
    await app.stop(); app = null;
    app = await startNative(path.resolve(binary), { ...lab, signal });
    assert.equal(peer(await product(app, '/check', {})).status.connected, true);
    evidence.rebind = { elapsed_ms: rebound.elapsed_ms, same_identity: true, same_pairing: true,
      duplicate_registrations: 0, persisted_after_desktop_restart: true };
    evidence.status = seen && offer.backend_observed ? 'PASS' : 'FAIL';
    assert.equal(evidence.status, 'PASS', 'The physical discovery packet and requested engine backend are required');
  } catch (error) {
    evidence.error = error.message;
    evidence.failure_stage = stage;
    throw error;
  } finally {
    clearInterval(heartbeat);
    if (child) child.stdin.end('quit\n');
    try {
      if (app) {
        evidence.startup_trace ??= startupTrace();
        evidence.lan_trace ??= app.log().split(/\r?\n/).filter(line => line.includes('"event":"lan_recovery"'));
        await app.stop();
      }
      if (exit) {
        const [code] = await Promise.race([exit, sleep(PHYSICAL_LAN.sshShutdownMs, undefined, { ref: false }).then(() => {
          child.kill(); throw Error('Worker shutdown timeout');
        })]);
        assert.equal(code, 0, stderr);
      }
    } catch (error) {
      evidence.status = 'FAIL';
      evidence.cleanup_error = error.message;
      throw error;
    } finally {
      await fs.writeFile(output, JSON.stringify(evidence, null, 2) + '\n');
      await fs.rm(lab.root, { recursive: true, force: true, maxRetries: 5 });
    }
  }
}

export { checkInterface, lanAddress, product, quiesced, setup, waitFor };

if (process.argv[1] && pathToFileURL(path.resolve(process.argv[1])).href === import.meta.url) {
  const [role, ...args] = process.argv.slice(2);
  if (role === 'worker') await worker(args);
  else if (role === 'host' || role === 'host-inflight') await host(args, role === 'host-inflight');
  else throw Error('Select the physical LAN host or worker role');
}
