import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, readFile, stat, writeFile } from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { Readable } from 'node:stream';

const [exe, staticRoot, output, phase = 'candidate'] = process.argv.slice(2);
const scratch = await mkdtemp(path.join(os.tmpdir(), 'kvalah-tool-envelope-'));
const profile = path.join(scratch, 'profile');
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const report = { revision: process.env.KVALAH_CANDIDATE_SHA, binary_sha256: sha(await readFile(exe)),
  phase, platform: process.platform, kind: 'Native HTTP on isolated profiles', cases: [] };
const fixtures = [
  { name: '17-ascii-calls', count: 17, content: 'x'.repeat(500000) },
  { name: '6-escaped-calls', count: 6, content: '\u0001'.repeat(250000) },
  { name: 'near-active-input-cap', count: 17, content: 'x'.repeat(360000), prior: (8 << 20) - 32000 },
];
let fixture, server, child, exit, origin, headers, session;
let calls = 0, frames = 0, maximumFrame = 0;
const put = async (res, event) => {
  const data = JSON.stringify(event) + '\n';
  frames++;
  maximumFrame = Math.max(maximumFrame, Buffer.byteLength(data));
  assert.ok(Buffer.byteLength(data) < 2 << 20);
  if (!res.write(data)) await once(res, 'drain');
};

async function open() {
  child = spawn(path.resolve(exe), ['--local-workspace', profile], {
    env: { ...process.env, KVALAH_DESKTOP_PUBLIC: path.resolve(staticRoot) },
    stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true,
  });
  exit = once(child, 'exit');
  child.stderr.resume();
  const line = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const { value } = await line.next();
  assert.ok(value, 'backend startup');
  const ready = JSON.parse(value);
  origin = ready.origin;
  headers = { 'X-Local-Token': ready.token, Origin: origin, 'Content-Type': 'application/json' };
  session = await api('/api/workspace/session');
  const deadline = Date.now() + 15000;
  while (Date.now() < deadline) {
    if (['ready', 'partial'].includes((await api('/api/chats/catalog')).history.state)) return;
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  assert.fail('history catalogue did not open');
}

async function close() {
  if (!child) return;
  child.stdin.end();
  assert.equal((await exit)[0], 0);
  child = undefined;
}

async function request(route, data) {
  return fetch(origin + route, { headers, method: data === undefined ? 'GET' : 'POST',
    body: data === undefined ? undefined : JSON.stringify(data), signal: AbortSignal.timeout(60000) });
}

async function api(route, data) {
  const response = await request(route, data);
  const body = await response.json();
  assert.equal(response.status, 200, route + ' ' + JSON.stringify(body).slice(0, 360));
  return body;
}

try {
  server = http.createServer(async (req, res) => {
    try {
      if (req.method === 'POST') for await (const _ of req) {}
      if (req.url === '/api/tags') return res.end('{"models":[{"name":"v7-fixture:latest"}]}');
      if (req.url === '/api/show') return res.end('{"capabilities":["completion","tools"]}');
      if (req.url !== '/api/chat') return res.end('{}');
      calls++;
      res.writeHead(200, { 'Content-Type': 'application/x-ndjson' });
      if (calls === 1) {
        await put(res, { message: { role: 'assistant', content: 'Частичный ответ V7.' } });
        for (let i = 0; i < fixture.count; i++) {
          await put(res, { message: { role: 'assistant', tool_calls: [{
            id: 'tool-' + i, function: { name: 'write_file',
              arguments: { path: 'fixture-' + i + '.txt', content: fixture.content } }
          }] } });
        }
      } else {
        await put(res, { message: { role: 'assistant', content: 'Готово.' } });
      }
      res.end('{"done":true,"done_reason":"stop","eval_count":11}\n');
    } catch (error) {
      res.destroy(error);
    }
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  await open();
  const settings = (await api('/api/state')).settings;
  await api('/api/settings', { ...settings, provider: 'ollama', approvalMode: 'ask',
    toolMode: 'native', maxSteps: 1, context: 16384, model: 'v7-fixture:latest',
    ollamaUrl: 'http://127.0.0.1:' + server.address().port });
  for (const spec of fixtures) {
    fixture = spec;
    calls = frames = maximumFrame = 0;
    const { id } = await api('/api/chats', {});
    const file = path.join(profile, 'rust-storage', 'chats', id + '.json');
    if (spec.prior) {
      await close();
      const record = JSON.parse(await readFile(file));
      record.messages.push({ id: 'prior', role: 'assistant', content: 'p'.repeat(spec.prior) });
      await writeFile(file, JSON.stringify(record));
      await open();
    }
    const response = await request('/api/chat', { chatId: id, requestId: spec.name, epoch: session.epoch,
      text: 'Тест истории инструментов', agent: true, model: 'v7-fixture:latest' });
    assert.equal(response.status, 200, response.ok ? '' : await response.text());
    const lines = createInterface({ input: Readable.fromWeb(response.body) });
    let terminal, approvals = 0, persistedToolRows = 0;
    for await (const line of lines) {
      const event = JSON.parse(line);
      if (event.type === 'approval') {
        approvals++;
        await api('/api/approve', { id: event.id, runId: event.runId, allowed: false });
      }
      if (event.type === 'tool_result') persistedToolRows++;
      if (event.persistence) terminal = event;
    }
    const get = await request('/api/chats/get?id=' + id);
    const exported = await request('/api/export?id=' + id);
    const diskBytes = (await stat(file)).size;
    const entry = { name: spec.name, provider_calls: calls, tool_frames: frames - 1,
      maximum_frame_bytes: maximumFrame, approvals, persistedToolRows, bytes: diskBytes,
      terminal, get_status: get.status, export_status: exported.status };
    report.cases.push(entry);
    if (phase === 'candidate') {
      assert.equal(terminal.code, 'HISTORY_OUTPUT_LIMIT');
      assert.equal(terminal.persistence.pending, false);
      assert.equal(approvals, 0);
      assert.equal(calls, 1);
      assert.equal(get.status, 200);
      assert.equal(exported.status, 200);
      assert.ok(diskBytes < 16 << 20);
      const readable = await get.json();
      assert.deepEqual(readable, await exported.json());
      await close();
      await open();
      assert.deepEqual(await api('/api/chats/get?id=' + id), readable);
      entry.reopen_equal = true;
    } else {
      await get.body?.cancel();
      await exported.body?.cancel();
    }
  }
  report.status = phase === 'baseline' ? 'RECORDED' : 'PASS';
} catch (error) {
  report.status = 'FAIL';
  report.error = error.message;
  throw error;
} finally {
  try { await close(); } finally {
    if (server) {
      server.closeAllConnections();
      await new Promise(resolve => server.close(resolve));
    }
    await writeFile(output, JSON.stringify(report, null, 2) + '\n');
  }
}
