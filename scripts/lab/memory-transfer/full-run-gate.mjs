// The decision file is output only. Evidence is pinned by the authorized route.
import {createHash} from "node:crypto";
import {lstatSync, readFileSync, writeFileSync} from "node:fs";
import {join} from "node:path";
import {readTrafficTranscript, verifyTrafficEvidence} from "./traffic-evidence.mjs";
import {checkCurrentSession, generation, peerRoles as roles} from "./session-readiness.mjs";
import {assessUiEvidence} from "./ui-evidence.mjs";

const protocolDigest = "057df68f3a00023da813abe16a644f265abcc87633069a37894a9f7ee4b66bff";
const targetDigest = "8cc93096b735177e6226dc308bd52623e30cef194ea739e52e855f3f257375e5";
const phases = ["before-owner", "before-first-byte", "partial-frame", "isolated-loading", "executing"];
export const expectedJobNames = Object.freeze(Object.entries({
  ".github/workflows/offload-native.yml": [
    "offload (ubuntu-24.04)", "offload (macos-26)", "offload (windows-2025)",
  ],
  ".github/workflows/ci.yml": [
    "FP32 PyTorch and MLX parity (macOS ARM64 CPU)", "Compute CPU integration",
    "Test (Node 24)", "Test (Node 22)", "macOS ARM64 packaging and self-update smoke",
    "Packaging smoke build (Linux, unpacked)",
  ],
  ".github/workflows/workspace-cutover.yml": [
    "verify (ubuntu-24.04)", "verify (windows-2025)", "verify (macos-26)",
  ],
  ".github/workflows/rust01.yml": [
    "Darwin ARM64 RPC with CPU-only llama.cpp", "Native aarch64-apple-darwin",
    "Native x86_64-unknown-linux-gnu", "Native x86_64-pc-windows-msvc", "dependencies",
    "Windows x64 Rust 1.89.0 build and tests", "fuzz",
  ],
}).flatMap(([workflow,names])=>names.map(name=>workflow+"/"+name)));
const expectedJobs = new Set(expectedJobNames);
export const sources = [
  "build", "protocol", "isolation", "traffic", "quality", "quota", "stop", "ui",
  "compatibility", "ci",
];
const sha = data => createHash("sha256").update(data).digest("hex");
const digest = value => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
const gitId = value => typeof value === "string" && /^[a-f0-9]{40}$/.test(value);
const count = value => Number.isSafeInteger(value) && value >= 0;
const timeOrder = values => values.every((value,i) => count(value) && (!i || value >= values[i-1]));

function scoped(doc, run) {
  return doc.scope?.commit === run.commit && doc.scope?.tree === run.tree &&
    doc.scope?.desktop === run.desktop && doc.scope?.helper === run.helper &&
    doc.scope?.protocol === protocolDigest;
}

export function checkReadiness(files, run) {
  const problems = [];
  const rules = {
    build(d) {
      return gitId(run.commit) && gitId(run.tree) && digest(run.desktop) && digest(run.helper) &&
        digest(d.android_apk) && digest(d.android_native) && digest(d.cargo_lock) && scoped(d, run) &&
        roles.every(role => digest(d.peer_binaries?.[role]) && digest(d.peer_pins?.[role]) &&
          d.peer_pins[role] === run.partnerPins?.[role]);
    },
    protocol(d) {
      return d.digest === protocolDigest;
    },
    isolation(d) {
      const helpers = d.processes.filter(p=>p.role==="read-helper");
      return scoped(d,run) && d.processes.length === roles.length + 2 &&
        new Set(d.processes.map(p=>p.pid)).size === d.processes.length &&
        ["broker", "cuda"].every(role=>d.processes.filter(p=>p.role===role&&p.peer===undefined).length===1) &&
        helpers.length === roles.length &&
        roles.every(peer=>helpers.some(p=>p.peer===peer && p.binary===run.helper &&
          digest(run.partnerPins?.[peer]) && p.read_fragment.peer_pin===run.partnerPins[peer])) &&
        d.processes.every(p => {
          return count(p.pid) && p.pid > 0 && count(p.parent_pid) && p.parent_pid > 0 &&
            digest(p.binary) && p.token === "AppContainer" && p.unlisted_handles === 0 &&
            p.read_fragment?.pid === p.pid && p.read_fragment.bytes === 3072 && digest(p.read_fragment.sha256) &&
            ["full_source", "alternate_path", "unrelated_file", "wrong_fragment"].every(key => {
              const denial = p.denied[key];
              return denial.pid === p.pid && ((denial.source === "win32" && denial.code === 5) ||
                (denial.source === "python_errno" && denial.code === 13));
            }) &&
            timeOrder([p.started_ms,p.read_fragment.at_ms,p.exited_ms,p.empty_job_ms]);
        });
    },
    traffic(d) {
      return scoped(d,run) && d.shared_probe?.length === 3 && d.rows_scored < 128 &&
        roles.every(role => {
          const r = d.shared_probe.find(p => p.role === role);
          return r?.pin === run.partnerPins[role] && r.verified_uses > 0 &&
            r.use_digest === r.verified_fragment && r.use_at_ms >= r.received_at_ms &&
            r.terminal_ms >= r.use_at_ms && r.release_ms >= r.terminal_ms;
        });
    },
    quality(d) {
      return d.target_sha256 === targetDigest && d.questions === 128 &&
        d.status === "QUALITY_GAIN_NOT_DEMONSTRATED" && d.leave_one_out_same_choice === 128 &&
        d.cross_half_same_choice.join(",") === "64,64" &&
        ["exactlocal","exactresume"].every(name => d.archived_trials[name].score_values_exact === 512 &&
          d.archived_trials[name].pages_exact === 128) &&
        d.short_check?.commit === run.commit && d.short_check.action === "score-short" &&
        d.short_check.rows === 1 && d.short_check.matched_values === 4 &&
        d.short_check.matched_pages === 1 && digest(d.short_check.page);
    },
    quota(d) {
      return scoped(d,run) && ["forward-roll","backward-day","restart","lot-rejected","duplicate-receipt"].every(kind => {
        const row = d.samples.find(sample=>sample.event===kind);
        return row && count(row.before) && count(row.after) && count(row.bound) &&
          row.before <= row.bound && row.after <= row.bound &&
          (kind === "forward-roll" ? row.open_before === row.open_after && row.day_after > row.day_before :
            kind === "restart" || kind === "duplicate-receipt" ? row.before === row.after :
            row.before === row.after && row.denied_bytes === 0);
      });
    },
    stop(d) {
      return scoped(d,run) && d.attempts.length === phases.length &&
        new Set(d.attempts.map(attempt => attempt.generation)).size === phases.length && phases.every(phase => {
        const e = d.attempts.find(attempt=>attempt.phase===phase);
        return e && generation(e.generation) && generation(e.next_generation) &&
          e.generation === e.terminal_generation && e.next_generation !== e.generation &&
          e.stop_exit === 0 && e.result_commits === 0 &&
          (phase !== "executing" || e.kernel_at_ms < e.stop_ms && e.kernel_done_ms > e.stop_ms) &&
          timeOrder([e.phase_ms,e.stop_ms,e.ack_ms,e.terminal_ms,e.quiescent_ms,e.settled_ms,e.release_ms,e.readmit_ms]);
      });
    },
    ui(d) {
      return scoped(d,run) && assessUiEvidence(d).accepted;
    },
    compatibility(d) {
      return scoped(d,run) && gitId(d.parent_mt) && gitId(d.parent_ne) && gitId(d.test_tree) &&
        d.platforms.join(",") === "linux-x64,macos-arm64,windows-x64" &&
        d.fixture?.signed_inputs > 0 && d.fixture?.terminal_exit === 0 &&
        d.fixture?.corrupt_copy_exit > 0;
    },
    ci(d) {
      return scoped(d,run) && d.jobs.length === expectedJobs.size &&
        new Set(d.jobs.map(job=>job.workflow+"/"+job.name)).size === expectedJobs.size &&
        new Set(d.jobs.map(job=>job.id)).size === expectedJobs.size &&
        d.jobs.every(job => expectedJobs.has(job.workflow+"/"+job.name) &&
          job.conclusion === "success" && job.head_sha === run.commit &&
          job.checkout_sha === run.commit && job.checkout_tree === run.tree && count(job.id) && job.id > 0);
    }
  };
  for (const source of sources) {
    try {
      if (!files[source] || !rules[source](files[source])) problems.push(source);
    } catch {
      problems.push(source);
    }
  }
  return problems;
}

function checkedFile(path,pin) {
  const stat=lstatSync(path);
  if(!digest(pin)||!stat.isFile()||stat.isSymbolicLink()||stat.size>8*1024*1024)throw Error("gate evidence path");
  const bytes=readFileSync(path);
  if(sha(bytes)!==pin)throw Error("gate evidence digest");
  return bytes;
}

export function requiresFullGate(mode,n) {
  return typeof mode === "string" && mode.startsWith("score-") && n >= 128;
}

export function assessFullReadiness({profile, routePin, approved, authority, packet}, now) {
  const evidenceDir=join(profile,"full-run-evidence");
  const files={};
  const reasons=[];
  let index, run={};
  try {
    authority.validate();
    const route = JSON.parse(checkedFile(join(profile,"route.json"), routePin));
    index=JSON.parse(checkedFile(join(evidenceDir,"INDEX.json"),route.full_run_evidence_sha256));
    if(index.schema!==2||Object.hasOwn(index,"generation")||Object.hasOwn(index,"profile_binding")||
      authority.route!==routePin||authority.desktop!==approved||authority.action!==packet.mode||
      authority.rows!==packet.n||authority.input!==packet.files["rows.json"])throw Error("gate scope");
    const launcher = authority.campaign_launcher;
    const helper=route.broker ? launcher?.helper : sha(readFileSync(route.app));
    if(!digest(helper) || helper!==(route.broker?.helper ?? route.client_sha256) ||
      index.helper!==helper || index.desktop!==approved)throw Error("gate build");
    run={commit:index.commit,tree:index.tree,desktop:approved,helper,
      partnerPins:Object.fromEntries(roles.map(role=>[role,route.peers?.[role]?.peer ?? route[role]?.pin])),
      peerBudgets:launcher?.planned_wire_bytes ?? route.planned_wire_bytes,
      peerReadGrants:launcher?.read_grants ?? route.planned_read_grants};
    for(const name of sources) {
      try {
        const bytes=checkedFile(join(evidenceDir,name+".json"),index.files[name]);
        files[name]=name==="protocol"?{digest:sha(bytes)}:JSON.parse(bytes);
      } catch {
        // Each omitted or mismatched source is rejected below.
      }
    }
    if (files.traffic) {
      const document = files.traffic;
      delete files.traffic;
      try {
        const transcripts = Object.fromEntries(roles.map(role => {
          const raw = checkedFile(join(evidenceDir,role+".ndjson"),index.files[role]);
          return [role,readTrafficTranscript(raw,role,run.partnerPins[role],join(evidenceDir,role))];
        }));
        // The native launcher attests the independently approved index that
        // pins this recorded qualification and the enrolled production builds.
        files.traffic = verifyTrafficEvidence(document,run,files.build?.traffic_probe,transcripts);
      } catch {
        // A report cannot supply its own verified use or make a failed source complete.
      }
    }
  } catch {
    reasons.push("scope_or_signed_transcript");
  }
  reasons.push(...checkReadiness(files,run));
  try {
    const path = join(profile, "session-readiness.json");
    const stat = lstatSync(path);
    if (!stat.isFile() || stat.isSymbolicLink() || stat.size > 65536) throw Error("current evidence path");
    checkCurrentSession(JSON.parse(readFileSync(path)), authority, run, files.build, now ?? Date.now());
  } catch {
    reasons.push("current_session");
  }
  return {candidate:run.commit??null,generation:authority?.generation??null,reasons};
}

export function requireFullRun(options) {
  const {candidate,generation,reasons} = assessFullReadiness(options);
  // Only the native authority can attest to the launcher used by its run entry point.
  if (options.authority?.launcher_denial !== null) reasons.push("isolated_distributed_launcher_unavailable");
  const decision={schema:2,FULL_RUN_ALLOWED:reasons.length===0,candidate,generation,reasons};
  const {profile} = options;
  writeFileSync(join(profile,"FULL-RUN-GATE.json"),JSON.stringify(decision,null,2)+"\n",{flag:"wx"});
  if(!decision.FULL_RUN_ALLOWED)throw Error("FULL_RUN_ALLOWED=false: "+reasons.join(", "));
}

export function requireShortRun({authority, packet, routePin, approved}) {
  if (!authority || authority.action !== "score-short" || authority.rows !== 1 ||
    authority.input !== packet.files["rows.json"] || authority.route !== routePin ||
    authority.desktop !== approved || authority.launcher_denial !== null) {
    throw Error("short run requires an enrolled one-row packet and the isolated launcher");
  }
  authority.validate();
}
