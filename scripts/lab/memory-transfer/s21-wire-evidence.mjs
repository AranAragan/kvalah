// Read-only verification of a terminal Android transport observation.
import {createHash, verify, X509Certificate} from "node:crypto";

const sha=raw=>createHash("sha256").update(raw).digest("hex");
const hex=value=>typeof value==="string" && /^[a-f0-9]{64}$/u.test(value);
const count=value=>Number.isSafeInteger(value) && value>=0;
const domain=Buffer.from("KVALAH/MT013/android-wire-trace/1\0");
const stages=["tls_identity","tls_server_config","bind","listening","tcp_connected","tls_authenticated","exporter_bound"];
const check=(test, reason)=>{if(!test)throw Error(reason);};

function decode(value, limit) {
  check(typeof value==="string" && value.length<=Math.ceil(limit/3)*4, "wire receipt field size");
  const raw=Buffer.from(value,"base64");
  check(raw.length>0 && raw.length<=limit && raw.toString("base64")===value, "wire receipt field encoding");
  return raw;
}

export function verifyS21WireOutcome(outcome, expected) {
  check(typeof expected.run==="string" && /^[a-f0-9]{16}$/u.test(expected.run) &&
    hex(expected.pin) && hex(expected.subject) && count(expected.reservation) && expected.reservation>0,
  "wire receipt trusted scope");
  check(outcome?.run===expected.run && ["terminal","stopped"].includes(outcome.event) &&
    outcome.wire_reserved===expected.reservation, "wire outcome run or reservation");
  const seal=outcome.native_wire_receipt;
  check(seal, "wire receipt unavailable");
  const leaf=decode(seal.leaf,2048);
  const raw=decode(seal.payload,4096);
  const signature=decode(seal.signature,72);
  const cert=new X509Certificate(leaf);
  check(sha(leaf)===expected.pin && cert.raw.equals(leaf) &&
    cert.publicKey.asymmetricKeyDetails?.namedCurve==="prime256v1" &&
    verify("sha256",Buffer.concat([domain,raw]),cert.publicKey,signature), "wire receipt pin or signature");
  const row=JSON.parse(raw);
  check(row.schema===1 && row.run===expected.run && row.subject===expected.subject &&
    row.reservation===expected.reservation, "wire receipt scope");
  check(count(row.pid) && row.pid>0 && count(row.started_at_ms) && row.started_at_ms>0 &&
    count(row.finished_elapsed_ms) && row.finished_elapsed_ms<=900000 && count(row.rejected_sources) &&
    Array.isArray(row.stages) && row.stages.length<=stages.length, "wire receipt clock or process");
  let last=0;
  for (const [i, stage] of row.stages.entries()) {
    check(Array.isArray(stage) && stage.length===2 && stage[0]===stages[i] &&
      count(stage[1]) && stage[1]>=last && stage[1]<=row.finished_elapsed_ms, "wire receipt stage order");
    last=stage[1];
  }
  const connected=row.stages.length>=5;
  const authenticated=row.stages.length>=6;
  check(count(row.tls_rx) && count(row.tls_tx) && count(row.tls_rx+row.tls_tx) &&
    row.tls_rx+row.tls_tx<=row.reservation && (!connected ? row.tls_rx+row.tls_tx===0 : true) &&
    (row.rejected_sources===0 || row.stages.length>=4) &&
    outcome.wire_measured===row.tls_rx+row.tls_tx, "wire receipt counters");
  check(typeof row.ok==="boolean" && (row.ok
    ? row.error===null && row.stages.length===stages.length && row.tls_rx>0 && row.tls_tx>0
    : typeof row.error?.kind==="string" && (row.error.os_error===null || Number.isSafeInteger(row.error.os_error))),
  "wire receipt result");
  check(outcome.event!=="terminal" || row.ok && outcome.exit===0, "wire outcome terminal");
  return {row,connected,authenticated};
}
