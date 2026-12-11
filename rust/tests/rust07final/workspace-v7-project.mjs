import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { mkdir, mkdtemp, readFile, realpath, rename, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { Readable } from 'node:stream';

const [exe, assets, output] = process.argv.slice(2).map(value => resolve(value));
// Test a directory selected by its physical path, including on macOS
// where the temporary directory may be named through a system symlink.
const scratch = await realpath(await mkdtemp(join(tmpdir(), 'kvalah-v7-project-')));
const folder = join(scratch, 'project');
const profile = join(scratch, 'profile');
const content = 'Проверяемый ответ · test\n';
const report = {
  source: process.env.KVALAH_CANDIDATE_SHA,
  status: 'FAIL',
  backend_sha256: createHash('sha256').update(await readFile(exe)).digest('hex'),
  checks: {},
};
let child, closed, origin, headers, session, phase = 0, requested = [], steps = [];
const provider = createServer(async (req, res) => {
  const chunks = [];
  for await (const chunk of req) chunks.push(chunk);
  if (req.url === '/api/tags') return res.end('{"models":[{"name":"v7-project:latest"}]}');
  if (req.url === '/api/show') return res.end('{"capabilities":["completion","tools"]}');
  if (req.url !== '/api/chat') return res.end('{}');
  requested.push(JSON.parse(Buffer.concat(chunks)));
  const step = steps[phase++];
  const message = step ? { role: 'assistant', tool_calls: [{ id: 'fixture-' + phase,
    function: { name: step[0], arguments: step[1] } }] } : { role:'assistant', content:'Готово.' };
  res.writeHead(200, { 'Content-Type': 'application/x-ndjson' });
  res.write(JSON.stringify({ message }) + '\n');
  res.end('{"done":true,"done_reason":"stop","eval_count":11}\n');
});

async function open() {
  child = spawn(exe, ['--local-workspace', profile], {
    env: { ...process.env, KVALAH_DESKTOP_PUBLIC: assets },
    stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true,
  });
  closed = once(child, 'close');
  child.stderr.resume();
  const lines = createInterface({ input: child.stdout });
  const [line] = await Promise.race([once(lines, 'line'), closed.then(() => { throw Error('Native startup failed'); })]);
  const ready = JSON.parse(line);
  origin = ready.origin;
  headers = { 'X-Local-Token': ready.token, Origin: origin, 'Content-Type': 'application/json' };
  session = await api('/api/workspace/session');
  for (let attempt = 0; attempt < 100; attempt++) {
    if ((await api('/api/chats/catalog')).history.state === 'ready') return;
    await new Promise(resolve => setTimeout(resolve, 40));
  }
  assert.fail('history startup deadline');
}

async function close() {
  if (!child) return;
  child.stdin.end();
  const timeout = setTimeout(() => child?.kill(), 8000);
  try { assert.equal((await closed)[0], 0); }
  finally { clearTimeout(timeout); child = undefined; }
}

function send(route, body) {
  return fetch(origin + route, { headers, method: body === undefined ? 'GET' : 'POST',
    body: body === undefined ? undefined : JSON.stringify(body), signal: AbortSignal.timeout(25000) });
}

async function api(route, body) {
  const response = await send(route, body);
  const value = await response.json();
  assert.equal(response.status, 200, route + ' ' + JSON.stringify(value).slice(0, 420));
  return value;
}

const read = id => api('/api/chats/get?id=' + id);

async function* turn(chat, requestId, text) {
  const response = await send('/api/chat', { chatId:chat, epoch:session.epoch, requestId,
    expectedRevision:(await read(chat))._history.revision, text, agent:true, model:'v7-project:latest' });
  assert.equal(response.status, 200, response.ok ? '' : await response.text());
  for await (const line of createInterface({ input: Readable.fromWeb(response.body) })) yield JSON.parse(line);
}

try {
  await mkdir(folder);
  await writeFile(join(folder, 'AGENTS.md'), 'Read this test rule before making a change. Marker ΩV7.\n');
  provider.listen(0, '127.0.0.1');
  await once(provider, 'listening');
  await open();
  const settings = (await api('/api/state')).settings;
  await api('/api/settings', { ...settings, provider:'ollama', toolMode:'native', approvalMode:'ask',
    maxSteps:8, model:'v7-project:latest', ollamaUrl: 'http://127.0.0.1:' + provider.address().port });
  const { id: chat } = await api('/api/chats', {});
  const { id: other } = await api('/api/chats', {});
  const attach = { epoch:session.epoch, chatId:chat, expectedRevision:(await read(chat))._history.revision, path:folder };
  assert.equal((await send('/api/project/open', attach)).status, 409);
  const authorized = await api('/api/project/open', { ...attach, selectedFolder:true });
  assert.ok(authorized.project.folderGrant);
  report.checks.explicit_authority = true;

  const plan = ['update_plan', { steps: [{ title: 'Подготовить тестовый файл', status: 'in_progress' }] }];
  steps = [['inspect_project', { path:'.' }], plan, ['write_file', { path:'accepted.txt', content }]];
  let terminal;
  for await (const event of turn(chat, 'external', 'Прочитай правила проекта и сохрани файл.')) {
    if (event.persistence) terminal = event;
  }
  assert.ok(requested.some(request => JSON.stringify(request).includes('ΩV7')));
  assert.equal(terminal.persistence.pending, false);
  assert.equal(await readFile(join(folder, 'accepted.txt'), 'utf8'), content);
  const persisted = await read(chat);
  const change = persisted.workflow.changes.find(item => item.path.endsWith('accepted.txt'));
  assert.ok(change.diff.includes('Проверяемый ответ'));
  await close();
  await open();
  assert.deepEqual((await read(chat)).workflow, persisted.workflow);
  await api('/api/project/undo', { chatId:chat, changeId:change.id, expectedRevision:(await read(chat))._history.revision });
  await assert.rejects(readFile(join(folder, 'accepted.txt')), { code:'ENOENT' });
  report.checks.rules_diff_reopen_undo = true;

  await rename(folder, join(scratch, 'moved'));
  await mkdir(folder);
  const callsBefore = requested.length;
  let denied;
  for await (const event of turn(chat, 'folder-replaced', 'Это другая папка.')) {
    if (event.type === 'error') denied = event;
  }
  assert.equal(denied?.code, 'PROJECT_FOLDER_AUTHORITY');
  assert.equal(requested.length, callsBefore);
  report.checks.replaced_root_rejected_before_provider = true;

  const { id: managed } = await api('/api/chats', {});
  const command = 'echo "v7-managed-project"';
  const approvals = [];
  const toolEvents = [];
  report.checks.approvals = approvals;
  report.checks.tool_results = toolEvents;
  for (const allowed of [false, true]) {
    phase = 0;
    steps = allowed ? [['run_shell', { command, cwd:'.' }]] : [plan, ['run_shell', { command, cwd:'.' }]];
    for await (const event of turn(managed, allowed ? 'allow-action' : 'deny-action', 'Проверь тестовую команду.')) {
      if (event.type === 'approval') {
        const owner = { epoch:event.epoch, chatId:event.chatId, runId:event.runId, id:event.id };
        assert.equal(owner.chatId, managed);
        assert.equal(event.name, 'run_shell');
        assert.equal(event.args.command, command);
        assert.ok(event.args.cwd.length);
        const wrong = await send('/api/approve', { ...owner, chatId:other, allowed:true });
        assert.ok(!wrong.ok);
        await api('/api/approve', { ...owner, allowed });
        assert.ok(!(await send('/api/approve', { ...owner, allowed })).ok);
        approvals.push({ command:event.args.command, allowed, wrong_owner_rejected:true, duplicate_rejected:true });
      }
      if (event.type === 'tool_result') toolEvents.push({
        error:event.result?.error, denied:event.result?.denied,
        observed_output:JSON.stringify(event.result).includes('v7-managed-project'),
      });
      if (event.persistence) terminal = event;
    }
    if (!allowed) {
      assert.equal(approvals.length, 1, JSON.stringify(toolEvents));
      assert.ok(toolEvents.some(event => event.denied === true));
      assert.ok(toolEvents.every(event => !event.observed_output));
    }
  }
  report.checks.provider_round_trips = requested.length;
  assert.deepEqual(approvals.map(item => item.allowed), [false, true]);
  assert.ok(terminal.persistence.pending === false);
  assert.ok(toolEvents.some(event => event.observed_output));
  report.status = 'PASS';
} catch (error) {
  report.failure = String(error.stack ?? error);
  throw error;
} finally {
  await close();
  provider.closeAllConnections();
  await new Promise(resolve => provider.close(resolve));
  await writeFile(output, JSON.stringify(report, null, 2) + '\n');
  await rm(scratch, { recursive: true });
}
