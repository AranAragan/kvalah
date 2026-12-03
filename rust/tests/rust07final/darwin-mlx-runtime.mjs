import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import { promisify } from 'node:util';
import { keys } from '../rust04/lab.mjs';
import { freeDiscoveryPort, startNative } from '../rust07completion/http-client.mjs';

const [binary, python, output] = process.argv.slice(2);
assert.ok(output && process.platform === 'darwin' && process.arch === 'arm64');
const run = promisify(execFile);
const pressure = async () => (await run('/usr/sbin/sysctl', ['-n', 'kern.memorystatus_vm_pressure_level'])).stdout.trim();
const root = await fs.mkdtemp(path.join(path.dirname(path.resolve(output)), 'mlx-runtime-'));
const data = path.join(root, 'data');
const evidence = { status: 'FAIL', runtime: null, preflight: {}, scope: 'Physical MLX runtime diagnostic with no model or dataset' };
let app;
try {
  evidence.pressure_before = await pressure();
  assert.equal(evidence.pressure_before, '1');
  await fs.mkdir(path.join(root, 'workspace'));
  await fs.mkdir(data);
  await fs.writeFile(path.join(data, 'compute-rust-fixture.json'), JSON.stringify({ format: 'kvalah-desktop-cpu-fixture/1', ...keys() }));
  app = await startNative(path.resolve(binary), { data, env: {
    KVALAH_NATIVE_COMPUTE_FIXTURE: '1', KVALAH_PEER_BIND: '127.0.0.1',
    KVALAH_DISCOVERY_PORT: String(await freeDiscoveryPort()), OLLAMA_URL: 'http://127.0.0.1:1',
  } });
  assert.equal((await app.api('/api/compute/v2/feature', { enabled: true })).status, 200);
  assert.equal((await app.api('/api/compute/v2/profile', { profile_id: 'ministral3b-ffa-r8-v1' })).status, 200);
  const runtime = await app.api('/api/compute/v2/runtime', { backend: 'mlx', python: path.resolve(python) }, { timeout: 30000 });
  evidence.runtime = { http: runtime.status, verification: runtime.body.runtime?.verification, code: runtime.body.code };
  assert.equal(runtime.status, 200, runtime.body.code);
  assert.equal(evidence.runtime.verification.backend, 'mlx');
  const fence = JSON.parse(await fs.readFile(path.join(data, 'resource-ownership.json'), 'utf8'));
  assert.equal(fence.owner, null);
  evidence.runtime_ownership = fence;
  const diagnostic = await run(python, ['-c', `
import importlib.metadata as metadata
import json
import resource
import time
import mlx.core as mx
mx.set_default_device(mx.gpu)
mx.reset_peak_memory()
x = mx.ones((64, 64), dtype=mx.float32)
start = time.perf_counter()
out = mx.sum(x @ x)
mx.eval(out)
value = out.item()
assert value == 262144.0
print(json.dumps({"mlx_version": metadata.version("mlx"), "device": str(mx.default_device()),
                  "result": value, "duration_ms": (time.perf_counter() - start) * 1000,
                  "mlx_peak_bytes": mx.get_peak_memory(),
                  "process_peak_rss_bytes": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss}))
`], { timeout: 15000, env: { ...process.env, PYTHONDONTWRITEBYTECODE: '1' } });
  evidence.diagnostic = JSON.parse(diagnostic.stdout);
  evidence.pressure_after = await pressure();
  assert.equal(evidence.pressure_after, '1');
  const lab = await app.api('/api/compute/v2/lab/start', { port: 0 });
  assert.equal(lab.status, 200, lab.body.error);
  const feature = await app.api('/api/compute/v2/fusion-feature', { enabled: true });
  evidence.fusion_enabled = { http: feature.status, code: feature.body.code, message: feature.body.error };
  if (feature.status === 200) {
    for (const prefix of ['/api/compute/v2', '/api/compute']) {
      const result = await app.api(prefix + '/fusion/memory-preflight', {});
      evidence.preflight[prefix] = { http: result.status, code: result.body.code, message: result.body.error };
      assert.equal(result.status, 422);
      assert.equal(result.body.code, 'RUNTIME_REQUIRED');
    }
  }
  evidence.status = 'PASS';
} catch (error) {
  evidence.error = error.message;
  throw error;
} finally {
  try { await app?.stop(); } finally {
    await fs.writeFile(output, JSON.stringify(evidence, null, 2) + '\n');
    await fs.rm(root, { recursive: true, force: true, maxRetries: 5 });
  }
}
