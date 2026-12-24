import assert from "node:assert/strict";
import {createHash, createPublicKey, verify} from "node:crypto";
import {generation} from "./session-readiness.mjs";

const denied = ["full_source", "alternate_path", "unrelated_file", "wrong_fragment"];
const keyPrefix = Buffer.from("302a300506032b6570032100", "hex");
const sha = bytes => createHash("sha256").update(bytes).digest("hex");
const hex64 = value => typeof value === "string" && /^[0-9a-f]{64}$/u.test(value);
const processId = value => Number.isSafeInteger(value) && value > 0 && value <= 0xffffffff;
const count = value => Number.isSafeInteger(value) && value >= 0;

export function assertCudaStartupIsolation(event, mode) {
  assert(processId(event?.pid) && event.index === 0 && event.mode === mode, "CUDA startup identity");
  assert(event.data?.container === true && event.data.capabilities === 0, "CUDA startup container");
  const entries = event.data.access_denials;
  assert(Array.isArray(entries) && entries.length === denied.length &&
    event.data.probes === entries.length, "CUDA startup denied object count");
  for (const [index, entry] of entries.entries()) {
    assert(entry?.role === denied[index] && entry.source === "win32" && entry.code === 5,
      "CUDA startup denied object");
  }
  return entries;
}

// The caller establishes these pins independently of acceptedBytes and jobBytes.
// This summarizes a completed short job and provides no execution authority.
export function collectShortCudaIsolation(acceptedBytes, jobBytes, expected) {
  assert(hex64(expected.accepted) && sha(acceptedBytes) === expected.accepted, "CUDA accepted result pin");
  assert(generation(expected.generation) && hex64(expected.desktop) && hex64(expected.route) &&
    hex64(expected.binary), "CUDA observation scope");
  const {binding, scored} = JSON.parse(acceptedBytes);
  assert.deepEqual([binding.generation, binding.desktop, binding.route, binding.selection],
    [expected.generation, expected.desktop, expected.route, expected.mode], "CUDA accepted scope");
  const rows = expected.mode === "score-short" ? 1 :
    ["score-short-four", "score-short-cache-v1"].includes(expected.mode) ? 3 : 0;
  assert(rows && scored.rows.length === rows && scored.frames.length === rows + 2, "CUDA frame count");
  assert(processId(scored.pid) && typeof scored.session === "string" && scored.session.length > 0,
    "CUDA frame identity");
  const key = Buffer.from(expected.frameKey, "base64");
  assert(key.length === 32 && key.toString("base64") === expected.frameKey, "CUDA frame key");
  const leaf = createPublicKey({key: Buffer.concat([keyPrefix, key]), type: "spki", format: "der"});

  let observedDenials;
  for (const [seq, frame] of scored.frames.entries()) {
    assert.equal(frame.key, expected.frameKey, "CUDA frame key pin");
    const raw = Buffer.from(frame.receipt, "base64");
    assert(verify(null, raw, leaf, Buffer.from(frame.signature, "base64")), "CUDA frame signature");
    const {session, payload} = JSON.parse(raw);
    assert.deepEqual([session, payload.seq, payload.role], [scored.session, seq, "evaluate"],
      "CUDA frame order or session");
    const event = payload.data;
    if (seq === 0) {
      assert.equal(event.pid, scored.pid, "CUDA startup PID");
      observedDenials = assertCudaStartupIsolation(event, expected.mode);
    } else if (seq <= rows) {
      assert.deepEqual([event.index, event.pid, event.mode], [seq, scored.pid, expected.mode],
        "CUDA score identity");
      assert.deepEqual(event.data, scored.rows[seq - 1], "CUDA signed score");
    } else {
      assert.deepEqual(event.terminal, scored.terminal, "CUDA signed terminal");
      assert(event.terminal.pid === scored.pid && event.terminal.steps === rows &&
        event.terminal.frozen === true, "CUDA terminal PID or row count");
    }
  }

  const records = jobBytes.toString("utf8").split(/\r?\n/u).filter(line => line.startsWith("{"))
    .map(line => JSON.parse(line));
  const starts = records.filter(record => Object.hasOwn(record, "short_cuda_job"));
  const ends = records.filter(record => Object.hasOwn(record, "short_cuda_job_empty"));
  assert(starts.length === 1 && ends.length === 1, "ambiguous CUDA job observation");
  const [launch] = starts;
  const [terminalJob] = ends;
  assert(launch.short_cuda_job === true && terminalJob.short_cuda_job_empty === true &&
    launch.pid === scored.pid && terminalJob.pid === scored.pid && processId(launch.parent) &&
    launch.parent !== scored.pid && launch.binary_sha256 === expected.binary &&
    typeof launch.creation_ticks === "string" && /^[1-9][0-9]{0,19}$/u.test(launch.creation_ticks) &&
    count(launch.cpu_pct) && launch.cpu_pct > 0 && launch.cpu_pct <= 25 &&
    launch.memory_limit_bytes === 4 * 2 ** 30 &&
    launch.job_member_limit === 1 && launch.handles === 0 && launch.child_process_policy === "restricted",
  "CUDA job identity or isolation");
  assert(terminalJob.members === 0 && records.indexOf(launch) < records.indexOf(terminalJob),
    "CUDA job order or release");
  for (const entry of records.filter(record => record.pid === scored.pid && Object.hasOwn(record, "denials"))) {
    assert.deepEqual(entry.denials, observedDenials, "conflicting CUDA denials");
  }
  const reads = records.filter(record => Object.hasOwn(record, "short_cuda_io"));
  const hasReadEvidence = reads.length !== 0 || scored.rows.some(row => Object.hasOwn(row, "fragment_read"));
  let fragmentReads = [];
  if (hasReadEvidence) {
    assert(reads.length === rows && generation(launch.observed_ns) && generation(terminalJob.observed_ns) &&
      count(launch.process_read_bytes), "incomplete CUDA observation window");
    let previousBytes = launch.process_read_bytes;
    let previousTick = BigInt(launch.observed_ns);
    fragmentReads = reads.map((observation, index) => {
      const row = scored.rows[index];
      const fragment = row.fragment_read;
      assert(fragment?.position === 0 && fragment.offset === 0 && fragment.bytes === 3072 &&
        hex64(fragment.sha256) && observation.short_cuda_io === true &&
        observation.pid === scored.pid && observation.index === index + 1 &&
        count(row.read_bytes) && row.read_bytes >= 3072 && count(observation.bytes_after) &&
        observation.bytes_before === previousBytes && observation.bytes_after - previousBytes >= row.read_bytes,
      "CUDA process I/O or fragment mismatch");
      const times = [fragment.started_ns, fragment.finished_ns, row.kernel_started_ns,
        row.kernel_finished_ns, observation.observed_ns];
      assert(times.every(generation), "CUDA observation clock");
      const [readStart,readEnd,kernelStart,kernelEnd,observed] = times.map(BigInt);
      assert(previousTick <= readStart && readStart <= readEnd && readEnd <= kernelStart &&
        kernelStart < kernelEnd && kernelEnd <= observed && observed <= BigInt(terminalJob.observed_ns) &&
        records.indexOf(launch) < records.indexOf(observation) && records.indexOf(observation) < records.indexOf(terminalJob),
      "CUDA fragment timing outside its job");
      previousBytes = observation.bytes_after;
      previousTick = observed;
      return {pid:scored.pid, row:index, page_sha256:row.digest, ...fragment,
        kernel_started_ns:row.kernel_started_ns, kernel_finished_ns:row.kernel_finished_ns,
        process_io:observation};
    });
  }
  return {
    pid: scored.pid,
    parent: launch.parent,
    session: scored.session,
    generation: binding.generation,
    image_sha256: launch.binary_sha256,
    creation_ticks: launch.creation_ticks,
    observed_access_denials: [observedDenials],
    fragment_reads: fragmentReads,
    frames_verified: scored.frames.length,
    terminal_job: terminalJob,
    accepted_sha256: expected.accepted,
    observer_sha256: sha(jobBytes),
  };
}
