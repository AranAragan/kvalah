import {createHash, createPublicKey, verify, X509Certificate} from "node:crypto";
import {lstatSync} from "node:fs";
import {isDeepStrictEqual} from "node:util";
import {checkTranscript} from "./receipts.mjs";
import {generation, peerRoles} from "./session-readiness.mjs";
import {assertVerifiedCudaUse} from "./short-transition.mjs";

const size = 3072;
const zero = "0".repeat(64);
const digest = value => typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
const count = value => Number.isSafeInteger(value) && value >= 0;
const sha = bytes => createHash("sha256").update(bytes).digest("hex");
const check = (test, reason) => { if (!test) throw Error(reason); };
const json = bytes => JSON.parse(bytes.toString("utf8"));

function binary(value, maximum) {
  check(typeof value === "string" && value.length <= Math.ceil(maximum / 3) * 4,
    "traffic evidence size");
  const bytes = Buffer.from(value, "base64");
  check(bytes.length > 0 && bytes.length <= maximum && bytes.toString("base64") === value,
    "traffic evidence encoding");
  return bytes;
}

export function readTrafficTranscript(raw, role, pin, bodyDirectory) {
  check(peerRoles.includes(role) && digest(pin), "traffic role or pin");
  const stat = lstatSync(bodyDirectory);
  check(stat.isDirectory() && !stat.isSymbolicLink(), "fragment directory type");
  const messages = raw.toString("utf8").trimEnd().split(/\r?\n/u).map(line => JSON.parse(line));
  check(messages.length >= 3 && messages.at(-1).op === "X" && messages.at(-1).id === zero,
    "traffic requires terminal signed X");
  const reads = messages.slice(1,-1);
  check(reads.every(row => row.op === "G" && row.status === 1 && digest(row.id)),
    "expected signed fragment reads");
  const verified = checkTranscript(messages,pin,bodyDirectory);
  return {role,pin,reads,binding:verified.binding,tls:verified.tls};
}

function verifiedPageSeal(application, anchor, accepted) {
  const raw = binary(application.page_seal,128*1024);
  const {receipt,signature} = json(raw);
  const leaf = binary(application.broker_leaf,2048);
  const cert = new X509Certificate(leaf);
  check(sha(leaf) === anchor.broker_pin && cert.raw.equals(leaf) &&
    cert.publicKey.asymmetricKeyDetails?.namedCurve === "prime256v1", "traffic broker pin");
  check(Array.isArray(signature) && signature.length > 0 && signature.length <= 72 &&
    signature.every(byte => count(byte) && byte <= 255) &&
    verify("sha256",Buffer.concat([Buffer.from("Kvalah-MT01-short-page/v1\0"),
      Buffer.from(JSON.stringify(receipt))]),cert.publicKey,Buffer.from(signature)), "traffic page signature");
  check(sha(raw) === accepted.page_seal && receipt.broker === true &&
    receipt.generation === anchor.generation && receipt.route === anchor.route &&
    receipt.selection === accepted.binding.selection, "traffic page scope");
  return receipt;
}

function verifiedCuda(accepted, proof, anchor) {
  const mode = accepted.binding.selection;
  const expected = mode === "score-short-cache-v1" ? "kvalah.mt013.cache-qualification-accepted/1"
    : "kvalah.mt012.short-accepted/1";
  const {session,pid,frames,rows,terminal} = accepted.scored;
  check(["score-short-four","score-short-cache-v1"].includes(mode) && accepted.format === expected &&
    count(accepted.accepted_at) && session === anchor.session && count(pid) && pid > 0 &&
    frames.length === 5 && rows.length === 3 && terminal.steps === 3 && terminal.pid === pid &&
    terminal.frozen === true, "traffic accepted short result");
  const leaf = binary(anchor.frame_key,32);
  check(leaf.length === 32,"traffic scoring key");
  const key = createPublicKey({key:Buffer.concat([Buffer.from("302a300506032b6570032100","hex"),leaf]),
    format:"der",type:"spki"});
  let lastKernelEnd = 0n;
  for (const [seq,frame] of frames.entries()) {
    const payload = binary(frame.receipt,16384);
    const signature = binary(frame.signature,64);
    check(frame.key === anchor.frame_key && verify(null,payload,key,signature), "traffic CUDA frame signature");
    const message = json(payload);
    const envelope = message.payload;
    check(message.session === session && envelope.seq === seq && envelope.role === "evaluate",
      "traffic CUDA frame sequence or session");
    const data = envelope.data;
    if (seq === 0) {
      check(data.pid === pid && data.data?.container === true, "traffic CUDA startup");
    } else if (seq === 4) {
      check(isDeepStrictEqual(data.terminal,terminal), "traffic CUDA terminal");
    } else {
      check(data.pid === pid && isDeepStrictEqual(data.data,rows[seq-1]), "traffic CUDA accepted row");
      const row = data.data;
      check(/^\d{1,20}$/u.test(row.kernel_started_ns) && /^\d{1,20}$/u.test(row.kernel_finished_ns),
        "traffic CUDA timing");
      const start = BigInt(row.kernel_started_ns);
      const end = BigInt(row.kernel_finished_ns);
      check(lastKernelEnd <= start && start < end, "traffic CUDA timing order");
      lastKernelEnd = end;
      assertVerifiedCudaUse(proof,anchor.generation,3,seq-1,row,mode);
    }
  }
}

function verifiedPositions(proof, encodedPages, transcripts, generationValue) {
  check(Array.isArray(encodedPages) && encodedPages.length === 3 && proof.pages.length === 3,
    "traffic requires three consumed pages");
  const covered = new Map(peerRoles.map(role => [role,new Set()]));
  const peerRuns = new Map();
  for (const [i,page] of proof.pages.entries()) {
    const body = binary(encodedPages[i],192*size);
    check(body.length === page.bytes && sha(body) === page.row_digest &&
      body.length === page.positions.length*size, "traffic consumed page bytes");
    const withinPage = new Map();
    for (const [index,entry] of page.positions.entries()) {
      const {position,role,object,read} = entry;
      check(position === index && sha(body.subarray(index*size,(index+1)*size)) === object &&
        read.object === object, "traffic position bytes");
      if (role === "msi") {
        check(read.local_verified === true,"traffic MSI provenance");
        continue;
      }
      const transcript = transcripts[role];
      check(transcript && read.generation === generationValue && read.binding === transcript.binding &&
        count(read.sequence) && transcript.reads[read.sequence]?.id === object &&
        typeof read.run === "string" && /^[0-9a-f]{16}$/.test(read.run),
      "traffic position does not refer to its own signed G");
      if (!peerRuns.has(role)) peerRuns.set(role,read.run);
      check(peerRuns.get(role) === read.run,"traffic provider run changed");
      const distinct = covered.get(role);
      const key = role + ":" + object;
      if (withinPage.has(key)) {
        check(isDeepStrictEqual(withinPage.get(key),read),"traffic repeated position changed its G");
        continue;
      }
      const reused = distinct.has(read.sequence);
      check(proof.selection === "score-short-cache-v1" ? read.cache_hit === reused :
        !reused && read.cache_hit === undefined,"traffic cache provenance");
      check(reused || read.sequence === distinct.size,"traffic signed G applied out of order");
      distinct.add(read.sequence);
      withinPage.set(key,read);
    }
  }
  check(peerRoles.every(role => covered.get(role).size === transcripts[role].reads.length),
    "traffic signed G missing a consumed page position");
}

export function verifyTrafficApplication(app, run, anchor, transcripts) {
  check(generation(anchor?.generation) && digest(anchor.route) &&
    digest(anchor.broker_pin) && digest(anchor.accepted_sha256) && digest(anchor.settlement_sha256) &&
    typeof anchor.session === "string" && anchor.session.length > 0, "traffic qualification anchors");
  check(peerRoles.every(role => transcripts[role]?.role === role && transcripts[role].pin === run.partnerPins[role]) &&
    new Set(peerRoles.map(role => transcripts[role].binding)).size === peerRoles.length,
  "traffic provider identities");
  const acceptedRaw = binary(app.accepted,32768);
  check(sha(acceptedRaw) === anchor.accepted_sha256,"traffic accepted result pin");
  const accepted = json(acceptedRaw);
  check(accepted.binding.generation === anchor.generation && accepted.binding.route === anchor.route &&
    accepted.binding.desktop === run.desktop &&
    peerRoles.every(role => accepted.binding.peers[role] === run.partnerPins[role]),"traffic accepted result binding");
  const proof = verifiedPageSeal(app,anchor,accepted);
  verifiedCuda(accepted,proof,anchor);
  verifiedPositions(proof,app.pages,transcripts,anchor.generation);

  const raw = binary(app.settled,65536);
  check(sha(raw) === anchor.settlement_sha256, "traffic independent settlement pin");
  const settled = json(raw);
  check(settled.owner === null && settled.fence === null && settled.budget_pending === null,
    "traffic unsettled ownership");
  const directions = Object.fromEntries(peerRoles.map(role => {
    const transcript = transcripts[role];
    const meter = settled.traffic.operations["short/"+anchor.generation+"/"+role];
    const charged = transcript.tls[0] + transcript.tls[1];
    check(count(charged) && charged <= meter?.reserved && meter.settled === charged,
      "traffic signed terminal does not reconcile against the released quota");
    return [role,{reads:transcript.reads.length,tls_rx:transcript.tls[0],tls_tx:transcript.tls[1]}];
  }));
  return {proof,directions};
}

export function verifyTrafficEvidence(document, run, anchor, transcripts) {
  check(document?.rows_scored === 3, "traffic requires three scored rows");
  const {proof,directions} = verifyTrafficApplication(document.application,run,anchor,transcripts);
  const raw = binary(document.application.timeline,8192);
  check(sha(raw) === anchor.timeline_sha256, "traffic independent timeline pin");
  const timeline = json(raw);
  check(timeline.generation === anchor.generation && timeline.route === anchor.route &&
    Array.isArray(timeline.roles) && timeline.roles.length === peerRoles.length &&
    Array.isArray(document.shared_probe) && document.shared_probe.length === peerRoles.length,
  "traffic peer samples or timeline scope");
  const shared_probe = peerRoles.map(role => {
    const rows = document.shared_probe.filter(row => row.role === role);
    const row = rows[0];
    const position = proof.pages[row?.page]?.positions[row?.position];
    const transcript = transcripts[role];
    check(rows.length === 1 && row.pin === transcript.pin && count(row.page) && count(row.position) &&
      position?.role === role && row.use_digest === position.object,
    "traffic claimed use does not match the witnessed signed G position");
    const witnesses = timeline.roles.filter(record => record.role === role);
    const witness = witnesses[0];
    const fields = ["received_at_ms","use_at_ms","terminal_ms","release_ms"];
    const times = fields.map(field => row[field]);
    check(witnesses.length === 1 && witness.page === row.page && witness.position === row.position &&
      witness.binding === transcript.binding && witness.sequence === position.read.sequence &&
      fields.every(field => witness[field] === row[field]) && times.every(count) &&
      times.every((time,i) => i===0 || times[i-1] <= time), "traffic observation order or scope");
    return {...row,verified_fragment:position.object,verified_uses:directions[role].reads};
  });
  return {scope:document.scope,rows_scored:3,shared_probe};
}
