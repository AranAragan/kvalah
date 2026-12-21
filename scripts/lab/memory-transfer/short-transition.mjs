// Pure short-run gates. They grant nothing, start nothing, and open no connection.
import {generation} from "./session-readiness.mjs";

export const ONE_INPUT = "2060a6fafbf43a1ce7c0145463810776701f725aa85d72ae1dc3689979a052d5";
export const PAGE0 = "00e7ac728409662ce156f993926561321b4a190b2d4040db94cd2af1e91b082a";
export const LAUNCHER_DENIAL = "isolated_distributed_launcher_unavailable";
const ROLES = ["msi", "rog", "mac", "s21"];
const hex64 = value => typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
export function assertVerifiedCudaUse(proof, consumedGeneration, rowCount, ordinal, record) {
  if (!(generation(consumedGeneration) && proof?.broker === true && proof.generation === consumedGeneration &&
    Array.isArray(proof.pages) && proof.pages.length === rowCount && (rowCount === 1 || rowCount === 3) &&
    Number.isInteger(ordinal) && ordinal >= 0 && ordinal < rowCount)) {
    throw Error("verified short CUDA page usage");
  }
  const page = proof.pages[ordinal];
  const sourceIndex = rowCount === 1 ? 0 : ordinal + 1;
  const logits = record?.logits;
  if (!(page && record?.row === ordinal && page.i === ordinal &&
    page.source_index === sourceIndex && record.source_index === sourceIndex &&
    hex64(page.row) && page.row === record.row_hash && hex64(page.row_digest) && page.row_digest === record.digest &&
    Number.isSafeInteger(page.bytes) && page.bytes > 0 && page.bytes % 3072 === 0 &&
    page.bytes === record.read_bytes && record.hits === page.bytes / 3072 &&
    record.page_tensor_device === "cuda:0" && record.compute_device === "cuda:0" &&
    Array.isArray(logits) && logits.length === 4 && logits.every(Number.isFinite))) {
    throw Error("verified short CUDA page usage");
  }
}

export function assertFourTransition(receipt, readiness) {
  if (!(receipt?.schema === 1 && receipt.fresh === true && receipt.logits === 4 &&
    receipt.input === ONE_INPUT && receipt.page_digest === PAGE0 &&
    hex64(receipt.identity) && hex64(receipt.route) && receipt.profile === receipt.identity &&
    generation(receipt.generation))) {
    throw Error("four requires a verified one receipt");
  }
  if (!(readiness?.schema === 1 && readiness.identity === receipt.identity &&
    readiness.identity_matches === true && readiness.artifact_present === true &&
    readiness.contract_compatible === true)) {
    throw Error("four requires S21 readiness");
  }
  if (readiness.screen_observed === false) throw Error("S21 screen lock observed");
  return {
    step: "run-four",
    repeat_completed: false,
    screen: readiness.screen_observed === true ? "on" : "not-observed",
    granted: false,
    quota_debited: false,
    physical: "NOT_RUN",
  };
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
  const expected = request.mode === "score-short" ? 1 : request.mode === "score-short-four" ? 3 : null;
  if (expected !== request.rows) return finish("row-count");
  if (request.ordered !== true) return finish("unordered");
  if (request.isolation_proven !== true) return finish("isolation");
  if (request.verified_cache_rows !== 0) return finish("cache");
  if (request.separate_quota !== true) return finish("quota");
  if (!(Number.isSafeInteger(request.generation) && request.generation > 0) ||
    (request.previous_generation != null &&
      !(Number.isSafeInteger(request.previous_generation) && request.previous_generation > 0 &&
        request.generation > request.previous_generation))) {
    return finish("generation");
  }
  if (request.identity_proven !== true) return finish("identity");
  if (request.receipt_fresh !== true) return finish("stale");
  return {...decision, portion_prepared: true, reason: "prepared"};
}
