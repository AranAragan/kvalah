import assert from 'node:assert/strict';
import { fork } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { createKvalahOffload } from '../../../offload/compute/index.mjs';
import { createServiceApp, electService, servicePaths } from '../../../offload/compute/service.mjs';

async function waitFor(check, description) {
  const until = performance.now() + 15_000;
  while (performance.now() < until) {
    const result = check();
    if (result) return result;
    await sleep(20);
  }
  throw Error('Timed out waiting for ' + description);
}

async function child(role, required) {
  const notify = (event, data = {}) => process.send({ event, ...data });
  const env = process.env;
  const locations = servicePaths(env, env.KVALAH_DATA_DIR);
  const createApp = () => createKvalahOffload({ env });
  const released = new Promise(resolve => process.on('message', cmd => { if (cmd === 'release') resolve(); }));
  let mode = 'boot';
  let connection;
  async function connect() {
    const next = await electService({
      socketPath: locations.socket, tokenFile: locations.tokenFile, workspace: env.KVALAH_WORKSPACE,
      client: role, fingerprint: 'synthetic-ownership-audit', timeoutMs: mode === 'reconnect' ? 250 : 12_000,
      createApp: async () => {
        if (role === 'replacement') {
          notify('startup_lock_acquired');
          await released;
        }
        return createApp();
      },
      serviceOptions: { maxActive: 1 },
    });
    connection = next.conn;
    connection.role = next.host ? 'host' : 'service';
    if (next.host) connection.closeHost = () => next.host.close();
    return connection;
  }
  const conn = await connect();
  const app = createServiceApp({ conn, connect, required, policy: {}, fallback: async () => {
    notify('fallback_created');
    return createApp();
  }, log: line => notify('adapter_transition', { transition: line.split(' (')[0] }) });
  notify('ready', { mode: app.mode });
  process.on('message', async command => {
    try {
      if (command === 'closed') {
        await waitFor(() => connection.closed, 'closed connection to departed host');
        notify('old_connection_closed');
      } else if (command === 'delegate') {
        mode = 'reconnect';
        await app.engine.delegate({ kind: 'summarize', instruction: role + ' fixture', context: 'Synthetic workspace' });
        notify('completed', { mode: app.mode });
      } else if (command === 'stop') {
        await app.close();
        process.disconnect();
      }
    } catch (error) {
      notify('rejected', { code: error.name });
    }
  });
}

async function scenario(required) {
  const work = await fs.mkdtemp(path.join(os.tmpdir(), 'kv-offload-audit-'));
  const workspace = path.join(work, 'workspace');
  await fs.mkdir(workspace);
  const entries = [];
  const events = [];
  const children = [];
  let active = 0, peak = 0;
  const start = performance.now();
  const trace = (process, event, extra = {}) => events.push({ process, event, at_ms: performance.now() - start, ...extra });
  const provider = http.createServer((req, res) => {
    req.resume();
    req.on('end', () => {
      if (req.url !== '/api/chat') {
        res.writeHead(200, { 'content-type': 'application/json' });
        return res.end(JSON.stringify({ models: [{ name: 'm', model: 'm' }], model_info: { 'x.context_length': 32768 } }));
      }
      let done = false;
      const request = entries.length + 1;
      active++;
      peak = Math.max(peak, active);
      trace('loopback-model', 'started', { request, active });
      const finish = status => {
        if (done) return;
        done = true;
        active--;
        trace('loopback-model', status, { request, active });
      };
      res.on('close', () => finish('connection_closed'));
      res.writeHead(200, { 'Content-Type': 'application/x-ndjson' });
      res.write(JSON.stringify({ message: { content: '{"summary":"ok","findings":[],"uncertainty":""}' } }) + '\n');
      entries.push({ release() {
        finish('ended');
        res.end(JSON.stringify({ done: true, done_reason: 'stop', eval_count: 1, prompt_eval_count: 8 }) + '\n');
      } });
    });
  });
  provider.listen(0, '127.0.0.1');
  await once(provider, 'listening');
  const env = {
    ...process.env, KVALAH_MODEL: 'm', KVALAH_LOCAL_URL: `http://127.0.0.1:${provider.address().port}`,
    KVALAH_DATA_DIR: work, KVALAH_WORKSPACE: workspace, KVALAH_CACHE: 'off', KVALAH_MAX_PARALLEL: '1',
    KVALAH_PROVIDER: 'ollama', KVALAH_LAN: '0', KVALAH_DASHBOARD: '0',
  };
  delete env.KVALAH_SERVICE_SOCKET;
  delete env.KVALAH_SERVICE_TOKEN_FILE;
  delete env.KVALAH_PEERS;
  function processFor(role) {
    const proc = fork(fileURLToPath(import.meta.url), ['--child', role, String(required)], { env, windowsHide: true, silent: true });
    const messages = [];
    proc.stdout.resume(); proc.stderr.resume();
    proc.on('message', message => {
      messages.push(message);
      const { event, ...extra } = message;
      trace(role, event, { ...extra, pid: proc.pid });
    });
    const exited = once(proc, 'exit');
    children.push({ proc, exited });
    return { proc, exited, send: command => proc.send(command), take: event => waitFor(() => {
      const index = messages.findIndex(message => message.event === event);
      return index >= 0 ? messages.splice(index, 1)[0] : null;
    }, role + ' ' + event) };
  }
  try {
    const original = processFor('original');
    assert.equal((await original.take('ready')).mode, 'host');
    const survivor = processFor('survivor');
    assert.equal((await survivor.take('ready')).mode, 'service');
    assert.ok(original.proc.kill('SIGKILL'));
    await original.exited;
    trace('original', 'process_exit_confirmed');
    survivor.send('closed');
    await survivor.take('old_connection_closed');
    const replacement = processFor('replacement');
    await replacement.take('startup_lock_acquired');
    survivor.send('delegate');
    if (required) {
      assert.equal((await survivor.take('rejected')).code, 'ServiceUnavailableError');
      assert.equal(entries.length, 0);
    } else {
      await survivor.take('fallback_created');
      await waitFor(() => entries.length === 1, 'fallback entering the shared provider');
    }
    replacement.send('release');
    assert.equal((await replacement.take('ready')).mode, 'host');
    replacement.send('delegate');
    await waitFor(() => entries.length === (required ? 1 : 2), 'host entering the shared provider');
    assert.equal(peak, required ? 1 : 2);
    for (const entry of entries) entry.release();
    assert.equal((await replacement.take('completed')).mode, 'host');
    if (!required) assert.equal((await survivor.take('completed')).mode, 'local-fallback');
    survivor.send('stop'); replacement.send('stop');
    await Promise.all([survivor.exited, replacement.exited]);
    return { required, peak, model_requests: entries.length, events };
  } finally {
    for (const { proc } of children) if (proc.exitCode === null && proc.signalCode === null) proc.kill();
    await Promise.allSettled(children.map(({ exited }) => exited));
    provider.closeAllConnections();
    await new Promise(resolve => provider.close(resolve));
    await fs.rm(work, { recursive: true, force: true, maxRetries: 4 });
  }
}

if (process.argv[2] === '--child') {
  await child(process.argv[3], process.argv[4] === 'true');
} else {
  assert.ok(process.argv[2], 'Supply a local evidence path');
  const fallback = await scenario(false);
  const required = await scenario(true);
  await fs.writeFile(process.argv[2], JSON.stringify({ status: 'REPRODUCED_CONTROLLED_INTERLEAVING',
    platform: process.platform, arch: process.arch, fallback, required,
    scope: 'Actual service adapter and separate Node processes, disposable lock/socket and synthetic loopback model',
    original_flaky_run_root_cause: 'UNCONFIRMED', production_fix: 'DEFERRED_TO_RUST08' }, null, 2) + '\n');
  console.log('PASS deterministic ownership audit: shared model peak 2 with fallback, 1 with service required');
}
