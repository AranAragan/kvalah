import test from 'node:test';
import assert from 'node:assert/strict';
import {channel} from 'node:diagnostics_channel';
import {once} from 'node:events';
import {mkdtemp, mkdir, rm} from 'node:fs/promises';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import {startApp} from './helpers.mjs';

async function isolated(t) {
  const root = await mkdtemp(path.join(os.tmpdir(), 'kvalah-startup-'));
  const data = path.join(root, 'data'), workspace = path.join(root, 'workspace');
  const children = new Set();
  // This channel observes this test process's direct child, never a PID lookup.
  const spawned = channel('child_process');
  const capture = ({process: child}) => children.add(child);
  spawned.subscribe(capture);
  t.after(async () => {
    spawned.unsubscribe(capture);
    for (const child of children) {
      if (child.pid && child.exitCode === null && child.signalCode === null) {
        const joined = once(child, 'close');
        child.kill('SIGKILL');
        await joined;
      }
    }
    await rm(root, {recursive:true, force:true, maxRetries:3});
  });
  await mkdir(data);
  await mkdir(workspace);
  return {data, workspace, children, modelUrl:'http://127.0.0.1:1'};
}

test('a startup deadline reaps the isolated server before rejection', {timeout:30000}, async t => {
  const fixture = await isolated(t);
  const busy = net.createServer();
  busy.listen(0, '127.0.0.1');
  await once(busy, 'listening');
  t.after(() => new Promise(resolve => busy.close(resolve)));
  // An explicit fixed-port conflict must still be reported and reaped.
  await assert.rejects(startApp({...fixture, env:{KVALAH_PORT:String(busy.address().port)}}),
    /server did not start/);
  assert.equal(fixture.children.size, 1);
  const [child] = fixture.children;
  assert.ok(child.exitCode !== null || child.signalCode !== null, 'startup left an owned child alive');
  assert.equal(child.connected, false);
  assert.equal(busy.listening, true);
});

test('the ready event and HTTP policy use the OS-assigned port', {timeout:10000}, async t => {
  const fixture = await isolated(t);
  const app = await startApp({...fixture, env:{KVALAH_PORT:'0'}});
  try {
    const address = new URL(app.origin);
    assert.equal(address.hostname, '127.0.0.1');
    assert.ok(Number(address.port) > 0);
    assert.equal((await app.api('/api/state')).status, 200);
    const denied = await app.api('/api/state', {}, {headers:{Origin:'http://127.0.0.1:0'}});
    assert.equal(denied.status, 403);
  } finally {
    await app.stop();
  }
});

test('shutdown joins the same exit on repeated calls and allows restart', {timeout:10000}, async t => {
  const fixture = await isolated(t);
  const app = await startApp(fixture);
  assert.equal((await app.api('/api/state')).status, 200);
  const first = app.stop();
  assert.equal(app.stop(), first);
  await first;
  await app.stop();
  const next = await startApp(fixture);
  assert.equal((await next.api('/api/state')).status, 200);
  await next.stop();
});
