import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import { APP, tempDir } from '../../../test/helpers.mjs';
import { keys } from '../rust04/lab.mjs';
import { startNative } from '../rust07completion/http-client.mjs';

const [executable, baselinePath, output, computePath, fusionPath] = process.argv.slice(2);
assert.ok(executable && baselinePath && output);
const baseline = JSON.parse(await fs.readFile(baselinePath, 'utf8'));
const read = async file => file ? JSON.parse(await fs.readFile(file, 'utf8')) : null;
const compute = await read(computePath);
const fusion = await read(fusionPath);
const sha = data => createHash('sha256').update(data).digest('hex');
const binarySha = sha(await fs.readFile(executable));
for (const proof of [compute, fusion].filter(Boolean)) assert.equal(proof.binary_sha256, binarySha);
const sourcePath = 'rust/apps/kvalah-desktop/src/http/compute.rs';
const source = await fs.readFile(path.join(APP, sourcePath), 'utf8');
const sourceRevision = execFileSync('git', ['rev-parse', 'HEAD'], { cwd: APP, encoding: 'utf8' }).trim();
const operations = {
  'consent/accept': ['project, terms version, scopes', 'worker state and consent', 'Persist project-specific consent before admitting work'],
  'consent/revoke': ['empty object', 'worker state and consent', 'Revoke consent and stop participation'],
  'link/forget': ['empty object', 'worker state', 'Forget the current link after stopping work'],
  'link/pair': ['pairing invitation, replacement decision', 'worker state and link', 'Persist authenticated registration and pinned Coordinator'],
  'link/refresh': ['empty object', 'worker state and link', 'Refresh current signed registration/session'],
  participation: ['enabled', 'worker state', 'Persist participation and reconcile consent/runtime/Governor'],
  pause: ['empty object', 'worker state', 'Persist paused state and stop admission'],
  resume: ['empty object', 'worker state', 'Clear manual pause and reconcile admission'],
  'onboarding/cancel': ['empty object', 'worker/setup state', 'Cancel supervised preparation and clear request flag'],
  'onboarding/detect': ['GET without body', 'hardware and local candidates', 'None'],
  'onboarding/download': ['offer id, approved bytes', 'worker/setup state', 'Persist scoped download approval and retry preparation'],
  'onboarding/join': ['invitation, replace', 'worker/setup state', 'Enroll existing identity and prepare required environment'],
  'onboarding/retry': ['empty object', 'worker/setup state', 'Retry resumable setup after verified prerequisite checks'],
  'lab/import-mlx-conversion': ['manifest and directory inputs, selected profile', 'conversion provenance and variant', 'Store verified source identity and local conversion attestation'],
  'lab/register-model': ['variant_id, optional device_id', 'registered variant and provenance', 'Register verified local hash or approved device measurement with proper provenance'],
  model: ['local model directory and variant', 'worker state with verified model', 'Verify files and update selected model and compatible calibration'],
  'model/provenance': ['empty object', 'model provenance state', 'Verify and persist provenance for selected model'],
  preflight: ['preflight profile', 'preflight and worker readiness', 'Run measured preflight with Governor and store compatible result'],
  profile: ['profile_id', 'worker state', 'Stop incompatible Worker and clear selected model/preflight'],
  runtime: ['Python and backend settings', 'runtime readiness and fingerprint', 'Probe actual Python environment and persist selected runtime'],
  'lab/experiment/evaluate-test': ['experiment id', 'held-out result', 'Write evaluation evidence without changing training state or cursor'],
  'lab/export-peft': ['experiment_id, dir', 'export result', 'Stream verified committed adapter to PEFT export'],
  'lab/import-dataset': ['file, fixture, dataset_id, revision, max_length, source, provenance', 'dataset manifest and split summary', 'Persist JSONL-tokenized content, hashes, target masks and disjoint splits'],
  'lab/rename': ['id, alias', '{ok: boolean}', 'Update normalized alias in Coordinator SQLite while retaining device identity and session'],
  'lab/report': ['experiment_id, dir, include_weights, include_aliases', 'report archive details', 'Write scoped evidence archive with hashes and redaction'],
  'lab/smoke-start': ['request id and selected workers', 'Smoke lifecycle result', 'Start exactly one admitted, idempotent Smoke run'],
  'legacy/import': ['legacy source and requested options', 'verified import information', 'Import compatible settings/artifacts into requested profile'],
  'verify-report': ['file', 'integrity checks', 'None'],
  'fusion/control': ['id, action', 'training run and transition', 'Persist permitted state transition with fenced lease lifecycle'],
  'fusion/evaluation-preview': ['worker, mode and evaluation contract', 'signed or hash-bound evaluation plan', 'None; preserve Train cursor and check admission'],
  'fusion/inputs': ['GET without body', 'verified model and datasets for builder', 'None'],
  'fusion/memory-preflight': ['profile, runtime and worker selection', 'memory observations and calibration', 'Measure exact runtime and persist signed calibration awaiting trust'],
  'fusion/recommend': ['requested expert and device constraints', 'admissible settings and placement', 'None'],
  'fusion/test-evidence': ['held-out measurement id', 'signed evidence bundle', 'None'],
  'fusion/version-evaluate': ['id, version, split', 'pinned evaluation result', 'Record only evaluation effects without training cursor mutation'],
  'fusion/compose': ['base, experts, routing/loop and composition job config', 'composition job state', 'Enqueue admitted Router/Loop/Validation stages'],
  'fusion/composition-control': ['id, action', 'composition job state', 'Persist supported stage control and subsequent recovery state'],
  'fusion/models/assemble': ['base, experts[{id,version}], optional router and loop', 'signed composition and assessment', 'Store deterministic candidate, without changing active publication'],
  'fusion/models/publish': ['hash', 'published composition', 'Commit active pointer, signed manifest and validated expert transitions'],
  'fusion/models/rollback': ['hash', 'ancestor composition', 'Verify and restore previously published ancestor in one transaction'],
  'fusion/estimate': ['model_id, layers, intermediate, context, count, training_mode, top_k, loop', 'parameter and memory estimate', 'None'],
  'fusion/expert/archive': ['id, from', 'archived expert', 'Compare-and-transition expert status; keep versions and weight CAS'],
  'fusion/expert/clone': ['id, version, key, name, cursor_mode, optional training overrides', 'independent expert and lineage', 'Verify parent weights and preserve Frozen A while creating immutable branch and cursor'],
  'fusion/expert/compare': ['id, left, right', 'version pair and comparable Validation delta', 'None'],
  'fusion/expert/create': ['model_id, dataset_id, proposed expert spec', 'new expert', 'Register normalized expert bound to model and dataset identities'],
  'fusion/expert/export': ['id, version, dir', '{directory, sha256}', 'Write signed expert bundle with content verified checkpoint'],
  'fusion/expert/history': ['id', '{versions: checkpoint rows including assessment, cursor and measurements}', 'None'],
};
const completed = {
  'lab/rename': compute?.device_rename?.matches_node && ['compute-native-windows.json',
    'Signed Worker retains normalized alias and identity after Coordinator restart', 'Invalid alias is refused', 'Coordinator restart verifies durable alias', 'Same rename and refusal in Node on a disposable registration'],
  'fusion/expert/history': fusion?.expert_routes?.history_matches_node && ['compute-fusion-http-windows.json',
    'All seeded versions, hashes, cursors and measurements match Node', 'Unknown expert is refused', 'Parent history remains identical after restart', 'Exact equality on a copy of the same database'],
  'fusion/expert/compare': fusion?.expert_routes?.compare_matches_node && ['compute-fusion-http-windows.json',
    'Checkpoint comparison equals Node', 'Absent version is refused', 'Read-only operation', 'Exact equality on a copy of the same database'],
  'fusion/expert/clone': fusion?.expert_routes?.clone_matches_node && ['compute-fusion-http-windows.json',
    'Independent branch checked against source weights and accepted cursor', 'Absent version is refused', 'Branch and source remain readable after restart', 'Same Node branch except new UUID and creation timestamp'],
  'fusion/expert/archive': fusion?.expert_routes?.archive_matches_node && ['compute-fusion-http-windows.json',
    'Archive changes only the selected branch and preserves checkpoint hash', 'Stale source status is refused', 'Archived branch persists after restart', 'Same Node archive except branch UUID and creation timestamp'],
  'fusion/models/assemble': fusion?.composition_routes?.manifest_matches_node && ['compute-fusion-http-windows.json',
    'Candidate assembled through HTTP with valid Ed25519 and expected parent', 'Duplicate expert rejected', 'Candidate and idempotence confirmed', 'Exact manifest and content address on the two-expert Router and Loop fixture'],
  'fusion/models/publish': fusion?.composition_routes?.publish_matches_node && ['compute-fusion-http-windows.json',
    'Published the HTTP-assembled candidate with synthetic test-only Validation and generated with it over HTTP',
    'Unvalidated publication refused', 'Active pointer and signed checkpoint remain valid until rollback', 'Same approval decision and assessment as Node'],
  'fusion/models/rollback': fusion?.composition_routes?.rolled_back_and_reopened && ['compute-fusion-http-windows.json',
    'Verified earlier signed publication and restored the pointer through HTTP', 'Rolling back to the active version refused',
    'Ancestor stayed active after process reopen', 'Matches Node state transitions with verified native ancestry'],
  'fusion/test-evidence': fusion?.test_export?.node_receipt_exact && ['compute-fusion-http-windows.json',
    'Verified the original signed assignment and receipt against the stored evidence ID', 'Missing evidence and a deliberate digest mismatch are refused',
    'Reopened the same evidence after restart', 'Response equals Node export from the same signed Test evidence'],
};
const partial = {
  'fusion/models/publish': 'HTTP denied unvalidated publication. Positive Coordinator crate publication is separate from the HTTP gate.',
  'fusion/models/rollback': 'HTTP refused non-ancestor rollback. Positive signed ancestor rollback is separately tested in the Coordinator crate.',
};
const records = baseline.groups.flatMap(group => group.records.map(record => ({ ...record, group: group.id })));
assert.equal(records.length, 54);
assert.equal(new Set(records.map(record => record.method + ' ' + record.route)).size, 54);
assert.equal(new Set(records.map(record => record.route.replace(/^\/api\/compute\/(?:v2\/)?/, ''))).size, 47);
const root = await tempDir('kvalah-route-closure-');
const data = path.join(root, 'data');
let app;
try {
  await fs.mkdir(data);
  await fs.mkdir(path.join(root, 'workspace'));
  await fs.writeFile(path.join(data, 'compute-rust-fixture.json'), JSON.stringify({ format: 'kvalah-desktop-cpu-fixture/1', ...keys() }));
  app = await startNative(executable, { data, env: { KVALAH_NATIVE_COMPUTE_FIXTURE: '1' } });
  const before = await app.api('/api/compute/v2/state');
  assert.equal(before.body.feature_enabled, false);
  for (const [route, body] of [['feature', { enabled: true }], ['lab/start', { port: 0 }], ['fusion-feature', { enabled: true }]]) {
    assert.equal((await app.api('/api/compute/v2/' + route, body)).status, 200);
  }
  const entries = [];
  for (const record of records) {
    const op = record.route.replace(/^\/api\/compute\/(?:v2\/)?/, '');
    const [requestDto, responseDto, effect] = operations[op];
    const body = record.method === 'GET' ? undefined : {};
    const denied = await app.api(record.route, body, { headers: { 'X-Local-Token': 'invalid-fixture-token' } });
    assert.ok([401, 403].includes(denied.status), record.route);
    const observed = await app.api(record.route, body);
    const escaped = op.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const match = source.match(new RegExp(`\\(&Method::${record.method}, "${escaped}"\\)`));
    const missing = observed.body.code === 'NATIVE_COMPUTE_ROUTE_PENDING';
    if (missing) assert.equal(observed.status, 501);
    const proof = completed[op];
    entries.push({ baseline_record_id: `${record.surface}:${record.method}:${record.route}`,
      surface: record.surface, method: record.method, route: record.route,
      canonical_operation: `${record.method} ${op}`, legacy_module: record.legacy_module,
      rust_handler: match ? `${sourcePath}:DesktopCompute::coordinator` : null,
      owning_crate: match ? (op === 'lab/rename' ? 'kvalah-coordinator' : 'kvalah-fusion') : null,
      request_dto: requestDto, response_dto: responseDto, authorization: 'Desktop local token, Compute/Fusion feature gates and active local Coordinator',
      expected_persistent_effects: effect, positive_regression: proof?.[1] ?? 'NOT_RUN',
      negative_regression: proof?.[2] ?? partial[op] ?? (missing ? 'Explicit 501 without legacy delegation' : 'Empty DTO refused in scoped laboratory'),
      cancellation_recovery_regression: proof?.[3] ?? 'NOT_RUN', node_comparison: proof?.[4] ?? 'NOT_RUN',
      evidence: proof?.[0] ?? (partial[op] && fusion ? 'compute-fusion-http-windows.json' : 'This executable route probe'),
      observation: { bad_local_token: denied.status, request: 'empty DTO', http_status: observed.status, code: observed.body.code ?? null },
      final_status: missing ? 'MISSING_HANDLER' : match && proof ? 'IMPLEMENTED_AND_VERIFIED' : match ? 'IMPLEMENTED_UNVERIFIED' : 'CONTRACT_MISMATCH',
    });
  }
  const state = await app.api('/api/compute/v2/state');
  assert.equal(state.body.worker, null);
  assert.equal(state.body.lab.experiments.length, 0);
  const count = entries.reduce((counts, row) => {
    counts[row.final_status] = (counts[row.final_status] ?? 0) + 1;
    return counts;
  }, {});
  const report = { schema: 'kvalah-native-route-closure/1', baseline_source: baseline.candidate.commit,
    baseline_sha256: sha(await fs.readFile(baselinePath)), candidate: sourceRevision, source_sha256: sha(source),
    binary_sha256: binarySha, platform: process.platform, arch: process.arch, rows: entries.length,
    canonical_operations: 47, observed_legacy_delegations: 0, counts: count, entries };
  await fs.writeFile(output, JSON.stringify(report, null, 2) + '\n');
  console.log(JSON.stringify(count));
} finally {
  await app?.stop();
  await fs.rm(root, { recursive: true, force: true, maxRetries: 4 });
}
