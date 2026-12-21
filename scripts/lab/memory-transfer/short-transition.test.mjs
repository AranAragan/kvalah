import assert from "node:assert/strict";
import {spawnSync} from "node:child_process";
import {mkdtempSync, writeFileSync} from "node:fs";
import {tmpdir} from "node:os";
import {join} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";
import {
  LAUNCHER_DENIAL, ONE_INPUT, PAGE0, assertFourTransition, assertVerifiedCudaUse,
  assessPortion, checkConfiguration,
} from "./short-transition.mjs";

const id = "ab".repeat(32);
const receipt = {
  schema: 1, generation: "7", profile: id, route: "cd".repeat(32), identity: id,
  input: ONE_INPUT, page_digest: PAGE0, logits: 4, fresh: true,
};
const ready = {
  schema: 1, identity: id, identity_matches: true, artifact_present: true,
  contract_compatible: true, screen_observed: null,
};
const proof = {
  broker: true, generation: "7", pages: [{
    i: 0, source_index: 0, row: ONE_INPUT, row_digest: PAGE0, bytes: 21504,
  }],
};
const record = {
  row: 0, source_index: 0, row_hash: ONE_INPUT, digest: PAGE0, read_bytes: 21504, hits: 7,
  page_tensor_device: "cuda:0", compute_device: "cuda:0", logits: [0, 1, -1, 0.25],
};

test("cuda use must name the sealed page on cuda:0", () => {
  assertVerifiedCudaUse(proof, "7", 1, 0, record);
  assert.throws(() => assertVerifiedCudaUse(proof, "7", 1, 0, {...record, digest: "ff".repeat(32)}),
    /verified short CUDA page usage/);
  assert.throws(() => assertVerifiedCudaUse(proof, "7", 1, 0, {...record, page_tensor_device: "cpu"}),
    /verified short CUDA page usage/);
  assert.throws(() => assertVerifiedCudaUse(proof, "8", 1, 0, record), /verified short CUDA page usage/);
});

test("four waits for a verified one receipt and does not repeat it", () => {
  const transition = assertFourTransition(receipt, ready);
  assert.equal(transition.step, "run-four");
  assert.equal(transition.repeat_completed, false);
  assert.equal(transition.screen, "not-observed");
  assert.equal(transition.granted, false);
  assert.equal(transition.quota_debited, false);
  assert.equal(transition.physical, "NOT_RUN");
  assert.throws(() => assertFourTransition({...receipt, fresh: false}, ready), /verified one receipt/);
  assert.throws(() => assertFourTransition(receipt, {...ready, artifact_present: false}), /S21 readiness/);
  assert.throws(() => assertFourTransition(receipt, {...ready, screen_observed: false}), /screen lock/);
  assert.equal(assertFourTransition(receipt, {...ready, screen_observed: true}).screen, "on");
});

test("configuration check grants nothing", () => {
  const missing = checkConfiguration({devices: [{role: "rog", device_present: false, artifact_present: true, contract_compatible: false}]});
  assert.equal(missing.kind, "stand-readiness");
  assert.equal(missing.physical, "NOT_RUN");
  assert.equal(missing.granted, false);
  assert.equal(missing.model_started, false);
  assert.equal(missing.product_connection_opened, false);
  assert.equal(missing.quota_debited, false);
  assert.deepEqual(missing.missing, [
    {role: "rog", missing: "contract"},
    {role: "rog", missing: "device"},
  ]);
  const present = checkConfiguration({devices: [
    {role: "msi", device_present: true, artifact_present: true, contract_compatible: true},
  ]});
  assert.deepEqual(present.missing, []);
  assert.equal(present.physical, "NOT_RUN");
  const root = mkdtempSync(join(tmpdir(), "kvalah-config-"));
  const manifest = join(root, "manifest.json");
  writeFileSync(manifest, JSON.stringify({devices: []}));
  const script = fileURLToPath(new URL("./config-check.mjs", import.meta.url));
  const child = spawnSync(process.execPath, [script, manifest], {encoding: "utf8"});
  assert.equal(child.status, 3);
  const report = JSON.parse(child.stdout);
  assert.equal(report.physical, "NOT_RUN");
  assert.equal(report.granted, false);
  assert.equal(report.missing[0].missing, "roster");
});

test("a prepared short portion keeps the full-run denial", () => {
  const base = {
    mode: "score-short", rows: 1, runs: 1, ordered: true, isolation_proven: true,
    verified_cache_rows: 0, separate_quota: true, generation: 4, previous_generation: 3,
    identity_proven: true, receipt_fresh: true,
  };
  const prepared = assessPortion(base);
  assert.equal(prepared.portion_prepared, true);
  assert.equal(prepared.full_run_allowed, false);
  assert.equal(prepared.full_run_started, false);
  assert.equal(prepared.launcher_denial, LAUNCHER_DENIAL);
  assert.equal(assessPortion({...base, rows: 128, mode: "score-local"}).reason, "full-run");
  assert.equal(assessPortion({...base, runs: 16}).full_run_started, false);
  assert.equal(assessPortion({...base, runs: 16}).reason, "series");
  assert.equal(assessPortion({...base, receipt_fresh: false}).reason, "stale");
  assert.equal(assessPortion({...base, identity_proven: false}).reason, "identity");
});
