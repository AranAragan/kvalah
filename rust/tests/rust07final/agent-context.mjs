import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { estimate, predictTokens } from '../../../agent-state.mjs';
import { mockModel, startApp, tempDir } from '../../../test/helpers.mjs';
import { createFixtureHost, startNative } from '../rust07completion/http-client.mjs';

const [binary, output] = process.argv.slice(2);
assert.ok(binary && output);
const root = await tempDir('kvalah-context-');
const context = 16384;
const chat = 'context-fixture';
const latest = 'Последний запрос сохраняется целиком.';
const articles = ['Данные A.', 'Синтетический контекст B.'];
const hash = content => createHash('sha256').update(content).digest('hex');
const rows = [];
function checkGroups(messages) {
  let seen = 0;
  for (let i = 0; i < messages.length; i++) {
    const item = messages[i];
    assert.notEqual(item.role, 'tool', 'orphaned tool response');
    if (!item.tool_calls?.length) continue;
    const calls = item.tool_calls.map(call => call.id);
    const results = messages.slice(i + 1, i + 1 + calls.length);
    assert.ok(results.every(message => message.role === 'tool'));
    assert.deepEqual(results.map(message => message.tool_call_id), calls);
    i += calls.length;
    seen += calls.length;
  }
  return seen;
}

try {
  for (const owner of ['node', 'rust']) {
    const profile = path.join(root, owner);
    const data = path.join(profile, 'data');
    const workspace = path.join(profile, 'workspace');
    await fs.mkdir(data, { recursive: true });
    await fs.mkdir(workspace);
    const files = ['a.txt', 'b.txt'].map(file => path.join(workspace, file));
    await Promise.all(files.map((file, i) => fs.writeFile(file, articles[i])));
    const messages = Array.from({ length: 18 }, (_, i) => ({ id: `old-${i}`, role: i % 2 ? 'assistant' : 'user',
      content: `Ранняя запись ${i}. ${'Старые сведения. '.repeat(405)}`, time: i + 10 }));
    messages.push({ id: 'recent', role: 'user', content: 'Недавнее согласованное действие.', time: 100 },
      { id: 'group', role: 'assistant', content: '', time: 101, tool_calls: [
        { id: 'stable-read', type: 'function', function: { name: 'read_file', arguments: '{"path":"a.txt"}' } },
      ] },
      { id: 'result', role: 'tool', tool_name: 'read_file', tool_call_id: 'stable-read', content: '{"text":"Исторический результат"}', time: 102 });
    await fs.writeFile(path.join(data, 'chats.json'), JSON.stringify([{ id: chat, title: 'Context fixture', messages, uploads: [], updated: 103 }]));
    const provider = await mockModel((_url, _payload, index) => index === 0 ? { tool_calls: files.map(file => ({ function: {
      name: 'read_file', arguments: { path: path.basename(file) },
    } })) } : { content: 'Контекст обработан.' });
    const env = { KVALAH_LANG: 'ru', KVALAH_COMPUTE_LINK: '0', OLLAMA_URL: provider.url,
      KVALAH_LAB_AUTHORITY_DIR: await createFixtureHost(profile) };
    const app = owner === 'rust' ? await startNative(binary, { data, env })
      : await startApp({ data, workspace, modelUrl: provider.url, env: { ...env, KVALAH_DESKTOP_BACKEND: 'node' } });
    try {
      const configure = value => app.api('/api/settings', { workspace, context: value,
        provider: 'openai', model: 'mock-openai', baseUrl: provider.url + '/v1', toolMode: 'native' });
      assert.equal((await configure(4096)).status, 200);
      if (owner === 'rust') {
        const deadline = performance.now() + 4000;
        for (;;) {
          const remaining = Math.ceil(deadline - performance.now());
          assert.ok(remaining > 0, 'Native history catalogue did not finish importing the fixture');
          const result = await app.api('/api/chats/catalog', undefined, { timeout: remaining });
          assert.equal(result.status, 200, result.body.code);
          const state = result.body.history.state;
          if (state === 'ready') break;
          assert.equal(state, 'building', JSON.stringify(result.body.history));
          await delay(Math.min(40, remaining));
        }
      }
      const project = await app.api('/api/project/open', { chatId: chat, path: workspace });
      assert.equal(project.status, 200, `${owner}: ${project.body.code ?? 'project open'}`);
      const request = { chatId: chat, agent: true, text: latest, model: 'mock-openai' };
      const overflow = await app.api('/api/chat', request);
      assert.equal(overflow.status, 400);
      const modelRequests = () => provider.requests.filter(row => row.url === '/v1/chat/completions').map(row => row.body);
      assert.equal(modelRequests().length, 0);
      assert.equal((await configure(context)).status, 200);
      const reply = await app.turn(request);
      assert.equal(reply.at(-1).type, 'done', JSON.stringify(reply.at(-1)));
      assert.equal(reply.filter(event => event.type === 'tool_result').length, 2);
      const sent = modelRequests();
      assert.equal(sent.length, 2);
      assert.ok(sent[0].messages.some(message => message.content?.includes?.('Сводка более ранней части разговора')));
      assert.ok(sent[0].messages.some(message => message.content?.includes?.(latest)));
      assert.ok(sent[0].messages.length < messages.length);
      assert.ok(!sent[0].messages.some(message => message.content === messages[0].content));
      const counts = sent.map(body => {
        assert.equal(body.messages[0].role, 'system');
        assert.equal(body.max_tokens, predictTokens(context));
        const estimated = estimate(body.messages) + estimate(body.tools ?? []) + body.max_tokens + 512;
        assert.ok(estimated <= context * 1.02, `${owner} estimated ${estimated}`);
        return { estimated, groups: checkGroups(body.messages), messages: body.messages.length };
      });
      assert.ok(counts[0].groups >= 1 && counts[1].groups >= 2);
      const persisted = (await app.api('/api/chats/get?id=' + chat)).body.messages;
      assert.equal(persisted[0].content, messages[0].content);
      assert.equal(persisted.filter(message => message.role === 'user' && message.content === latest).length, 1);
      assert.deepEqual(await Promise.all(files.map(async file => hash(await fs.readFile(file)))), articles.map(hash));
      rows.push({ owner, overflow_refused_before_provider: true, old_history_persisted: true, current_user_persisted_once: true,
        message_counts: counts, underlying_provider_calls: sent.length, read_only_files: articles.map(hash) });
    } finally {
      await app.stop();
      await provider.close();
    }
  }
  await fs.writeFile(output, JSON.stringify({ status: 'PASS', platform: process.platform, binary_sha256: hash(await fs.readFile(binary)),
    context, history: 'synthetic Russian and legacy tool groups', rows }, null, 2) + '\n');
  console.log('PASS Node and Rust context boundary, compaction, ordered provider tool groups and durable history');
} finally {
  await fs.rm(root, { recursive: true, force: true, maxRetries: 4 });
}
