import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { APP, mockModel, startApp, tempDir } from '../../../test/helpers.mjs';
import { startNative } from '../rust07completion/http-client.mjs';

const [file, output, stratum, countArg] = process.argv.slice(2);
const pairs = Number(countArg);
assert.ok(file && output && ['cold', 'warm'].includes(stratum) && Number.isSafeInteger(pairs) && pairs > 0);
const binary = await fs.realpath(file);
const root = await tempDir('kvalah-b09-');
const before = Buffer.from('\ufeffHello\r\nСтарая строка\r\n');
const after = Buffer.from('\ufeffHello\r\nНовая строка\r\n');
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const completeLines = log => log.slice(0, log.lastIndexOf('\n') + 1).split(/\r?\n/);
const requestEvents = log => completeLines(log).flatMap(line => {
  if (!line.startsWith('{"event":"b09_phases"')) return [];
  return [JSON.parse(line)];
});
const diagnostics = log => completeLines(log).flatMap(line => line.startsWith('{')
  && /"event":"b09_(git|rename_retry|storage)"/.test(line) ? [JSON.parse(line)] : []);
const called = (name, args) => ({ tool_calls: [{ function: { name, arguments: args } }] });
const replies = [
  called('inspect_project', { path: '.' }),
  called('search_code', { pattern: 'Hello' }),
  called('read_file', { path: 'article.txt' }),
  called('update_plan', { steps: [{ title: 'Edit and test a temporary file' }] }),
  called('edit_file', { path: 'article.txt', old_text: 'Старая строка', new_text: 'Новая строка' }),
  called('git_diff', { file: 'article.txt' }),
  called('git_commit', { message: 'Update lab description', files: ['article.txt'] }),
  { content: 'Готово.' },
];

async function open(mode, group) {
  const home = path.join(root, `${mode}-${group}`);
  const workspace = path.join(home, 'workspace');
  const data = path.join(home, 'data');
  await fs.mkdir(workspace, { recursive: true });
  await fs.mkdir(data);
  const provider = await mockModel((_url, _body, index) => replies[index % replies.length]);
  const env = {
    OLLAMA_URL: provider.url, KVALAH_LANG: 'ru', KVALAH_COMPUTE_LINK: '0',
    KVALAH_DESKTOP_BACKEND: 'node', KVALAH_B09_PROFILE: '1',
    KVALAH_PEER_BIND: '127.0.0.1', KVALAH_DISCOVERY_TARGET: '127.255.255.255',
    GIT_AUTHOR_NAME: 'B09', GIT_AUTHOR_EMAIL: 'fixture@example.invalid',
    GIT_COMMITTER_NAME: 'B09', GIT_COMMITTER_EMAIL: 'fixture@example.invalid',
  };
  const begin = performance.now();
  try {
    const app = mode === 'rust' ? await startNative(binary, { data, env, stderrLimit: 512_000 })
      : await startApp({ data, workspace, modelUrl: provider.url, env });
    return { mode, group, workspace, provider, app, startupMs: performance.now() - begin };
  } catch (error) {
    await provider.close();
    throw error;
  }
}

async function close(runtime) {
  try { await runtime.app.stop(); } finally { await runtime.provider.close(); }
}

async function request(app, mode, payload) {
  if (mode === 'rust') return app.request('/api/chat', payload);
  return fetch(app.origin + '/api/chat', {
    method: 'POST', headers: { 'Content-Type': 'application/json', Origin: app.origin, 'X-Local-Token': app.token },
    body: JSON.stringify(payload), signal: AbortSignal.timeout(20_000),
  });
}

async function capture(app, mode, payload) {
  const start = performance.now();
  const response = await request(app, mode, payload);
  const headers_ms = performance.now() - start;
  assert.equal(response.status, 200);
  assert.match(response.headers.get('content-type'), /ndjson/);
  if (mode === 'rust') assert.equal(response.headers.get('x-kvalah-backend'), 'rust');
  const metrics = { headers_ms, ttfb_ms: null, first_meaningful_event_ms: null, first_progress_ms: null,
    ttft_ms: null, completion_ms: null };
  const seen = [];
  const toolStarts = new Map(), tool_ms = [];
  const decoder = new TextDecoder('utf-8', { fatal: true });
  let pending = '';
  for await (const chunk of response.body) {
    const observed = performance.now() - start;
    if (chunk.length) metrics.ttfb_ms ??= observed;
    pending += decoder.decode(chunk, { stream: true });
    let separator;
    while ((separator = pending.indexOf('\n')) !== -1) {
      const row = JSON.parse(pending.slice(0, separator));
      pending = pending.slice(separator + 1);
      seen.push(row);
      if (row.type === 'tool') toolStarts.set(row.id,{name:row.name,observed});
      if (row.type === 'tool_result' && toolStarts.has(row.id)) {
        const tool=toolStarts.get(row.id);
        tool_ms.push({name:tool.name,elapsed:observed-tool.observed});
      }
      if (row.type === 'start') {
        assert.ok(row.runId && row.user?.id && row.model === payload.model);
        metrics.first_meaningful_event_ms ??= observed;
      }
      if (row.type === 'status') metrics.first_progress_ms ??= observed;
      if ((row.type === 'delta' || row.type === 'content') && row.text) metrics.ttft_ms ??= observed;
      if (row.type === 'approval') {
        assert.equal(row.name, 'git_commit');
        const result = await app.api('/api/approve', { id: row.id, runId: row.runId, allowed: true });
        assert.equal(result.status, 200);
      }
    }
  }
  assert.equal(pending + decoder.decode(), '');
  metrics.completion_ms = performance.now() - start;
  assert.equal(seen.at(-1).type, 'done', JSON.stringify(seen.at(-1)));
  assert.ok(metrics.first_meaningful_event_ms !== null && metrics.ttft_ms !== null);
  return { seen, metrics, tool_ms };
}

async function run(runtime, step) {
  const { mode, group, workspace, startupMs, app, provider } = runtime;
  const project = path.join(workspace, `project-${step}`);
  const article = path.join(project, 'article.txt');
  await fs.mkdir(project);
  await fs.writeFile(article, before);
  function git(...args) {
    return execFileSync('git', args, { cwd: project, encoding: 'utf8', windowsHide: true }).trim();
  }
  git('init', '-q');
  git('add', 'article.txt');
  git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', 'commit', '-qm', 'baseline');
  const room = await app.api('/api/chats', {});
  assert.equal(room.status, 200);
  assert.equal((await app.api('/api/project/open', { chatId: room.body.id, path: project })).status, 200);
  const previous = requestEvents(app.log()).length;
  const earlier = diagnostics(app.log()).length;
  const input = { chatId: room.body.id, text: 'Внеси запланированное изменение в файл.', agent: true, model: 'mock:latest' };
  const priorCalls = provider.requests.filter(row => row.url === '/api/chat').length;
  const { seen, metrics, tool_ms } = await capture(app, mode, input);
  const completionDiagnostics = diagnostics(app.log()).slice(earlier);
  assert.ok(seen.some(row => row.type === 'tool_result' && row.result.committed));
  const modified = await fs.readFile(article);
  assert.deepEqual(modified, after);
  assert.equal(git('rev-list', '--count', 'HEAD'), '2');
  const state = await app.api('/api/project?chatId=' + room.body.id);
  const undo = performance.now();
  const restored = await app.api('/api/project/undo', { chatId: room.body.id, changeId: state.body.workflow.changes.at(-1).id });
  const undo_ms = performance.now()-undo;
  assert.equal(restored.status, 200, `${mode} ${stratum} group ${group} step ${step}: ${JSON.stringify(restored.body)}`);
  const reverted = await fs.readFile(article);
  assert.deepEqual(reverted, before);
  let profiler;
  for (let i = 0; i < 100; i++) {
    const events = requestEvents(app.log());
    if (events.length > previous) { profiler = events.at(-1); break; }
    await sleep(10);
  }
  assert.ok(profiler && profiler.owner === mode, 'Missing phase profiler for ' + mode);
  return { mode, group, process_startup_ms: startupMs, metrics, intervals_us: profiler.intervals_us,
    tool_ms, undo_ms, completion_diagnostics:completionDiagnostics,
    undo_diagnostics:diagnostics(app.log()).slice(earlier+completionDiagnostics.length),
    provider_calls: provider.requests.filter(row => row.url === '/api/chat').length - priorCalls,
    calls: seen.filter(row => row.type === 'tool').map(row => row.name),
    approvals: seen.filter(row => row.type === 'approval').map(row => row.name),
    effects: [sha(before), sha(modified), sha(reverted)] };
}

const rows = [];
const batch = stratum === 'cold' ? 1 : 8;
try {
  for (let index = 0; index < pairs; index += batch) {
    const instances = new Map();
    try {
      if (stratum === 'warm') {
        for (const mode of ['node', 'rust']) {
          const instance = await open(mode, index);
          instances.set(mode, instance);
          await run(instance, 'warmup');
        }
      }
      for (let p = index; p < Math.min(index + batch, pairs); p++) {
        const modes = p % 2 === 0 ? ['node', 'rust'] : ['rust', 'node'];
        const row = { pair: p, order: modes };
        for (const mode of modes) {
          const instance = instances.get(mode) ?? await open(mode, p);
          try { row[mode] = await run(instance, p); }
          finally { if (!instances.has(mode)) await close(instance); }
        }
        for (const key of ['calls', 'provider_calls', 'approvals', 'effects']) assert.deepEqual(row.node[key], row.rust[key]);
        rows.push(row);
      }
    } finally {
      await Promise.all([...instances.values()].map(close));
    }
    if (rows.length % 10 === 0 || rows.length === pairs) console.log(`${stratum} ${rows.length}/${pairs} pairs`);
  }
  const revision = execFileSync('git', ['rev-parse', 'HEAD'], {cwd: APP, encoding:'utf8', windowsHide:true}).trim();
  await fs.writeFile(output, JSON.stringify({ revision, binary_sha256: sha(await fs.readFile(binary)),
    platform: process.platform, arch: process.arch, stratum, process_group_size: batch, rows }, null, 2) + '\n');
} catch (error) {
  await fs.writeFile(output + '.incomplete.json', JSON.stringify({ stratum, requested_pairs: pairs,
    completed_pairs: rows.length, error: error.message, rows }, null, 2) + '\n');
  throw error;
} finally {
  await fs.rm(root, { recursive: true, force: true, maxRetries: 4 });
}
