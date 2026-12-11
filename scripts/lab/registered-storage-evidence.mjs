import { readFile, writeFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';

const sha256 = value => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value);
const count = value => Number.isSafeInteger(value) && value >= 0;

// The Coordinator and Worker logs are collected independently. "Runtime
// authenticated" describes the commit path recorded by the harness. It
// never asserts offline Ed25519 verification of an unrecorded wire message.
export function reconcile(worker, coordinator, build) {
  const operation = worker.script_operation_executed === true;
  const progress = worker.worker_progress ?? null;
  const transfer = coordinator.transfer ?? {};
  const assignment = transfer.assignment ?? {};
  const completed = (transfer.journal?.pages ?? [])
    .flatMap(page => page.events ?? []).filter(event => event.event === 'completed');
  const ack = completed.length === 1 ? completed[0] : null;
  const coordinatorCommit = assignment.state === 'completed'
    ? { assignment: assignment.id, generation: assignment.generation, digest: assignment.artifact,
        durable_bytes: assignment.bytes, authenticated_path: coordinator.physical === true }
    : null;
  const result = {
    format: 'kvalah-registered-storage-evidence/1',
    script_operation_executed: operation,
    worker_progress: progress,
    coordinator_commit: coordinatorCommit,
    signature_verification: 'not_independently_verified',
    scenario_verdict: 'NOT RUN',
    reason: null,
  };
  if (!operation && !coordinatorCommit && !progress) return result;
  if (!sha256(build.worker_sha256) || !sha256(build.coordinator_sha256)
      || worker.source !== build.source || coordinator.source !== build.source
      || worker.service_sha256 !== build.worker_sha256 || coordinator.coordinator_sha256 !== build.coordinator_sha256) {
    return { ...result, scenario_verdict: 'FAIL', reason: 'revision_or_binary_mismatch' };
  }
  if (!coordinatorCommit && progress?.phase !== 'committed') {
    return { ...result, scenario_verdict: worker.status === 'FAIL' || coordinator.status === 'FAIL' ? 'FAIL' : 'BLOCKED',
      reason: 'commit_not_observed' };
  }
  if (!operation || !progress || !coordinatorCommit || !ack
      || transfer.journal?.complete !== true) {
    return { ...result, scenario_verdict: 'FAIL', reason: 'commit_evidence_incomplete' };
  }
  if (progress.phase !== 'committed' || worker.status !== 'PASS' || coordinator.status !== 'PASS'
      || progress.assignment !== coordinatorCommit.assignment || !progress.assignment
      || !count(progress.generation) || progress.generation !== coordinatorCommit.generation
      || ack.id !== coordinatorCommit.assignment || !sha256(progress.artifact_sha256)
      || progress.artifact_sha256 !== coordinatorCommit.digest
      || coordinator.artifact !== coordinatorCommit.digest || ack.artifact !== coordinatorCommit.digest
      || !count(progress.durable_bytes) || progress.durable_bytes === 0
      || progress.total_bytes !== progress.durable_bytes || ack.bytes !== coordinatorCommit.durable_bytes
      || progress.durable_bytes !== coordinatorCommit.durable_bytes) {
    return { ...result, scenario_verdict: 'FAIL', reason: 'assignment_generation_digest_or_bytes_conflict' };
  }
  return { ...result, scenario_verdict: 'PASS' };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [worker, coordinator, build, output] = process.argv.slice(2);
  if (!output) throw new Error('Provide Worker, Coordinator, build provenance and output JSON paths');
  const records = await Promise.all([worker, coordinator, build].map(async name =>
    JSON.parse(await readFile(name, 'utf8'))));
  const result = reconcile(...records);
  await writeFile(output, JSON.stringify(result, null, 2) + '\n');
  process.exitCode = result.scenario_verdict === 'PASS' ? 0 : 1;
}
