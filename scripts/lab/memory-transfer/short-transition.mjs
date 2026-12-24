// Pure short-run gates. They grant nothing, start nothing, and open no connection.
import {generation} from "./session-readiness.mjs";

export const ONE_INPUT = "2060a6fafbf43a1ce7c0145463810776701f725aa85d72ae1dc3689979a052d5";
export const PAGE0 = "00e7ac728409662ce156f993926561321b4a190b2d4040db94cd2af1e91b082a";
export const LAUNCHER_DENIAL = "isolated_distributed_launcher_unavailable";
const ROLES = ["msi", "rog", "mac", "s21"];
const hex64 = value => typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
export function assertVerifiedCudaUse(proof, consumedGeneration, rowCount, ordinal, record, mode) {
  if (!(generation(consumedGeneration) && proof?.broker === true && proof.generation === consumedGeneration &&
    (!mode || proof.selection === mode) && Array.isArray(proof.pages) && proof.pages.length === rowCount &&
    (rowCount === 1 || rowCount === 3 || rowCount === 128 && proof.selection === "score-four") &&
    Number.isInteger(ordinal) && ordinal >= 0 && ordinal < rowCount)) {
    throw Error("verified short CUDA page usage");
  }
  const page = proof.pages[ordinal];
  const first = page?.positions?.[0];
  const read = record?.fragment_read;
  const sourceIndex = rowCount === 3 ? ordinal + 1 : ordinal;
  const logits = record?.logits;
  if (!(page && record?.row === ordinal && page.i === ordinal &&
    page.source_index === sourceIndex && record.source_index === sourceIndex &&
    hex64(page.row) && page.row === record.row_hash && hex64(page.row_digest) && page.row_digest === record.digest &&
    Number.isSafeInteger(page.bytes) && page.bytes > 0 && page.bytes % 3072 === 0 &&
    page.bytes === record.read_bytes && record.hits === page.bytes / 3072 &&
    first?.position === 0 && read?.position === 0 && read.offset === 0 && read.bytes === 3072 &&
    hex64(read.sha256) && read.sha256 === first.object && read.sha256 === first.read?.object &&
    record.page_tensor_device === "cuda:0" && record.compute_device === "cuda:0" &&
    Array.isArray(logits) && logits.length === 4 && logits.every(Number.isFinite))) {
    throw Error("verified short CUDA page usage");
  }
}

export function assertAcceptedShort(receipt, expectedGeneration, rows, mode) {
  const expectedFormat = mode==="score-short-cache-v1" ? "kvalah.mt013.cache-qualification-accepted/1"
    : rows===128 ? "kvalah.mt013.campaign-accepted/1" : "kvalah.mt012.short-accepted/1";
  if (!(generation(expectedGeneration) && receipt?.format === expectedFormat &&
    receipt.generation === expectedGeneration && receipt.row_count === rows &&
    hex64(receipt.sha256) && receipt.replayed === true &&
    receipt.gpu_dispatched === false && receipt.network_opened === false)) {
    throw Error("native short result is unconfirmed");
  }
}

export function checkConfiguration(manifest) {
  const report = {
    kind: "stand-readiness",
    physical: "NOT_RUN",
    granted: false,
    model_started: false,
    product_connection_opened: false,
    quota_debited: false,
    missing: [],
  };
  const devices = manifest?.devices;
  if (!Array.isArray(devices) || devices.length === 0) {
    report.missing.push({role: "roster", missing: "roster"});
    return report;
  }
  const seen = new Set();
  for (const node of devices) {
    const role = node?.role;
    if (typeof role !== "string" || !ROLES.includes(role) || seen.has(role)) {
      report.missing.push({role: String(role ?? "unknown"), missing: "roster"});
      continue;
    }
    seen.add(role);
    if (node.device_present !== true) report.missing.push({role, missing: "device"});
    if (node.artifact_present !== true) report.missing.push({role, missing: "artifact"});
    if (node.contract_compatible !== true) report.missing.push({role, missing: "contract"});
  }
  report.missing.sort((left, right) => (left.role + left.missing).localeCompare(right.role + right.missing));
  return report;
}

export function assessPortion(request) {
  const decision = {
    portion_prepared: false,
    full_run_allowed: false,
    full_run_started: false,
    launcher_denial: LAUNCHER_DENIAL,
    reason: "row-count",
  };
  const finish = reason => ({...decision, reason});
  if (request?.runs !== 1) return finish("series");
  if (!(Number.isSafeInteger(request.rows) && request.rows < 128)) return finish("full-run");
  const qualification = request.mode === "score-short-cache-v1";
  const expected = request.mode === "score-short" ? 1 : request.mode === "score-short-four" || qualification ? 3 : null;
  if (expected !== request.rows) return finish("row-count");
  if (request.ordered !== true) return finish("unordered");
  if (request.isolation_proven !== true) return finish("isolation");
  if (request.verified_cache_rows !== (qualification ? 512 : 0)) return finish("cache");
  if (request.separate_quota !== true) return finish("quota");
  if (!generation(request.generation) || (qualification && request.previous_generation == null) || (request.previous_generation != null &&
      (!generation(request.previous_generation) || request.generation === request.previous_generation))) {
    return finish("generation");
  }
  if (request.identity_proven !== true) return finish("identity");
  if (request.receipt_fresh !== true) return finish("stale");
  return {...decision, portion_prepared: true, reason: "prepared"};
}
