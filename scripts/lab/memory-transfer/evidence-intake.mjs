// Offline intake. The native authority alone consumes independently signed evidence.
import {createHash, timingSafeEqual, verify, X509Certificate} from "node:crypto";
import {lstatSync, readFileSync, writeFileSync} from "node:fs";
import {join, resolve} from "node:path";
import {fileURLToPath} from "node:url";
import {checkReadiness, sources} from "./full-run-gate.mjs";
import {checkTranscript} from "./receipts.mjs";
import {peerRoles} from "./session-readiness.mjs";
import {assessUiEvidence} from "./ui-evidence.mjs";

const protocol = "057df68f3a00023da813abe16a644f265abcc87633069a37894a9f7ee4b66bff";
const required = [...sources, ...peerRoles];
const scopeFields = ["commit", "tree", "desktop", "helper"];
const scope = run => Object.fromEntries(scopeFields.map(name => [name, run[name]]));
const sha = data => createHash("sha256").update(data).digest("hex");
const digest = value => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
const git = value => typeof value === "string" && /^[a-f0-9]{40}$/.test(value);
const sameKeys = (value, fields) => value && typeof value === "object" &&
  !Array.isArray(value) && Object.keys(value).length === fields.length &&
  fields.every(field => Object.hasOwn(value, field));
const json = raw => JSON.parse(raw.toString("utf8"));
const check = (condition, reason) => { if (!condition) throw Error(reason); };
const evidenceName = source => source + (peerRoles.includes(source) ? ".ndjson" : ".json");

function read(path, max) {
  const stat = lstatSync(path);
  check(stat.isFile() && !stat.isSymbolicLink() && stat.size > 0 && stat.size <= max,
    "file type or size");
  const bytes = readFileSync(path);
  check(bytes.length === stat.size, "file changed while reading");
  return bytes;
}

function status(item, action) {
  try {
    return action();
  } catch (error) {
    return {reason: error.code === "ENOENT" ? "missing" : error.code ?? error.message, item};
  }
}

function base64(value, max) {
  check(typeof value === "string" && value.length <= Math.ceil(max / 3) * 4, "encoding");
  const raw = Buffer.from(value, "base64");
  check(raw.length > 0 && raw.length <= max && raw.toString("base64") === value, "encoding");
  return raw;
}

export function approvalPayload(index, run) {
  check(digest(index) && git(run.commit) && git(run.tree) && digest(run.desktop) && digest(run.helper),
    "approval scope");
  return {schema:2, index, ...scope(run), protocol};
}

export function checkApproval(raw, verifier, expectedVerifier, expectedPayload, now = Date.now()) {
  check(digest(expectedVerifier) && sha(verifier) === expectedVerifier, "untrusted verifier");
  const cert = new X509Certificate(verifier);
  check(cert.raw.equals(verifier) && cert.publicKey.asymmetricKeyDetails?.namedCurve === "prime256v1",
    "verifier certificate");
  const seal = json(raw);
  check(sameKeys(seal, ["leaf","payload","signature"]), "approval envelope");
  const leaf = base64(seal.leaf, 2048);
  check(leaf.length === verifier.length && timingSafeEqual(leaf, verifier), "untrusted signer");
  const payload = base64(seal.payload, 4096);
  const signature = base64(seal.signature, 72);
  check(verify("sha256", Buffer.concat([Buffer.from("KVALAH/MT013/approved-evidence/2\0"), payload]),
    cert.publicKey, signature), "approval signature");
  const actual = json(payload);
  check(sameKeys(actual, [...Object.keys(expectedPayload), "issued_ms", "expires_ms"]) &&
    Object.entries(expectedPayload).every(([key, value]) => actual[key] === value), "approval scope");
  check(Number.isSafeInteger(actual.issued_ms) && Number.isSafeInteger(actual.expires_ms) &&
    actual.issued_ms > 0 && actual.issued_ms <= now && now < actual.expires_ms &&
    actual.issued_ms >= Date.parse(cert.validFrom) && actual.expires_ms <= Date.parse(cert.validTo),
  "approval time or verifier certificate validity");
}

export function inspectEvidence(directory, run, authority, verifierPin) {
  const problems = [];
  const record = (source, operation) => {
    const result = status(source, operation);
    if (result?.reason) {
      problems.push(result);
      return null;
    }
    return result;
  };
  record("candidate", () => {
    approvalPayload("1".repeat(64), run);
    check(peerRoles.every(role => digest(run.partnerPins?.[role])) &&
      new Set(peerRoles.map(role => run.partnerPins[role])).size === peerRoles.length &&
      [run.apk, run.androidNative, run.cargoLock, ...peerRoles.map(role => run.peerBinaries?.[role])].every(digest),
    "independent build and peer anchors");
    return true;
  });
  let index, indexPin;
  record("index", () => {
    const raw = read(join(directory,"INDEX.json"), 16 * 1024);
    index = json(raw);
    indexPin = sha(raw);
    check(sameKeys(index, ["schema", ...scopeFields, "files"]) && index.schema === 2 &&
      scopeFields.every(key => run[key] === index[key]), "index scope");
    check(sameKeys(index.files, required) && Object.values(index.files).every(digest), "index inventory");
    return true;
  });
  const found = {}, documents = {}, transcripts = {};
  for (const source of required) {
    record(source, () => {
      const raw = read(join(directory,evidenceName(source)), 8 * 1024 * 1024);
      const pin = sha(raw);
      if (index) check(pin === index.files?.[source], "index digest");
      if (peerRoles.includes(source)) {
        const path = join(directory,source);
        const root = lstatSync(path);
        check(root.isDirectory() && !root.isSymbolicLink(), "fragment directory type");
        const messages = raw.toString("utf8").trimEnd().split(/\r?\n/).map(JSON.parse);
        const verified = checkTranscript(messages, run.partnerPins?.[source], path);
        const readings = messages.slice(1,-1);
        check(readings.length > 0 && readings.every(row => row.op === "G" && row.status === 1) &&
          messages.at(-1).id === "0".repeat(64), "expected signed reads and terminal X");
        transcripts[source] = {...verified, objects:readings.map(row=>row.id)};
      } else {
        documents[source] = source === "protocol" ? {digest:pin} : json(raw);
      }
      found[source] = pin;
      return true;
    });
  }
  record("build", () => {
    const build = documents.build;
    if (!build) return true;
    check(build.android_apk === run.apk && build.android_native === run.androidNative &&
      build.cargo_lock === run.cargoLock &&
      sameKeys(build.peer_binaries, peerRoles) && sameKeys(build.peer_pins, peerRoles) &&
      peerRoles.every(role => build.peer_binaries[role] === run.peerBinaries?.[role] &&
        build.peer_pins[role] === run.partnerPins?.[role]), "build anchor mismatch");
    return true;
  });
  record("traffic", () => {
    if (!documents.traffic) return true;
    const probe = documents.traffic.shared_probe;
    check(Array.isArray(probe) && probe.length === peerRoles.length &&
      peerRoles.every(role => probe.filter(item => item.role === role).length === 1), "traffic peers");
    for (const peer of probe) {
      const transcript = transcripts[peer.role];
      check(transcript?.objects.includes(peer.use_digest), "claimed use is missing from signed reads");
      peer.verified_uses = transcript.get;
      peer.verified_fragment = peer.use_digest;
    }
    check(new Set(peerRoles.map(role => transcripts[role].binding)).size === peerRoles.length,
      "shared peer session");
    return true;
  });
  for (const source of checkReadiness(documents, run)) {
    if (!problems.some(entry => entry.item === source)) {
      const details = source === "ui" ? assessUiEvidence(documents.ui).problems : [];
      problems.push({item:source,reason:"evidence contract",...(details.length ? {details} : {})});
    }
  }
  const documentsComplete = !problems.some(entry => entry.item !== "index");
  const indexValid = !problems.some(entry => entry.item === "index");
  const verifier = record("verifier", () => {
    const raw = read(join(authority,"mt013-evidence-verifier.der"), 2048);
    check(digest(verifierPin) && sha(raw) === verifierPin, "independent verifier pin required");
    return raw;
  });
  const approval = record("approval", () => {
    check(indexPin, "no indexed scope to approve");
    const seal = read(join(authority,`mt013-evidence-approval-${indexPin}.json`), 8192);
    check(verifier, "no trusted verifier");
    checkApproval(seal, verifier, verifierPin, approvalPayload(indexPin,run));
    return true;
  });
  return {
    schema:1, ...scope(run), found, index_pin:indexPin ?? null, problems,
    documents_complete:documentsComplete, index_valid:indexValid,
    approval_verified:documentsComplete && indexValid && approval === true,
    FULL_RUN_ALLOWED:false,
  };
}

function main() {
  const [, , operation, directory, anchors, authority, verifierPin] = process.argv;
  check(["inspect","prepare","verify"].includes(operation) && directory && anchors && authority,
    "usage: evidence-intake.mjs <inspect|prepare|verify> <evidence-dir> <independent-anchors.json> <authority-dir> [verifier-pin]");
  const run = json(read(anchors, 16384));
  let report = inspectEvidence(directory,run,authority,verifierPin);
  if (operation === "prepare" && report.documents_complete &&
      report.problems.find(row => row.item === "index")?.reason === "missing") {
    const index = {schema:2, ...scope(run), files:report.found};
    writeFileSync(join(directory,"INDEX.json"),JSON.stringify(index,null,2)+"\n",{flag:"wx"});
    report = inspectEvidence(directory,run,authority,verifierPin);
  }
  if (operation === "prepare" && report.documents_complete && report.index_valid) {
    report.unsigned_request = approvalPayload(report.index_pin,run);
  }
  console.log(JSON.stringify(report,null,2));
  process.exitCode = (operation === "verify" ? report.approval_verified :
    report.documents_complete && report.index_valid) ? 0 : 3;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) main();
