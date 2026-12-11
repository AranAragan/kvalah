import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { acquireLocalOwnership } from '../../desktop/ownership.mjs';
import { keys } from '../rust04/lab.mjs';
import { freeDiscoveryPort, startNative } from '../rust07completion/http-client.mjs';

const [executable, interpreter, manifest, output] = process.argv.slice(2);
assert.ok(output && process.platform === 'darwin' && process.arch === 'arm64');
const binary = await fs.realpath(executable);
const asset = await fs.realpath(manifest);
const assetRoot = path.dirname(asset);
const independent = JSON.parse(await fs.readFile(path.join(assetRoot, 'verified-copy.json'), 'utf8'));
assert.ok(independent, 'Expected a verified independent laboratory asset copy');
const model = path.join(assetRoot, 'mlx');
const bf16 = path.join(assetRoot, 'bf16');
const digest = createHash('sha256').update(await fs.readFile(asset)).digest('hex');
const root = await fs.mkdtemp(path.join(path.dirname(path.resolve(output)), 'mlx-preflight-'));
const data = path.join(root, 'data');
const fence = async () => JSON.parse(await fs.readFile(path.join(data, 'resource-ownership.json'), 'utf8'));
const record = { status: 'FAIL', manifest_sha256: digest, hardware: 'Apple Silicon',
  scope: 'Rust Desktop Native MLX, real independent model copy, disposable expert and generated diagnostic rows' };
const recipe = { max_length: 256, rank: 8, alpha: 16, layers: [12, 13, 14, 15],
  training: { optimizer: 'adamw', lr: 0.001, local_steps: 4, grad_accum: 1, clip: 1 } };
let app;
let conflictingOwner;
try {
  await fs.mkdir(data);
  await fs.mkdir(path.join(root, 'workspace'));
  await fs.writeFile(path.join(data, 'compute-rust-fixture.json'), JSON.stringify({ format: 'kvalah-desktop-cpu-fixture/1', ...keys() }), { mode: 0o600 });
  app = await startNative(binary, { data, env: { KVALAH_NATIVE_COMPUTE_FIXTURE: '1', KVALAH_PEER_BIND: '127.0.0.1',
    KVALAH_DISCOVERY_PORT: String(await freeDiscoveryPort()), PYTHONDONTWRITEBYTECODE: '1', OLLAMA_URL: 'http://127.0.0.1:1' } });
  const call = (operation, request, timeout = 15000) => app.api('/api/compute/v2/' + operation, request, { timeout });
  const ok = async (operation, request, timeout) => {
    const result = await call(operation, request, timeout);
    assert.equal(result.status, 200, operation + ' ' + JSON.stringify(result.body));
    return result.body;
  };
  await ok('feature', { enabled: true });
  await ok('lab/start', { port: 0 });
  await ok('fusion-feature', { enabled: true });
  await ok('profile', { profile_id: 'ministral3b-ffa-r8-v1' });
  const settings = (await ok('state')).policy;
  // Local diagnostic profile. The power, memory reserve and disabled strict mode
  // stay as in the default profile. Game detection is unavailable on macOS.
  const policy = (await ok('policy', { revision: settings.revision, policy: {
    profile: 'custom', gpu_target_pct: 25, cpu_target_pct: 10, only_idle: false, pause_on_games: false,
  } })).policy;
  record.policy = policy;
  const runtime = (await ok('runtime', { backend: 'mlx', python: path.resolve(interpreter) }, 30000)).runtime;
  record.runtime = runtime.verification;
  const verified = (await ok('model', { model_dir: model, variant_id: 'mlx-4bit' }, 60000)).model;
  assert.equal(verified.architecture_ok, true);
  record.model = { files_digest: verified.files_digest, quantization: verified.quantization, bytes: verified.total_bytes };
  const importRequest = { manifest_file: asset, source_dir: bf16, output_dir: model, reviewed: true };
  const imported = await ok('lab/import-mlx-conversion', importRequest, 120000);
  assert.equal(imported.files_digest, verified.files_digest);
  assert.equal(imported.provenance, 'locally_attested');
  record.imported = imported;
  const sourceManifest = JSON.parse(await fs.readFile(asset, 'utf8'));
  record.invalid_manifests = {};
  for (const scenario of ['revision', 'source_checksum', 'output_checksum', 'quantization']) {
    const copy = structuredClone(sourceManifest);
    if (scenario === 'revision') copy.source_revision = '0'.repeat(40);
    if (scenario === 'source_checksum') copy.source_files.find(row => row.path.endsWith('.safetensors')).sha256 = '0'.repeat(64);
    if (scenario === 'output_checksum') copy.output_files.find(row => row.path.endsWith('.safetensors')).sha256 = '0'.repeat(64);
    if (scenario === 'quantization') copy.quantization.bits = 8;
    const invalid = path.join(root, `${scenario}.json`);
    await fs.writeFile(invalid, JSON.stringify(copy), { flag: 'wx', mode: 0o600 });
    const response = await call('lab/import-mlx-conversion', { ...importRequest, manifest_file: invalid }, 120000);
    assert.ok([409, 422].includes(response.status), JSON.stringify(response));
    record.invalid_manifests[scenario] = response;
  }
  const operation = 'fusion/memory-preflight';
  const invalid = await call(operation, { ...recipe, layers: [26] });
  assert.equal(invalid.body.code, 'INVALID_SCHEMA');
  const low = (await ok('policy', { revision: policy.revision, policy: { max_worker_mem_gib: 1 } })).policy;
  const fenced = await fence();
  record.insufficient = await call(operation, recipe);
  assert.equal(record.insufficient.body.code, 'BLOCKED_INSUFFICIENT_UNIFIED_MEMORY');
  assert.deepEqual(await fence(), fenced);
  await ok('policy', { revision: low.revision, policy: { max_worker_mem_gib: null } });
  conflictingOwner = await acquireLocalOwnership('distributed_inference', { env: {
    KVALAH_TEST_ROOT: root, KVALAH_DESKTOP_BACKEND: 'rust-lab', KVALAH_RUST_DESKTOP_BINARY: binary,
  } });
  record.conflict = await call(operation, recipe);
  assert.ok(record.conflict.body.code === 'CONFLICT', JSON.stringify(record.conflict));
  assert.equal((await fence()).owner, 'distributed_inference');
  assert.equal((await fence()).generation, conflictingOwner.generation);
  await conflictingOwner.release();
  conflictingOwner = null;

  const inFlight = call(operation, recipe, 195000);
  for (let i = 0; i < 180 && (await fence()).owner !== 'training'; i++) await delay(25);
  assert.equal((await fence()).owner, 'training');
  assert.equal((await ok(operation + '/cancel', {})).cancel_requested, true);
  record.cancelled = await inFlight;
  assert.equal(record.cancelled.body.code, 'STOPPED', JSON.stringify(record.cancelled));
  assert.equal((await fence()).owner, null);
  assert.deepEqual((await ok('diagnostics')).local_memory_profiles, []);

  record.measurement = await ok(operation, recipe, 195000);
  assert.equal(record.measurement.profile.runtime_fingerprint, runtime.verification.fingerprint);
  assert.equal(record.measurement.profile.model_files_digest, verified.files_digest);
  assert.equal(record.measurement.profile.context, recipe.max_length);
  assert.deepEqual(record.measurement.profile.expert.layers, recipe.layers);
  assert.equal(record.measurement.profile.expert.rank, recipe.rank);
  assert.deepEqual(record.measurement.profile.training, recipe.training);
  assert.deepEqual(record.measurement.samples.map(sample => sample.residency), ['cold', 'warm']);
  assert.ok(record.measurement.samples.every(sample => sample.mlx_peak_bytes > 0 && sample.pressure === 'normal'));
  assert.equal((await fence()).owner, null);
  assert.deepEqual((await ok('diagnostics')).local_memory_profiles, [record.measurement]);
  assert.equal(createHash('sha256').update(await fs.readFile(asset)).digest('hex'), digest);
  record.quiesced = true;
  record.status = 'PASS';
} catch (error) {
  record.error = error.message;
  throw error;
} finally {
  try { await conflictingOwner?.release(); await app?.stop(); }
  finally {
    await fs.writeFile(output, JSON.stringify(record, null, 2) + '\n');
    await fs.rm(root, { recursive: true, force: true, maxRetries: 5 });
  }
}
