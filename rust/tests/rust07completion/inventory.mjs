import assert from 'node:assert/strict';
import { execFile, execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import path from 'node:path';
import { createInterface } from 'node:readline';
import { DatabaseSync } from 'node:sqlite';
import { promisify } from 'node:util';
import { pathToFileURL } from 'node:url';
import { APP, tempDir } from '../../../test/helpers.mjs';

const [probe, output, desktop] = process.argv.slice(2);
if (!probe || !output) throw Error('Usage: node inventory.mjs NATIVE_PROBE RESULT_JSON [NATIVE_DESKTOP]');
const executable = await fs.realpath(probe);
const oracleRoot = process.env.KVALAH_NODE_ORACLE_DIR;
const oracle = oracleRoot
  ? execFileSync('git', ['-C', oracleRoot, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim()
  : null;
if (oracle) {
  assert.equal(oracle, '6bf57cad12c1d6c706d7967d25963472eb0afad6');
  execFileSync('git', ['-C', oracleRoot, 'diff', '--quiet', 'HEAD', '--', 'storage-inventory.mjs']);
}
const { scanStorage } = await import(oracleRoot
  ? pathToFileURL(path.resolve(oracleRoot, 'storage-inventory.mjs')).href
  : '../../../storage-inventory.mjs');
const parent = await tempDir('kvalah-native-inventory-');
const root = path.join(parent, 'data');
const outside = path.join(parent, 'outside');
const compute = path.join(root, 'compute-v2');
const cas = path.join(compute, 'coordinator', 'cas');
const models = path.join(compute, 'models');
const cache = path.join(compute, 'worker', 'fusion-cache');
const coordinatorDb = path.join(compute, 'coordinator', 'db', 'coordinator.sqlite');
const fusionDb = path.join(compute, 'fusion', 'fusion.sqlite');
const dataset = 'a'.repeat(64);
const adapter = 'b'.repeat(64);
const checkpoint = 'c'.repeat(64);
const manifest = 'd'.repeat(64);
const digest = async file => createHash('sha256').update(await fs.readFile(file)).digest('hex');
const run = promisify(execFile);
const compared = ['schema', 'scope', 'source', 'complete', 'classifications_complete', 'groups', 'app_allocated_bytes'];

async function throughHttp() {
  await fs.mkdir(path.join(parent, 'workspace'));
  const binary = await fs.realpath(desktop);
  const child = spawn(binary, [root, '--http'], {
    cwd: APP, windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'],
    env: { ...process.env, KVALAH_DESKTOP_PUBLIC: path.join(APP, 'public'), KVALAH_DESKTOP_PARENT_PIPE: '1' },
  });
  const shutdown = once(child, 'exit', { signal: AbortSignal.timeout(15000) });
  shutdown.catch(() => {});
  child.stderr.resume();
  const lines = createInterface({ input: child.stdout });
  try {
    const [line] = await Promise.race([
      once(lines, 'line', { signal: AbortSignal.timeout(10000) }),
      shutdown.then(() => { throw Error('Rust Desktop exited before publishing its ready frame'); }),
    ]);
    const ready = JSON.parse(line);
    assert.equal(ready.backend, 'rust');
    assert.equal(ready.pid, child.pid);
    const denied = await fetch(ready.origin + '/api/system/storage', { signal: AbortSignal.timeout(8000) });
    assert.equal(denied.status, 403);
    await denied.arrayBuffer();
    const get = async () => {
      const response = await fetch(ready.origin + '/api/system/storage', {
        headers: { 'X-Local-Token': ready.token }, signal: AbortSignal.timeout(8000),
      });
      assert.equal(response.status, 200);
      return response.json();
    };
    const [first, second, reference] = await Promise.all([get(), get(), scanStorage(root)]);
    assert.deepEqual(first, second);
    for (const key of compared) assert.deepEqual(first[key], reference[key], 'native HTTP ' + key);
    assert.equal(first.volume?.total_bytes, reference.volume?.total_bytes, 'native HTTP volume capacity');
    return { status: 'PASS', process_owner: 'kvalah-desktop', http_owner: 'Rust', executable_sha256: await digest(binary),
      backend_reported: true, unauthorized_denied: true, concurrent_cached_snapshot: true, matching_groups: true,
      volume_total_bytes: first.volume?.total_bytes ?? null };
  } finally {
    lines.close();
    child.stdin.end();
    try {
      const [code, signal] = await shutdown;
      assert.equal(code, 0, `Rust Desktop shutdown ${signal || code}`);
    } catch (error) {
      child.kill();
      throw error;
    }
  }
}

try {
  for (const directory of [cas, models, cache, path.dirname(coordinatorDb), path.dirname(fusionDb), outside]) {
    await fs.mkdir(directory, { recursive: true });
  }
  await fs.writeFile(path.join(root, '.kvalah-desktop-lab'), 'kvalah-desktop-lab/1');
  await fs.writeFile(path.join(cas, dataset), Buffer.alloc(8192, 1));
  await fs.link(path.join(cas, dataset), path.join(models, 'shared.bin'));
  await fs.copyFile(path.join(cas, dataset), path.join(cache, 'replica.bin'));
  await fs.writeFile(path.join(cas, adapter), 'adapter');
  await fs.writeFile(path.join(cas, checkpoint), 'checkpoint');
  await fs.writeFile(path.join(cas, manifest), 'manifest');
  await fs.writeFile(path.join(outside, 'private-fixture.bin'), Buffer.alloc(4096, 2));
  let directoryLink = true;
  try {
    await fs.symlink(outside, path.join(models, 'skip-directory'), process.platform === 'win32' ? 'junction' : 'dir');
  } catch (error) {
    if (error.code !== 'EPERM' && error.code !== 'EACCES') throw error;
    directoryLink = false;
  }
  const coordinator = new DatabaseSync(coordinatorDb);
  try {
    coordinator.exec('CREATE TABLE checkpoints(hash TEXT); CREATE TABLE datasets(manifest_hash TEXT, manifest TEXT);');
    for (const hash of [adapter, checkpoint]) coordinator.prepare('INSERT INTO checkpoints VALUES (?)').run(hash);
    coordinator.prepare('INSERT INTO datasets VALUES (?,?)').run(
      manifest,
      JSON.stringify({ shards: { train: [{ sha256: dataset }] } }),
    );
  } finally {
    coordinator.close();
  }
  const fusion = new DatabaseSync(fusionDb);
  try {
    fusion.exec('CREATE TABLE checkpoints(hash TEXT)');
    fusion.prepare('INSERT INTO checkpoints VALUES (?)').run(checkpoint);
  } finally {
    fusion.close();
  }
  const hashBefore = await Promise.all([digest(coordinatorDb), digest(fusionDb)]);
  const rows = [];
  let http = { status: 'NOT RUN' };
  const cases = [
    { scenario: 'read-only classification and cross-category hard links', maxEntries: 18000 },
    { scenario: 'bounded walk stops with unknown totals', maxEntries: 1 },
    { scenario: 'bad SQLite index leaves category certainty unknown', maxEntries: 18000, invalid: true },
  ];
  for (const { scenario, maxEntries, invalid } of cases) {
    if (invalid) await fs.writeFile(fusionDb, 'invalid database fixture');
    const expectedHash = invalid ? await Promise.all([digest(coordinatorDb), digest(fusionDb)]) : hashBefore;
    const ref = await scanStorage(root, { maxEntries });
    const { stdout } = await run(executable, [root, String(maxEntries)], { timeout: 12000, windowsHide: true });
    const actual = JSON.parse(stdout);
    for (const key of compared) {
      assert.deepEqual(actual[key], ref[key], `${scenario} ${key}`);
    }
    assert.equal(typeof actual.measured_at, 'number');
    if (process.platform === 'darwin') {
      assert.ok(ref.volume?.total_bytes > 0, `${scenario}: Node must measure the test volume`);
      assert.ok(actual.volume?.total_bytes > 0, `${scenario}: Rust must measure the test volume`);
    }
    assert.equal(actual.volume?.total_bytes, ref.volume?.total_bytes, `${scenario}: volume capacity`);
    assert.ok(actual.volume == null || actual.volume.total_bytes === actual.volume.free_bytes + actual.volume.used_bytes);
    assert.deepEqual(await Promise.all([digest(coordinatorDb), digest(fusionDb)]), expectedHash);
    assert.ok(!stdout.includes('private-fixture.bin') && !stdout.includes('shared.bin'));
    if (maxEntries === 18000) assert.equal(actual.skipped_links_or_mounts, Number(directoryLink));
    rows.push({
      scenario,
      metadata_and_groups_equal: true,
      hashes_unchanged: true,
      volume_measured: actual.volume != null,
      volume_total_bytes: actual.volume?.total_bytes ?? null,
      directory_link_observed: maxEntries === 18000 && directoryLink,
      complete: actual.complete,
      classifications_complete: actual.classifications_complete,
      groups: actual.groups,
    });
    if (desktop && actual.complete && actual.classifications_complete) http = await throughHttp();
  }
  await fs.writeFile(output, JSON.stringify({
    status: 'PASS',
    platform: process.platform,
    arch: process.arch,
    node_oracle: oracle ?? 'legacy fallback in current candidate',
    backend: 'kvalah-storage::desktop_inventory',
    probe_sha256: await digest(executable),
    http,
    rows,
  }, null, 2) + '\n');
  console.log('PASS native walk, read-only legacy SQLite, hard links, local volume and bounded scans');
} finally {
  await fs.rm(parent, { recursive: true, force: true, maxRetries: 3 });
}
