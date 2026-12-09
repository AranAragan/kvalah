import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { Readable } from 'node:stream';
import { setTimeout as delay } from 'node:timers/promises';

const [exe, assets, output] = process.argv.slice(2).map(item => path.resolve(item));
const iterations = Number(process.env.KVALAH_PUBLICATION_ITERATIONS ?? 24);
assert.ok(Number.isInteger(iterations) && iterations > 1 && iterations <= 128);
const scratch = await fs.mkdtemp(path.join(os.tmpdir(), 'kvalah-history-publication-'));
const profile = path.join(scratch, 'profile');
const digest = data => createHash('sha256').update(data).digest('hex');
const report = { revision: process.env.KVALAH_CANDIDATE_SHA ?? null, platform: process.platform,
  service_sha256: digest(await fs.readFile(exe)), scope: 'isolated Native HTTP, synthetic provider',
  iterations, cases: [], diagnostics: [], status: 'FAIL' };
const model = 'publication-fixture:latest';
const input = 'Сохранить ответ α';
const answer = 'Подтверждённый ответ — файл № 1.';
let child, childExit, headers, origin, session, providerCalls = 0, current;

const provider = http.createServer(async (req, res) => {
  for await (const _ of req) {}
  if (req.url === '/api/tags') return res.end(JSON.stringify({ models: [{ name: model }] }));
  if (req.url === '/api/show') return res.end(JSON.stringify({ capabilities: ['completion'] }));
  if (req.url !== '/api/chat') return res.end('{}');
  providerCalls++;
  res.writeHead(200, { 'Content-Type': 'application/x-ndjson' });
  res.write(JSON.stringify({ message: { role: 'assistant', content: answer } }) + '\n');
  res.end('{"done":true,"done_reason":"stop","eval_count":11}\n');
});

function within(task, milliseconds, label) {
  return Promise.race([
    task,
    delay(milliseconds, undefined, { ref: false }).then(() => { throw new Error(label); }),
  ]);
}

async function start() {
  child = spawn(exe, ['--local-workspace', profile], {
    env: { ...process.env, KVALAH_DESKTOP_PUBLIC: assets, KVALAH_STORAGE_DIAGNOSTICS: '1' },
    stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true,
  });
  childExit = once(child, 'exit');
  const stderr = createInterface({ input: child.stderr });
  stderr.on('line', line => {
    try {
      const row = JSON.parse(line);
      if (row.event?.startsWith('storage_') && report.diagnostics.length < 1024) {
        report.diagnostics.push({ iteration: current?.index, ...row });
      }
    } catch { /* Only structured storage diagnostics enter the report. */ }
  });
  const reader = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const startup = await within(Promise.race([reader.next(), childExit.then(() => ({ done: true }))]),
    15000, 'Native HTTP startup deadline');
  assert.equal(startup.done, false);
  const ready = JSON.parse(startup.value);
  origin = ready.origin;
  assert.equal(new URL(origin).hostname, '127.0.0.1');
  headers = { 'X-Local-Token': ready.token, Origin: origin, 'Content-Type': 'application/json' };
  session = await json('/api/workspace/session');
  assert.equal(session.mode, 'local_chat');
  for (let i = 0; i < 100; i++) {
    if ((await json('/api/chats/catalog')).history.state === 'ready') return;
    await delay(50);
  }
  assert.fail('Catalogue never became ready');
}

async function stop() {
  if (!child) return;
  const stopped = child;
  try {
    stopped.stdin.end();
    assert.equal((await within(childExit, 20000, 'Native HTTP exit deadline'))[0], 0);
  } finally {
    if (stopped.exitCode === null && stopped.signalCode === null) {
      stopped.kill();
      await within(childExit, 5000, 'Owned test process did not exit');
    }
    child = undefined;
  }
}

async function request(route, data) {
  const started = performance.now();
  const response = await fetch(origin + route, {
    headers, method: data === undefined ? 'GET' : 'POST',
    body: data === undefined ? undefined : JSON.stringify(data), signal: AbortSignal.timeout(12000),
  });
  if (current && data !== undefined) current.mutations.push({
    route, status: response.status, headers_ms: performance.now() - started,
  });
  return response;
}
async function json(route, data, status = 200) {
  const reply = await request(route, data);
  const body = await reply.json();
  assert.equal(reply.status, status, route + ' ' + (body.code ?? ''));
  return body;
}

async function generate(id, revision, index) {
  const reply = await request('/api/chat', { chatId: id, expectedRevision: revision, epoch: session.epoch,
    requestId: 'publish-' + index, text: input, model, agent: false });
  if (reply.status !== 200) assert.fail('/api/chat ' + (await reply.json()).code + ' ' + reply.status);
  let terminal;
  for await (const line of createInterface({ input: Readable.fromWeb(reply.body) })) {
    const event = JSON.parse(line);
    if (event.persistence) terminal = event;
  }
  assert.equal(terminal?.type, 'done', terminal?.code);
  assert.equal(terminal.persistence.pending, false);
  return terminal.persistence.revision;
}

try {
  provider.listen(0, '127.0.0.1');
  await once(provider, 'listening');
  await start();
  await json('/api/settings', { ...(await json('/api/state')).settings, provider: 'ollama',
    model, ollamaUrl: 'http://127.0.0.1:' + provider.address().port });
  for (let index = 0; index < iterations; index++) {
    current = { index, concurrent_reader: index % 2 !== 0, mutations: [], reader_samples: 0 };
    report.cases.push(current);
    const { id } = await json('/api/chats', {});
    const route = '/api/chats/get?id=' + id;
    const file = path.join(profile, 'rust-storage', 'chats', id + '.json');
    const before = await json(route);
    let reading = current.concurrent_reader;
    const reader = (async () => {
      while (reading) {
        try {
          const handle = await fs.open(file, 'r');
          try {
            const row = JSON.parse(await handle.readFile('utf8'));
            assert.equal(row.id, id);
            current.reader_samples++;
            await delay(1);
          } finally {
            await handle.close();
          }
        } catch (error) {
          if (error.code !== 'ENOENT') return error;
        }
      }
    })();
    try {
      const revision = await generate(id, before._history.revision, index);
      await json('/api/workspace/save', { chatId: id, expectedRevision: revision });
      await json('/api/rename', { id, expectedRevision: revision, title: 'Проверка ' + index });
      const renamed = await json(route);
      assert.equal(renamed.title, 'Проверка ' + index);
      assert.equal(renamed.messages.at(-1).content, answer);
      await json('/api/chats/delete', { id, expectedRevision: renamed._history.revision });
      await json(route, undefined, 404);
      await json('/api/chats/restore', { id });
      const restored = await json(route);
      assert.deepEqual(restored.messages, renamed.messages);
      reading = false;
      assert.equal(await reader, undefined);
      await stop();
      await start();
      assert.deepEqual(await json(route), restored);
      current.revision_after_reopen = restored._history.revision;
      current.status = 'PASS';
    } finally {
      reading = false;
      await reader;
    }
  }
  assert.equal(providerCalls, iterations);
  report.status = 'PASS';
} catch (error) {
  report.error = error.message;
  throw error;
} finally {
  report.provider_calls = providerCalls;
  try {
    await stop();
  } finally {
    provider.closeAllConnections();
    if (provider.listening) await new Promise(resolve => provider.close(resolve));
    await fs.writeFile(output, JSON.stringify(report, null, 2) + '\n');
    if (report.status === 'PASS') await fs.rm(scratch, { recursive: true });
  }
}
