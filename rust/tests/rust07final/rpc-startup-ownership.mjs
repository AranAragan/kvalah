import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { freePort, tempDir } from '../../../test/helpers.mjs';
import { createFixtureHost, freeDiscoveryPort, startNative } from '../rust07completion/http-client.mjs';

const [binary, output] = process.argv.slice(2);
assert.ok(binary && output);
const report = { scope: 'disposable native HTTP process and deliberately silent RPC child', status: 'FAIL' };
if (process.platform === 'win32') {
  report.status = 'NOT_APPLICABLE';
  report.reason = 'The fault fixture needs an executable Unix shell file';
} else {
  const lab = await tempDir('kvalah-rpc-ownership-');
  const engines = path.join(lab, 'engine');
  const profile = path.join(lab, 'data');
  const marker = path.join(engines, 'pid');
  await fs.mkdir(engines);
  await fs.mkdir(path.join(lab, 'workspace'));
  await fs.writeFile(path.join(engines, 'ggml-rpc-server'),
    '#!/bin/sh\nprintf "%s\\n" "$$" > "$KVALAH_LAB_RPC_PID_FILE"\nexec /bin/sleep 60\n', { mode: 0o700 });
  const fence = () => fs.readFile(path.join(profile, 'resource-ownership.json'), 'utf8').then(JSON.parse);
  let desktop;
  try {
    desktop = await startNative(path.resolve(binary), { data: profile, env: {
      KVALAH_LAB_AUTHORITY_DIR: await createFixtureHost(lab),
      KVALAH_RUST07_CPU_ENGINE_DIR: engines, KVALAH_LAB_RPC_PID_FILE: marker,
      KVALAH_PEER_BIND: '127.0.0.1', KVALAH_DISCOVERY_PORT: String(await freeDiscoveryPort()),
      KVALAH_DISCOVERY_TARGET: '127.0.0.1', CUDA_VISIBLE_DEVICES: '-1',
    }});
    const request = desktop.request('/api/devices/share', { enabled: true, tasks: false, rpc: true, port: await freePort() });
    request.catch(() => {});
    const deadline = performance.now() + 4_000;
    let pid, active;
    while (performance.now() < deadline) {
      pid = Number(await fs.readFile(marker, 'utf8').catch(() => 0));
      active = await fence().catch(() => null);
      if (pid && active?.owner === 'distributed_inference') break;
      await sleep(10);
    }
    assert.ok(pid > 1);
    assert.equal(active?.owner, 'distributed_inference');
    process.kill(pid, 0);
    await desktop.stop(); desktop = null;
    await request.catch(() => {});
    const released = await fence();
    assert.equal(released.generation, active.generation);
    assert.equal(released.owner, null);
    assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' });
    Object.assign(report, { status: 'PASS', parent_pipe_closed_during_startup: true, process_reaped: true,
      generation: active.generation, owner_before: active.owner, owner_after: released.owner });
  } catch (error) {
    report.error = error.message;
    throw error;
  } finally {
    if (desktop) await desktop.stop();
    await fs.writeFile(output, JSON.stringify(report, null, 2) + '\n');
    await fs.rm(lab, { recursive: true, force: true, maxRetries: 5 });
  }
}
if (report.status === 'NOT_APPLICABLE') await fs.writeFile(output, JSON.stringify(report, null, 2) + '\n');
