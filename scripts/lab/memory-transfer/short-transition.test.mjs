import assert from "node:assert/strict";
import {spawnSync} from "node:child_process";
import {mkdtempSync, writeFileSync} from "node:fs";
import {tmpdir} from "node:os";
import {join} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";
import {
  LAUNCHER_DENIAL, ONE_INPUT, PAGE0, assertAcceptedShort, assertVerifiedCudaUse,
  assessPortion, checkConfiguration,
} from "./short-transition.mjs";

const proof = {
  broker: true, generation: "7", pages: [{
    i: 0, source_index: 0, row: ONE_INPUT, row_digest: PAGE0, bytes: 21504,
    positions:[{position:0, object:"fa".repeat(32), read:{object:"fa".repeat(32)}}],
  }],
};
const record = {
  row: 0, source_index: 0, row_hash: ONE_INPUT, digest: PAGE0, read_bytes: 21504, hits: 7,
  page_tensor_device: "cuda:0", compute_device: "cuda:0", logits: [0, 1, -1, 0.25],
  fragment_read:{position:0, offset:0, bytes:3072, sha256:"fa".repeat(32), started_ns:"11", finished_ns:"12"},
};

test("cuda use must name the sealed page on cuda:0", () => {
  assertVerifiedCudaUse(proof, "7", 1, 0, record);
  assert.throws(() => assertVerifiedCudaUse(proof, "7", 1, 0, {...record, digest: "ff".repeat(32)}),
    /verified short CUDA page usage/);
  assert.throws(() => assertVerifiedCudaUse(proof, "7", 1, 0, {...record, page_tensor_device: "cpu"}),
    /verified short CUDA page usage/);
  assert.throws(() => assertVerifiedCudaUse(proof, "8", 1, 0, record), /verified short CUDA page usage/);
  assert.throws(() => assertVerifiedCudaUse(proof, "7", 1, 0,
    {...record, fragment_read:{...record.fragment_read, offset:3072}}), /verified short CUDA page usage/);
  assert.throws(() => assertVerifiedCudaUse(proof, "7", 1, 0,
    {...record, fragment_read:{...record.fragment_read, sha256:"fb".repeat(32)}}), /verified short CUDA page usage/);
});

test("native acceptance is required after closing frames", () => {
  const accepted = {format:"kvalah.mt012.short-accepted/1",generation:"7",row_count:1,
    sha256:"ab".repeat(32),replayed:true,gpu_dispatched:false,network_opened:false};
  assertAcceptedShort(accepted,"7",1);
  assert.throws(() => assertAcceptedShort(accepted,"8",1), /unconfirmed/);
  assert.throws(() => assertAcceptedShort(accepted,"7",3), /unconfirmed/);
  assert.throws(() => assertAcceptedShort({schema:1,logits:4,fresh:true},"7",1), /unconfirmed/);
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
    verified_cache_rows: 0, separate_quota: true, generation: "4", previous_generation: "18446744073709551614",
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

test("only the separate cache qualification accepts 512 rows of cache and a fresh predecessor", () => {
  const mode = "score-short-cache-v1";
  const scenario = {
    mode, rows: 3, runs: 1, ordered: true, isolation_proven: true, verified_cache_rows: 512,
    separate_quota: true, generation: "18446744073709551615", previous_generation: "7",
    identity_proven: true, receipt_fresh: true,
  };
  assert.equal(assessPortion(scenario).reason, "prepared");
  assert.equal(assessPortion(scenario).full_run_allowed, false);
  for (const rows of [0, 1, 2, 4, 63, 64, 127, 128, 2 ** 64]) {
    assert.equal(assessPortion({...scenario, rows}).portion_prepared, false);
  }
  for (const previous_generation of [null, 7, scenario.generation, "18446744073709551616"]) {
    assert.equal(assessPortion({...scenario, previous_generation}).reason, "generation");
  }
  assert.equal(assessPortion({...scenario, mode: "score-short-four"}).reason, "cache");
  assert.equal(assessPortion({...scenario, verified_cache_rows: 0}).reason, "cache");
  const receipt = {format:"kvalah.mt013.cache-qualification-accepted/1",
    generation:scenario.generation,row_count:3,sha256:"ab".repeat(32),
    replayed:true,gpu_dispatched:false,network_opened:false};
  assertAcceptedShort(receipt, scenario.generation, 3, mode);
  assert.throws(() => assertAcceptedShort(receipt, scenario.generation, 3, "score-short-four"), /unconfirmed/);
  assert.throws(() => assertAcceptedShort({...receipt,format:"kvalah.mt012.short-accepted/1"},
    scenario.generation, 3, mode), /unconfirmed/);
});
