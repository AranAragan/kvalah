import assert from "node:assert/strict";
import {createHash, generateKeyPairSync, sign} from "node:crypto";
import {existsSync,mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync} from "node:fs";
import {tmpdir} from "node:os";
import {dirname, join, resolve} from "node:path";
import {spawnSync} from "node:child_process";
import test from "node:test";
import {fileURLToPath} from "node:url";
import {assessFullReadiness, checkReadiness, expectedJobNames, requireFullRun, requiresFullGate, sources} from "./full-run-gate.mjs";
import {approvalPayload, checkApproval, inspectEvidence} from "./evidence-intake.mjs";
import {generation, peerRoles, sessionScope} from "./session-readiness.mjs";
import {assessUiEvidence} from "./ui-evidence.mjs";
import {verifyS21WireOutcome} from "./s21-wire-evidence.mjs";
import {begin, readGrantProof} from "./stream.mjs";

test("old permission file cannot authorize a current launch", () => {
  const profile = mkdtempSync(join(tmpdir(),"mt01-gate-"));
  try {
    const path=join(profile,"FULL-RUN-GATE.json");
    writeFileSync(path,'{"FULL_RUN_ALLOWED":true}');
    assert.throws(()=> requireFullRun({profile}));
    assert.deepEqual(readFileSync(path,"utf8"),'{"FULL_RUN_ALLOWED":true}');
  } finally {
    rmSync(profile,{recursive:true,force:true});
  }
});

test("full local scoring is rejected before starting the native process", () => {
  const profile=mkdtempSync(join(tmpdir(),"mt01-gate-"));
  try {
    const config=Buffer.from('{"packet":{"mode":"score-local","n":128}}');
    const executable=Buffer.from("the native process must not start");
    const sha=b=>createHash("sha256").update(b).digest("hex");
    const bin=join(profile,"unstartable.exe");
    writeFileSync(bin,executable);
    writeFileSync(join(profile,"memory.json"),config);
    const script=fileURLToPath(new URL("./frames.mjs",import.meta.url));
    const result=spawnSync(process.execPath,[script,bin,profile,sha(executable),sha(config)],{encoding:"utf8"});
    assert.notEqual(result.status,0);
    assert.match(result.stderr,/FULL_RUN_ALLOWED=false/);
    const decision=JSON.parse(readFileSync(join(profile,"FULL-RUN-GATE.json")));
    assert.equal(decision.FULL_RUN_ALLOWED,false);
    assert.equal(readFileSync(join(profile,"frames.ndjson"),"utf8").includes("native-launch"),false);
  } finally {
    rmSync(profile,{recursive:true,force:true});
  }
});

test("small diagnostic packet sizes and non-scoring operations do not claim a full trial", () => {
  for(const mode of ["score-local","score-three","score-four","score-donor","score-target","score-drop"]){
    assert.ok(requiresFullGate(mode,128));
    assert.ok(requiresFullGate(mode,129));
  }
  assert.equal(requiresFullGate("score-local",1),false);
  assert.equal(requiresFullGate("fit",256),false);
});

const git = x => x.repeat(40);
const sum = x => x.repeat(64);
const run = {commit:git("a"),tree:git("b"),desktop:sum("c"),helper:sum("d")};
const bound = {...run,protocol:"057df68f3a00023da813abe16a644f265abcc87633069a37894a9f7ee4b66bff"};

test("the checked build must match the launched binary and tree", () => {
  const peerPins = {mac:sum("4"),rog:sum("5"),s21:sum("6")};
  const build={scope:bound,android_apk:sum("e"),android_native:sum("f"),cargo_lock:sum("a"),
    peer_binaries:peerBinaries,peer_pins:peerPins};
  const candidate = {...run, partnerPins:peerPins};
  assert.ok(!checkReadiness({build},candidate).includes("build"));
  assert.ok(checkReadiness({build},{...candidate,helper:sum("a")}).includes("build"));
  assert.ok(checkReadiness({build},{...candidate,tree:git("e")}).includes("build"));
  assert.ok(checkReadiness({build},{...candidate,partnerPins:{...peerPins,s21:sum("3")}}).includes("build"));
});

function stopAttempts() {
  return ["before-owner","before-first-byte","partial-frame","isolated-loading","executing"]
    .map((phase,index)=>{
      const attempt = (18446744073709551615n - BigInt(index)).toString();
      return {phase,generation:attempt,terminal_generation:attempt,next_generation:String(3+index),
        stop_exit:0,result_commits:0,phase_ms:1,kernel_at_ms:2,stop_ms:3,ack_ms:4,kernel_done_ms:5,terminal_ms:6,
        quiescent_ms:7,settled_ms:8,release_ms:9,readmit_ms:10};
    });
}

test("Stop proof requires each observed phase and a matching terminal generation", () => {
  const attempts = stopAttempts();
  const check = rows => checkReadiness({stop:{scope:bound,attempts:rows}},run).includes("stop");
  assert.equal(check(attempts),false);
  for(const phase of attempts.map(e=>e.phase))assert.equal(check(attempts.filter(e=>e.phase!==phase)),true);
  assert.equal(check(attempts.map(e=>({...e,terminal_generation:4}))),true);
  assert.equal(check(attempts.map(e=>({...e,kernel_done_ms:3}))),true);
  assert.equal(check(attempts.map(e=>({...e,generation:"9",terminal_generation:"9"}))),true);
  assert.equal(check([...attempts,attempts[0]]),true);
});

function uiFixture(scope) {
  const pid = 77;
  const generation = "19";
  const session = "software-observation-fixture";
  const windows = ["before","before-repeat","under-load","after"].map((state,number)=>{
    const start_ms = 10_000 * number;
    const events = Array.from({length:40},(_,seq)=>{
      const scheduled_ms = start_ms + seq * 250;
      return {seq,pid,generation,session,action:["edit","panel","scroll"][seq%3],lost:false,
        scheduled_ms,ingress_ms:scheduled_ms+1,handler_ms:scheduled_ms+2,dom_ms:scheduled_ms+3,
        render_ms:scheduled_ms+4,render_observation:"presentation_feedback"};
    });
    return {state,start_ms,events,duration_ms:10_000,step_ms:250,clock_error_ms:0.25,scheduled_events:40};
  });
  return {scope,window_pid:pid,generation,session,windows,work:{pid:78,generation,session,
    kernel_intervals:[{start_ms:20_000.5,end_ms:29_999.5}]},
  stop_probe:{pid,generation:"20",session:"separate-stop-fixture",action:"stop",dispatched:true,ack_generation:"20",
    result_commits:0,ingress_ms:1,handler_ms:2,dom_ms:3,render_ms:4,render_observation:"presentation_feedback",
    ack_ms:5,terminal_ms:6,quiescent_ms:7,release_ms:8}};
}

test("UI proof rejects mismatched input, timing, phase and Stop evidence", () => {
  const good = uiFixture(bound);
  assert.ok(assessUiEvidence(good).accepted);
  for (const change of [
    doc=>{delete doc.windows[2].events[0].handler_ms;},
    doc=>{doc.windows[2].events[0].pid=78;},
    doc=>{doc.windows[2].events[0].lost=true;},
    doc=>{doc.windows[2].events.pop();},
    doc=>{doc.windows[2].events[0].render_observation="requestAnimationFrame";},
    doc=>{doc.work.kernel_intervals=[{start_ms:15_000,end_ms:19_000}];},
    doc=>{doc.work.kernel_intervals[0].start_ms=19_999;},
    doc=>{doc.work.kernel_intervals[0].end_ms=30_001;},
    doc=>{doc.work.kernel_intervals.push({start_ms:25_000,end_ms:29_999});},
    doc=>{doc.stop_probe.ack_generation="19";},
    doc=>{doc.stop_probe.release_ms=1;},
    doc=>{for (const row of doc.windows[2].events) row.render_ms+=35;},
  ]) {
    const damaged = structuredClone(good);
    change(damaged);
    assert.equal(assessUiEvidence(damaged).accepted,false);
    assert(checkReadiness({ui:damaged},run).includes("ui"));
  }
});

test("a measured 375 ms score does not cover a 10 s UI window", () => {
  const scope = {commit:run.commit,tree:run.tree,desktop:run.desktop,helper:run.helper,protocol:bound.protocol};
  const document = uiFixture(scope);
  const accepted = assessUiEvidence(document);
  assert.equal(accepted.accepted,true);
  assert.equal(accepted.under_load_coverage.contained,40);

  const start = document.windows.find(row => row.state === "under-load").start_ms;
  document.work.kernel_intervals = [{start_ms:start,end_ms:start+375}];
  const result = assessUiEvidence(document);
  assert.equal(result.accepted,false);
  assert.equal(result.under_load_coverage.contained,2);
  assert.equal(result.problems.filter(row => row.reason==="no measured overlap with CUDA scoring").length,38);
  assert.deepEqual(checkReadiness({ui:document},run).filter(name => name==="ui"),["ui"]);

  document.windows[2].events[0].render_observation = "animation_frame";
  assert(result.under_load_coverage.scheduled===40);
  assert.equal(assessUiEvidence(document).accepted,false);
});

const hash = bytes => createHash("sha256").update(bytes).digest("hex");
const peerBinaries = {mac:sum("1"),rog:sum("2"),s21:sum("3")};
const wireProtocol = "728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51";
const inputs = {
  "rows.json": "bbeefd6e3b5ea8522633db74af125df21a22221143e085db98a2de324beef1f1",
  "model.safetensors": "fdf756fa7fcbe7404d5c60e26bff1a0c8b8aa1f72ced49e7dd0210fe288fb7fe",
  "bank.json": "9f91b1da22d6cd07696a3bc454ef4743221af37b0e89fee609a0bceb58aa7681",
  "memory.safetensors": "37b02b12bbc0e5ea1d800ba11b4401410157fa962019114c8dfc7458ffec0c2b",
};
const json = obj => Buffer.from(JSON.stringify(obj));

function ephemeralIdentity() {
  const pair = generateKeyPairSync("ec", {namedCurve:"prime256v1"});
  const bytes = hex => Buffer.from(hex, "hex");
  function tagged(tag, ...values) {
    const data = Buffer.concat(values);
    const length = data.length < 128 ? [data.length] : data.length < 256 ? [0x81,data.length] :
      [0x82,data.length >> 8,data.length & 255];
    return Buffer.concat([Buffer.from([tag,...length]),data]);
  }
  const seq = (...x) => tagged(0x30,...x);
  const alg = bytes("300a06082a8648ce3d040302");
  const name = seq(tagged(0x31,seq(bytes("0603550403"),tagged(0x0c,Buffer.from("MT01 test")))));
  const tbs = seq(bytes("020101"),alg,name,
    seq(tagged(0x17,Buffer.from("250101000000Z")),tagged(0x17,Buffer.from("491231235959Z"))),
    name,pair.publicKey.export({format:"der",type:"spki"}));
  const der = seq(tbs,alg,tagged(3,bytes("00"),sign("sha256",tbs,pair.privateKey)));
  return {der,pin:hash(der),sign:message=>sign("sha256",message,pair.privateKey)};
}

function hostedCiFixture(evidence, scope, jobs, file) {
  const rules = JSON.parse(readFileSync(new URL("./hosted-ci-steps.json", import.meta.url)));
  const logs = join(evidence, "ci-logs");
  mkdirSync(logs);
  const runIds = new Map();
  const {commit, tree} = scope;
  const attempts = jobs.map(job => {
    const rule = rules.find(row => row.jobs.includes(job.name));
    const conditional = Object.entries(rule.conditional)
      .filter(([, jobs]) => jobs.includes(job.name)).map(([step]) => step);
    const steps = ["Run actions/checkout@fixture", ...rule.required, ...conditional]
      .map((label, index) => ({
        name: label === "upload-artifact" ? "Run actions/upload-artifact@fixture" : label,
        status: "completed", conclusion: "success", number: index + 1,
      }));
    if (!runIds.has(job.workflow)) runIds.set(job.workflow, runIds.size + 1);
    const lines = [
      "2026-12-22T22:22:51.2972807Z [command]/usr/bin/git log -1 --format=%H",
      "2026-12-22T22:22:51.2973503Z " + commit,
    ];
    const uploads = steps.filter(step => /^(Upload |Run actions\/upload-artifact@)/.test(step.name));
    for (const [offset] of uploads.entries()) {
      const id = job.id * 100 + offset + 1;
      lines.push("fixture-time SHA256 digest of uploaded artifact is " + hash(Buffer.from(String(id))));
      lines.push("fixture-time Artifact upload-" + id +
        " has been successfully uploaded! Final size is 1 bytes. Artifact ID is " + id);
    }
    const log = Buffer.from(lines.join("\n") + "\n");
    writeFileSync(join(logs, job.id + ".log"), log);
    return {
      ...job, run_id: runIds.get(job.workflow), run_attempt: 1, event: "pull_request",
      status: "completed", steps, log_sha256: hash(log), observations_before_first_step: false,
    };
  });
  const repository = "AranAragan/kvalah";
  const pr = 37;
  const ledger = json({commit, tree, latest: attempts, attempts});
  const checkout = json({repository, pr, head: commit, jobs: attempts.map(job => ({
    run: job.run_id, id: job.id, name: job.name, conclusion: job.conclusion,
    steps: job.steps.length, checkout: "observed checkout " + commit,
  }))});
  return {
    repository, pr, commit, tree,
    ledger_sha256: file("ci-ledger.json", ledger),
    independent_checkout_sha256: file("ci-checkouts.json", checkout),
  };
}

function qualityFixture(profile, scope, summary, file) {
  const rawCatalog = readFileSync(join(profile, "mt013-pages.json"));
  file("quality-catalog.json", rawCatalog);
  const first = JSON.parse(rawCatalog).pages[0];
  const reference = readFileSync(process.env.MT013_REFERENCE_FILE);
  const keyPair = generateKeyPairSync("ed25519");
  const frameKey = keyPair.publicKey.export({type:"spki",format:"der"})
    .subarray(-32).toString("base64");
  const generation = "40";
  const selection = "score-short";
  const route = hash("isolated quality fixture route");
  const pid = 63;
  const session = "isolated-score-zero";
  const access_denials = ["full_source", "alternate_path", "unrelated_file", "wrong_fragment"]
    .map(role => ({role, source:"win32", code:5}));
  const row = {
    row:0, source_index:0, row_hash:first.row, digest:first.sha256, hits:first.positions,
    read_bytes:first.positions*3072, compute_device:"cuda:0", page_tensor_device:"cuda:0",
    logits:JSON.parse(reference)[first.row].logits["score-local"],
  };
  const terminal = {pid, steps:1, frozen:true};
  const frames = [
    {pid, mode:selection, index:0, data:{container:true, capabilities:0, access_denials}},
    {pid, index:1, data:row},
    {terminal},
  ].map((data, seq) => {
    const payload = json({session, payload:{role:"evaluate", seq, data}});
    return {key:frameKey, receipt:payload.toString("base64"),
      signature:sign(null,payload,keyPair.privateKey).toString("base64")};
  });
  const referencePin = hash(reference);
  const accepted = json({
    format:"kvalah.mt012.short-accepted/1", accepted_at:1, reference:referencePin,
    binding:{desktop:scope.desktop, generation, selection, route, protocol:wireProtocol,
      input:"2060a6fafbf43a1ce7c0145463810776701f725aa85d72ae1dc3689979a052d5"},
    scored:{session, pid, rows:[row], terminal, frames},
  });
  summary.short_check.page = first.sha256;
  summary.primary = {receipt_sha256:file("quality-one-accepted.json", accepted),
    generation, selection, route, desktop:scope.desktop, reference:referencePin, frame_key:frameKey};
}

function fixture(t, desktopPath, variation = {}) {
  const native = variation.native;
  // Only the release-boundary test uses archived frozen bytes. All identities,
  // clocks and session grants in this fixture belong to the disposable test.
  const archivedRoot = native && resolve(process.env.MT013_ARCHIVED_TRAFFIC_ROOT);
  const recordedWarm = archivedRoot && join(archivedRoot,"warm-d38a8616a9764493");
  const recorded = recordedWarm && {
    proof:JSON.parse(readFileSync(join(recordedWarm,"profile-short-pages.json"))),
    accepted:JSON.parse(readFileSync(join(recordedWarm,"accepted-primary.json"))),
    bodies:[0,1,2].map(i=>readFileSync(join(recordedWarm,"received-private-page-"+i))),
    inbox:join(archivedRoot,"unsigned-intake-private"),
  };
  const base = resolve(tmpdir());
  const profile = native?.profile ?? mkdtempSync(join(base,"mt01-ready-"));
  if (!native) t.after(() => {
    assert.equal(dirname(profile),base);
    rmSync(profile,{recursive:true});
  });
  const evidence = join(profile,"full-run-evidence");
  mkdirSync(evidence);
  const protocol = join(profile,"PROTOCOL.json");
  // The unchanged protocol is private. Production checks its exact published digest.
  const protocolPath = process.env.MT01_TEST_PROTOCOL;
  if (protocolPath) writeFileSync(protocol,readFileSync(protocolPath));
  const ids = Object.fromEntries(["msi",...peerRoles].map(role=>[role,ephemeralIdentity()]));
  const helper = native?.helper ?? join(profile,"fixture-helper");
  if (!native) writeFileSync(helper,"unexecutable test helper");
  const peerGrants = native && Object.fromEntries(peerRoles.map(role =>
    [role,native.route.peers[role].fragment]));
  const current = {
    ...run,scope:null,helper:hash(readFileSync(helper)),
    commit:native?.commit ?? run.commit,tree:native?.tree ?? run.tree,
    desktop:desktopPath ? hash(readFileSync(desktopPath)) : run.desktop,
    partnerPins:Object.fromEntries(peerRoles.map(role=>[role,ids[role].pin])),
    peerBudgets:Object.fromEntries(peerRoles.map(role=>[role,peerGrants
      ? 1048576+(peerGrants[role].reads.length+1)*6656 : 32768])),
    peerReadGrants:Object.fromEntries(peerRoles.map(role=>[role,peerGrants
      ? hash(json(peerGrants[role])) : hash("read grant "+role)])),
  };
  const scope = {commit:current.commit,tree:current.tree,desktop:current.desktop,helper:current.helper,protocol:bound.protocol};
  const file = (name, data) => {
    writeFileSync(join(evidence,name),data);
    return hash(data);
  };
  const files = {};
  const fragments = [Buffer.alloc(3072,1),Buffer.alloc(3072,2)];
  const objects = fragments.map(hash);
  const bodyDigest = objects[0];
  const bindings = Object.fromEntries(peerRoles.map((role,i)=>[role,Buffer.alloc(32,i+3)]));
  const runs = Object.fromEntries(peerRoles.map((role,i)=>[role,String(i+1).repeat(16)]));
  const meterByRole = {};
  function transcript(role) {
    const id = ids[role];
    const binding = bindings[role];
    const row = (seq,op,object) => {
      const number = Buffer.alloc(4);
      number.writeUInt32BE(seq);
      const message = Buffer.concat([Buffer.from("Kvalah-MT01-ack/v1"),binding,Buffer.from("KVM01"),
        number,Buffer.from(op),Buffer.from(wireProtocol,"hex"),Buffer.from(object,"hex"),Buffer.from([1])]);
      return {seq,op,id:object,status:1,elapsed_us:1,tls:[20+seq,21+seq],signature:id.sign(message).toString("hex")};
    };
    mkdirSync(join(evidence,role));
    let messages;
    const open = {paired:id.pin,certificate:id.der.toString("hex"),binding:binding.toString("hex"),tls:[1,1]};
    if (recorded) {
      const [originalOpen,...original] = readFileSync(join(recorded.inbox,role+".ndjson"),"utf8")
        .trimEnd().split(/\r?\n/u).map(line=>JSON.parse(line));
      for (const object of new Set(original.filter(x=>x.op==="G").map(x=>x.id))) {
        const body=readFileSync(join(recorded.inbox,role,object));
        assert.equal(hash(body),object);
        writeFileSync(join(evidence,role,object),body);
      }
      messages = [{...open,tls:originalOpen.tls},...original.map(entry=>({
        ...entry,signature:row(entry.seq,entry.op,entry.id).signature,
      }))];
    } else {
      for (const [i,object] of objects.entries()) writeFileSync(join(evidence,role,object),fragments[i]);
      messages = [open,row(0,"G",objects[0]),row(1,"G",objects[1]),row(2,"X",sum("0"))];
    }
    meterByRole[role] = messages.at(-1).tls.reduce((total,bytes)=>total+bytes,0);
    variation.wire?.(role,messages);
    files[role] = file(role+".ndjson",Buffer.from(messages.map(x=>JSON.stringify(x)).join("\n")));
    const stamps = {received_at_ms:1,use_at_ms:2,terminal_ms:3,release_ms:4};
    if (recorded) {
      for (const [page,source] of recorded.proof.pages.entries()) {
        const position=source.positions.findIndex(entry=>entry.role===role && entry.read.sequence===1);
        if (position>=0) return {role,pin:id.pin,page,position,use_digest:source.positions[position].object,...stamps};
      }
      assert.fail("archived fixture is missing the provider's second G");
    }
    const selected = variation.selected ?? 0;
    return {role,pin:id.pin,page:selected,position:peerRoles.indexOf(role),
      use_digest:objects[selected%2],...stamps};
  }
  const probe = peerRoles.map(transcript);
  const broker = ephemeralIdentity();
  const framePair = generateKeyPairSync("ed25519");
  const frameKey = framePair.publicKey.export({type:"spki",format:"der"}).subarray(-32).toString("base64");
  const qualification = {generation:"41",route:hash("qualification route"),
    broker_pin:broker.pin,frame_key:frameKey,session:"fixture-short-session"};
  const bodies = recorded?.bodies ?? [0,1,0].map(i=>Buffer.concat(peerRoles.map(()=>fragments[i])));
  const pages = recorded ? recorded.proof.pages.map(page=>({
    ...page,positions:page.positions.map(entry=>entry.role==="msi"?entry:{
      ...entry,read:{...entry.read,generation:qualification.generation,run:runs[entry.role],
        binding:bindings[entry.role].toString("hex")},
    }),
  })) : bodies.map((page,i)=>({
    i,source_index:i+1,row:hash("row "+i),row_digest:hash(page),bytes:page.length,
    positions:peerRoles.map((role,position)=>({
      role,position,object:objects[i%2],read:{object:objects[i%2],generation:qualification.generation,
        run:runs[role],sequence:i%2,binding:bindings[role].toString("hex"),cache_hit:i===2},
    })),
  }));
  variation.pages?.(pages);
  const receipt = {broker:true,denials:[],generation:qualification.generation,pages,pid:61,
    route:qualification.route,selection:"score-short-cache-v1"};
  const pageSeal = json({receipt,signature:[...broker.sign(Buffer.concat([
    Buffer.from("Kvalah-MT01-short-page/v1\0"),json(receipt)]))]});
  const rows = pages.map((page,row)=>({row,source_index:row+1,row_hash:page.row,digest:page.row_digest,
    read_bytes:page.bytes,hits:page.positions.length,
    fragment_read:{position:0,offset:0,bytes:3072,sha256:page.positions[0].object,
      started_ns:String(10*row+1),finished_ns:String(10*row+2)},
    logits:recorded?.accepted.scored.rows[row].logits ?? [1,2,3,4],
    page_tensor_device:"cuda:0",compute_device:"cuda:0",
    kernel_started_ns:String(10*row+3),kernel_finished_ns:String(10*row+4)}));
  const terminal = {pid:62,steps:3,frozen:true};
  const frames = [{pid:62,index:0,data:{container:true}},
    ...rows.map((row,index)=>({pid:62,index:index+1,data:row})),{terminal}].map((data,seq)=>{
    const payload = json({session:qualification.session,payload:{role:"evaluate",seq,data}});
    return {key:frameKey,receipt:payload.toString("base64"),
      signature:sign(null,payload,framePair.privateKey).toString("base64")};
  });
  variation.frames?.(frames);
  const accepted = json({format:"kvalah.mt013.cache-qualification-accepted/1",accepted_at:1,
    binding:{generation:qualification.generation,route:qualification.route,desktop:current.desktop,
      selection:receipt.selection,peers:current.partnerPins},page_seal:hash(pageSeal),
    scored:{session:qualification.session,pid:62,rows,terminal,frames}});
  const settlement = json({owner:null,fence:null,budget_pending:null,traffic:{operations:
    Object.fromEntries(peerRoles.map(role=>["short/"+qualification.generation+"/"+role,
      {reserved:meterByRole[role]+4096,settled:meterByRole[role]}]))}});
  const timeline = json({generation:qualification.generation,route:qualification.route,
    roles:probe.map(({use_digest,pin,...entry})=>({...entry,binding:bindings[entry.role].toString("hex"),
      sequence:pages[entry.page].positions[entry.position].read.sequence}))});
  variation.samples?.(probe);
  const anchor = {...qualification,accepted_sha256:hash(accepted),settlement_sha256:hash(settlement),
    timeline_sha256:hash(timeline)};
  current.trafficProbe = anchor;
  const application = {broker_leaf:broker.der.toString("base64"),accepted:accepted.toString("base64"),
    page_seal:pageSeal.toString("base64"),settled:settlement.toString("base64"),
    timeline:timeline.toString("base64"),pages:bodies.map(body=>body.toString("base64"))};
  const staticFiles = {
    build:{scope,android_apk:sum("a"),android_native:sum("b"),cargo_lock:native?.cargoLock ?? sum("c"),
      peer_binaries:peerBinaries,peer_pins:current.partnerPins,traffic_probe:anchor},
    protocol:{digest:bound.protocol},
    isolation:{scope,processes:[
      {role:"broker"}, ...peerRoles.map(peer=>({role:"read-helper",peer})), {role:"cuda"},
    ].map(({role,peer},i)=>{
      const pid = 20+i;
      return {role,peer,pid,parent_pid:19,binary:current.helper,token:"AppContainer",unlisted_handles:0,
        read_fragment:{pid,bytes:3072,sha256:bodyDigest,at_ms:2,peer_pin:ids[peer]?.pin},
        started_ms:1,exited_ms:3,empty_job_ms:4,
        denied:Object.fromEntries(["full_source","alternate_path","unrelated_file","wrong_fragment"]
          .map(name=>[name,{pid,source:"python_errno",code:13}]))};
    })},
    traffic:{scope,rows_scored:3,application,shared_probe:probe.map(row=>({
      ...row,verified_fragment:row.use_digest,verified_uses:2,
    }))},
    quality:{target_sha256:"8cc93096b735177e6226dc308bd52623e30cef194ea739e52e855f3f257375e5",
      questions:128,status:"QUALITY_GAIN_NOT_DEMONSTRATED",leave_one_out_same_choice:128,cross_half_same_choice:[64,64],
      archived_trials:Object.fromEntries(["exactlocal","exactresume"].map(name=>[name,{score_values_exact:512,pages_exact:128}])),
      short_check:{commit:current.commit,action:"score-short",rows:1,matched_values:4,matched_pages:1,page:bodyDigest}},
    quota:{scope,samples:["forward-roll","backward-day","restart","lot-rejected","duplicate-receipt"].map(event=>({
      event,before:1,after:1,bound:10,denied_bytes:0,open_before:1,open_after:1,day_before:2,day_after:3,
    }))},
    stop:{scope,attempts:stopAttempts()},
    ui:uiFixture(scope),
    compatibility:{scope,parent_mt:git("1"),parent_ne:git("2"),test_tree:current.tree,
      platforms:["linux-x64","macos-arm64","windows-x64"],fixture:{signed_inputs:1,terminal_exit:0,corrupt_copy_exit:1}},
    ci:{scope,jobs:expectedJobNames.map((key,i)=>{
      const [dir,name] = key.split(".yml/");
      return {id:i+1,workflow:dir+".yml",name,conclusion:"success",head_sha:current.commit,
        checkout_sha:current.commit,checkout_tree:current.tree};
    })},
  };
  if (native) {
    staticFiles.ci.primary = hostedCiFixture(evidence, scope, staticFiles.ci.jobs, file);
    qualityFixture(profile, scope, staticFiles.quality, file);
  }
  for (const [name, value] of Object.entries(staticFiles)) {
    files[name] = file(name+".json",name==="protocol" && protocolPath ? readFileSync(protocol) : json(value));
  }
  const {commit,tree,desktop,helper:helperPin}=scope;
  const index = file("INDEX.json",json({schema:2,commit,tree,desktop,helper:helperPin,files}));
  const route = native
    ? {...native.route,full_run_evidence_sha256:index,peers:Object.fromEntries(peerRoles.map(role=>
      [role,{...native.route.peers[role],peer:ids[role].pin}]))}
    : {app:helper,client_sha256:current.helper,full_run_evidence_sha256:index,
      planned_wire_bytes:current.peerBudgets,planned_read_grants:current.peerReadGrants,
      ...Object.fromEntries(peerRoles.map(role=>[role,{pin:ids[role].pin}]))};
  const routePin = hash(json(route));
  writeFileSync(join(profile,"route.json"), json(route));
  const packet = native?.spec.packet ??
    {mode:"score-four",n:128,protocol:wireProtocol,files:inputs,root:join(profile,"never-opened")};
  const config = native ? {...native.spec,route_sha256:routePin} :
    {route_sha256:routePin,packet,python:helper,runtime:join(profile,"runtime"),
    package:"Kvalah.MT01."+"1".repeat(32),sid:sum("1"),uuid:"GPU-11111111-1111-1111-1111-111111111111",
    excluded:["a","b","c"].map(name=>join(profile,name))};
  const recipe = hash(json(config));
  writeFileSync(join(profile,"memory.json"),json(config));
  writeFileSync(join(profile,"leaf.der"),ids.msi.der);
  const hostBudget = Object.values(current.peerBudgets).reduce((total, amount)=>total+amount,0);
  const observations = (grant, now, modify = x => x) => ({
    schema:1,observations:Object.entries(ids).map(([role,id])=>{
      const payload = json(modify({role,scope:sessionScope(grant,current),
        binary:role==="msi"?current.desktop:peerBinaries[role],
        observed_ms:now-5,expires_ms:Math.min(grant.expires*1000,now+(native ? 5000 : 500)),
        resource_holder:null,remaining_bytes:native ? hostBudget : 131072,
        generation:role==="msi"?grant.generation:"31",
        ...(role==="msi" ? {debt_percent_ms:0,planned_bytes:hostBudget}
          : {planned_bytes:current.peerBudgets[role],read_grant:current.peerReadGrants[role]})}));
      const signature = id.sign(Buffer.concat([Buffer.from("KVALAH/MT01/current-readiness/1\0"),payload]));
      return {leaf:id.der.toString("base64"),payload:payload.toString("base64"),signature:signature.toString("base64")};
    }),
  });
  return {profile,evidence,index,packet,route,routePin,recipe,current,staticFiles,observations,identity:ids.msi.pin};
}

test("readiness predicates accept a complete fixture and reject each omitted source", t => {
  const {staticFiles,current} = fixture(t);
  assert.deepEqual(checkReadiness(staticFiles,current),[]);
  for (const name of sources) {
    const missing = {...staticFiles};
    delete missing[name];
    assert.deepEqual(checkReadiness(missing,current),[name]);
  }
});

test("offline intake enumerates every missing source and cannot grant execution", t => {
  const {profile,current} = fixture(t);
  const empty = join(profile,"empty");
  mkdirSync(empty);
  const result = inspectEvidence(empty,current,profile);
  const missing = result.problems.filter(entry => entry.reason === "missing").map(entry => entry.item);
  assert.deepEqual(new Set(missing),new Set(["index",...sources,...peerRoles,"verifier"]));
  assert.equal(result.FULL_RUN_ALLOWED,false);
  assert.equal(result.approval_verified,false);
});

test("the independent verifier binds exact payload bytes and build scope", () => {
  const independent = ephemeralIdentity();
  const untrusted = ephemeralIdentity();
  const scope = approvalPayload(sum("a"),run);
  const now = Date.now();
  const payload = {...scope, issued_ms:now-1000, expires_ms:now+10_000};
  const signed = (document,signer = independent) => {
    const bytes = json(document);
    return {leaf:signer.der.toString("base64"),payload:bytes.toString("base64"),
      signature:signer.sign(Buffer.concat([Buffer.from("KVALAH/MT013/approved-evidence/2\0"),bytes]))
        .toString("base64")};
  };
  const valid = signed(payload);
  const check = (seal = valid, der = independent.der, pin = independent.pin) =>
    checkApproval(json(seal),der,pin,scope,now);
  check();
  assert.throws(() => check(signed(payload,untrusted)),/untrusted signer/);
  assert.throws(() => check(valid,untrusted.der),/untrusted verifier/);
  assert.throws(() => check(signed({...payload,desktop:sum("0")})),/approval scope/);
  assert.throws(() => check(signed({...payload,expires_ms:now})),/approval time/);
  assert.throws(() => check(signed({...payload,issued_ms:now+1})),/approval time/);
  assert.throws(() => check(signed({...payload,expires_ms:Date.UTC(2051,0,1)})),/certificate validity/);
  assert.throws(() => check({...valid,payload:json({...payload,index:sum("0")}).toString("base64")}),
    /approval signature/);
});

test("local static inputs are bound to signed reads and exact build anchors", {
  skip:!process.env.MT01_TEST_PROTOCOL,
}, t => {
  const {profile,current,staticFiles,evidence,index} = fixture(t);
  const anchors = {...current, apk:staticFiles.build.android_apk,
    androidNative:staticFiles.build.android_native,cargoLock:staticFiles.build.cargo_lock,peerBinaries};
  const signer = ephemeralIdentity();
  const check = (run=anchors) => inspectEvidence(evidence,run,profile,signer.pin);
  assert.equal(check().documents_complete,true);
  assert.equal(check().approval_verified,false);
  writeFileSync(join(profile,"mt013-evidence-verifier.der"),signer.der);
  const now = Date.now();
  const bytes = json({...approvalPayload(index,anchors),issued_ms:now-1000,expires_ms:now+60_000});
  writeFileSync(join(profile,`mt013-evidence-approval-${index}.json`),json({
    leaf:signer.der.toString("base64"),payload:bytes.toString("base64"),
    signature:signer.sign(Buffer.concat([Buffer.from("KVALAH/MT013/approved-evidence/2\0"),bytes]))
      .toString("base64"),
  }));
  assert.deepEqual(check().problems,[]);
  assert.equal(check().approval_verified,true);
  assert.equal(check().FULL_RUN_ALLOWED,false);
  assert.equal(check({...anchors,apk:sum("0")}).approval_verified,false);
  for (const name of sources) {
    const document = join(evidence, name + ".json");
    renameSync(document, document + ".inactive");
    try {
      assert.equal(check().approval_verified,false, name);
      assert.ok(check().problems.some(row=>row.item===name && row.reason==="missing"), name);
    } finally {
      renameSync(document + ".inactive", document);
    }
  }
  const verifier = join(profile,"mt013-evidence-verifier.der");
  renameSync(verifier, verifier + ".revoked");
  assert.equal(check().approval_verified,false);
  renameSync(verifier + ".revoked", verifier);
  const path = join(evidence,"s21.ndjson");
  const old = readFileSync(path);
  writeFileSync(path,Buffer.concat([old,Buffer.from("\n")]));
  const changed = check();
  assert.equal(changed.approval_verified,false);
  assert.ok(changed.problems.some(row=>row.item==="s21" && row.reason==="index digest"));
});

test("complete independently signed intake reaches the offline launch boundary", {
  skip:!process.env.MT01_TEST_PROTOCOL,
}, t => {
  const f = fixture(t);
  const now = Date.now();
  const issued = Math.floor(now/1000)-1;
  const expires = issued+90;
  const verifier = ephemeralIdentity();
  const build = f.staticFiles.build;
  const anchors = {...f.current,apk:build.android_apk,androidNative:build.android_native,
    cargoLock:build.cargo_lock,peerBinaries};
  const verifierPath = join(f.profile,"mt013-evidence-verifier.der");
  writeFileSync(verifierPath,verifier.der);
  const approval = json({...approvalPayload(f.index,anchors),
    issued_ms:(issued-5)*1000,expires_ms:(expires+5)*1000});
  const seal = json({leaf:verifier.der.toString("base64"),payload:approval.toString("base64"),
    signature:verifier.sign(Buffer.concat([Buffer.from("KVALAH/MT013/approved-evidence/2\0"),approval]))
      .toString("base64")});
  const approvalPath = join(f.profile,`mt013-evidence-approval-${f.index}.json`);
  writeFileSync(approvalPath,seal);
  const intake = () => inspectEvidence(f.evidence,anchors,f.profile,verifier.pin);
  assert.deepEqual(intake().problems,[]);
  assert.equal(intake().approval_verified,true);
  assert.equal(intake().FULL_RUN_ALLOWED,false);

  // The native boundary is exercised separately. This fixture creates no
  // Desktop authority marker, usable grant, processes, sockets or debits.
  const grant = {generation:"21",profile:sum("1"),identity:f.identity,consent_sha256:sum("2"),
    config:f.recipe,route:f.routePin,issued,expires,action:f.packet.mode,rows:f.packet.n,
    input:f.packet.files["rows.json"],desktop:f.current.desktop,limits:sum("3"),
    campaign_launcher:{helper:f.current.helper,planned_wire_bytes:f.current.peerBudgets,
      read_grants:f.current.peerReadGrants},
    launcher_denial:null,validate(){assert.equal(intake().approval_verified,true);}};
  const ready = f.observations(grant,now);
  const observationPath=join(f.profile,"session-readiness.json");
  const options={profile:f.profile,routePin:f.routePin,approved:f.current.desktop,
    packet:f.packet,authority:grant};
  writeFileSync(observationPath,json(ready));
  assert.deepEqual(assessFullReadiness(options,now).reasons,[]);

  for (const source of sources) {
    const path=join(f.evidence,source+".json");
    renameSync(path,path+".missing");
    assert.ok(intake().problems.some(item=>item.item===source),source);
    assert.notEqual(assessFullReadiness(options,now).reasons.length,0,source);
    renameSync(path+".missing",path);
  }
  for (const change of [
    row=>row.role==="msi"?{...row,generation:"22"}:row,
    row=>row.role==="s21"?{...row,observed_ms:now-5001}:row,
    row=>row.role==="mac"?{...row,read_grant:sum("0")}:row,
    row=>row.role==="msi"?{...row,remaining_bytes:98303}:row,
    row=>row.role==="rog"?{...row,role:"s21"}:row,
  ]) {
    writeFileSync(observationPath,json(f.observations(grant,now,change)));
    assert.ok(assessFullReadiness(options,now).reasons.includes("current_session"));
  }
  writeFileSync(observationPath,json({schema:1,observations:ready.observations.slice(0,3)}));
  assert.ok(assessFullReadiness(options,now).reasons.includes("current_session"));
  writeFileSync(observationPath,json(ready));
  assert.ok(assessFullReadiness(options,now+5001).reasons.includes("current_session"));
  renameSync(verifierPath,verifierPath+".revoked");
  assert.notEqual(assessFullReadiness(options,now).reasons.length,0);
  renameSync(verifierPath+".revoked",verifierPath);

  writeFileSync(observationPath,json(f.observations(grant,Date.now())));
  requireFullRun(options);
  const decision=JSON.parse(readFileSync(join(f.profile,"FULL-RUN-GATE.json"),"utf8"));
  assert.deepEqual(decision,{schema:2,FULL_RUN_ALLOWED:true,candidate:f.current.commit,
    generation:grant.generation,reasons:[]});
  assert.throws(()=>requireFullRun(options),{code:"EEXIST"});
  for(const name of [".kvalah-desktop-lab",".kvalah-authority-lab","memory-consent-v2.json",
    "host-binding-v1.json","consumed","short-network-consumed","terminal","wire-request-v2.json"]) {
    assert.ok(!existsSync(join(f.profile,name)),name);
  }
});

test("intake and launch gate bind the same G1, G2 and cache-hit positions", {
  skip:!process.env.MT01_TEST_PROTOCOL,
}, async t => {
  const cases = [
    ["first G",{},true],
    ["second G",{selected:1},true],
    ["cache hit on original G",{selected:2},true],
    ["missing digest",{samples:rows=>{rows[0].use_digest=sum("0");}},false],
    ["reported clock differs from the pinned timeline",{samples:rows=>{
      for (const field of ["received_at_ms","use_at_ms","terminal_ms","release_ms"]) rows[0][field]+=1;
    }},false],
    ["another role's position",{samples:rows=>{rows[0].position=1;}},false],
    ["old generation",{pages:pages=>{pages[1].positions[0].read.generation="40";}},false],
    ["other provider session",{pages:pages=>{pages[0].positions[0].read.binding=sum("d");}},false],
    ["wrong sequence",{pages:pages=>{pages[0].positions[0].read.sequence=1;}},false],
    ["cache hit presented as new G",{pages:pages=>{pages[2].positions[0].read.cache_hit=false;}},false],
    ["bad read signature",{wire:(role,lines)=>{if(role==="rog")lines[1].signature="00";}},false],
    ["bad CUDA signature",{frames:frames=>{frames[2].signature=Buffer.alloc(64).toString("base64");}},false],
    ["no CUDA application",{frames:frames=>{frames.splice(2,1);}},false],
  ];
  for (const [name,variation,expected] of cases) await t.test(name, child => {
    const f=fixture(child,undefined,variation);
    const build=f.staticFiles.build;
    const anchors={...f.current,apk:build.android_apk,androidNative:build.android_native,
      cargoLock:build.cargo_lock,peerBinaries};
    const intake=inspectEvidence(f.evidence,anchors,f.profile,null);
    const launch=assessFullReadiness({profile:f.profile,routePin:f.routePin,approved:f.current.desktop,packet:f.packet,
      authority:{route:f.routePin,desktop:f.current.desktop,action:f.packet.mode,rows:f.packet.n,
        input:f.packet.files["rows.json"],validate(){}}});
    assert.equal(!intake.problems.some(item=>item.item==="traffic"),expected);
    assert.equal(!launch.reasons.includes("traffic"),expected);
    assert.equal(intake.FULL_RUN_ALLOWED,false);
    assert.ok(launch.reasons.includes("current_session"));
  });
});

test("every enrolled peer requires its own isolated read helper", t => {
  const {staticFiles,current} = fixture(t);
  const {isolation} = staticFiles;
  const rejected = processes =>
    checkReadiness({isolation:{...isolation,processes}},current).includes("isolation");
  assert.equal(rejected(isolation.processes),false);
  for (const peer of peerRoles) {
    assert.equal(rejected(isolation.processes.filter(p=>p.peer!==peer)),true);
    assert.equal(rejected(isolation.processes.map(p=>p.peer===peer
      ? {...p,binary:sum("0")} : p)),true);
    assert.equal(rejected(isolation.processes.map(p=>p.peer===peer
      ? {...p,read_fragment:{...p.read_fragment,peer_pin:sum("0")}} : p)),true);
  }
  const helper = isolation.processes.find(p=>p.peer==="rog");
  assert.equal(rejected(isolation.processes.map(p=>p.peer==="mac"
    ? {...p,pid:helper.pid,peer:helper.peer} : p)),true);
});

test("the ordinary stream will not accept a caller-supplied permit",async () => {
  await assert.rejects(begin("never-opened",{mode:"score-short",n:1,protocol:wireProtocol,
    files:inputs},"forged",{input:inputs["rows.json"],validate(){}}),/native route authority/);
});

test("two-stage readiness with a real native grant and signed observations", {
  skip:!process.env.MT01_TEST_DESKTOP || !process.env.MT01_TEST_PROTOCOL,
}, async t => {
  const exe=resolve(process.env.MT01_TEST_DESKTOP);
  const f=fixture(t,exe);
  const previous=process.env.KVALAH_LAB_AUTHORITY_DIR;
  const host=join(f.profile,"authority");
  mkdirSync(host);
  writeFileSync(join(host,".kvalah-authority-lab"),"kvalah-host-lab/1");
  writeFileSync(join(f.profile,".kvalah-desktop-lab"),"kvalah-desktop-lab/1");
  process.env.KVALAH_LAB_AUTHORITY_DIR=host;
  t.after(()=>{
    if(previous===undefined)delete process.env.KVALAH_LAB_AUTHORITY_DIR;
    else process.env.KVALAH_LAB_AUTHORITY_DIR=previous;
  });
  const cli=(...args)=>spawnSync(exe,[f.profile,...args],{encoding:"utf8",timeout:10000,windowsHide:true});
  const grantArgs=["--memory-consent",f.recipe,f.identity,"mt01-score-four","120"];
  const proof=()=>readGrantProof(exe,f.profile,f.routePin,f.routePin,f.recipe,f.current.desktop);
  const limits=cli("--lab-limits");
  assert.equal(limits.status,0,limits.stderr);
  const configured=cli("--lab-limits",String(JSON.parse(limits.stdout).revision),"4","5","5");
  assert.equal(configured.status,0,configured.stderr);
  await assert.rejects(proof());
  const consent=cli(...grantArgs);
  assert.equal(consent.status,0,consent.stderr);
  assert.notEqual(cli(...grantArgs).status,0);
  const grant=await proof();
  const raw=await proof(); // A new authority process observes the same grant.
  assert.equal(raw.generation,grant.generation);
  assert.ok(generation(grant.generation));
  const receiptPath=join(f.profile,"memory-consent-v2.json");
  const anchorPath=join(host,"mt01-score-grant-"+grant.profile+".json");
  const receipt=readFileSync(receiptPath,"utf8");
  writeFileSync(receiptPath,receipt.replace(/"generation":\d+/, '"generation":1'));
  await assert.rejects(proof());
  writeFileSync(receiptPath,receipt);
  renameSync(anchorPath,anchorPath+".hold");
  await assert.rejects(proof());
  renameSync(anchorPath+".hold",anchorPath);
  renameSync(receiptPath,receiptPath+".hold");
  await assert.rejects(proof());
  assert.notEqual(cli(...grantArgs).status,0); // Interrupted enrollment cannot mint a replacement.
  renameSync(receiptPath+".hold",receiptPath);
  const now=Date.now()+20;
  const currentPath=join(f.profile,"session-readiness.json");
  const ready=f.observations(grant,now);
  const check=(authority=grant)=>assessFullReadiness({
    profile:f.profile,packet:f.packet,routePin:f.routePin,approved:f.current.desktop,authority,
  },now);
  writeFileSync(currentPath,json(ready));
  assert.deepEqual(check().reasons,[]);
  assert.equal(hash(readFileSync(join(f.evidence,"INDEX.json"))),f.index);
  for(const name of sources){
    const path=join(f.evidence,name+".json");
    renameSync(path,path+".hold");
    assert.ok(check().reasons.includes(name));
    renameSync(path+".hold",path);
  }
  for(const [field,value] of Object.entries({
    generation:grant.generation==="2"?"3":"2", profile:sum("9"),route:sum("a"),
    desktop:sum("b"), action:"score-local", input:sum("c"),
  })){
    assert.notEqual(check({...grant,[field]:value}).reasons.length,0,field);
  }
  for(const mutate of [
    row=>({...row,observed_ms:grant.issued*1000-1}),
    row=>({...row,observed_ms:now-5001}),
    row=>({...row,expires_ms:now}),
    row=>({...row,role:"s21"}),
    row=>({...row,binary:sum("0")}),
    row=>({...row,planned_bytes:1}),
    row=>row.role==="msi"?{...row,generation:grant.generation==="9"?"8":"9"}:row,
    row=>row.role==="s21"?{...row,read_grant:sum("0")}:row,
    row=>row.role==="msi"?{...row,remaining_bytes:98000}:row,
  ]){
    writeFileSync(currentPath,json(f.observations(grant,now,mutate)));
    assert.ok(check().reasons.includes("current_session"));
  }
  const changed=structuredClone(ready);
  changed.observations[0].signature=Buffer.alloc(64).toString("base64");
  writeFileSync(currentPath,json(changed));
  assert.ok(check().reasons.includes("current_session"));
  writeFileSync(currentPath,json(ready));
  assert.deepEqual(check().reasons,[]);
  assert.throws(()=>requireFullRun({profile:f.profile,routePin:f.routePin,approved:f.current.desktop,
    packet:f.packet,authority:grant}),/isolated_distributed_launcher_unavailable/);
  for(const flag of ["--memory-run","--memory-owned","--memory-traffic-reserve"]){
    const refused=cli(flag);
    assert.notEqual(refused.status,0);
    assert.match(refused.stderr,/isolated_distributed_launcher_unavailable/);
  }
  writeFileSync(join(f.profile,"consumed"),grant.generation);
  await assert.rejects(proof());
  rmSync(join(f.profile,"consumed"));
  assert.equal(cli("--memory-stop").status,0);
  await assert.rejects(proof());
});


test("release authority approves the fixture at the boundary before any execution", {
  skip:process.platform!=="win32" || !process.env.MT013_BOUNDARY_FIXTURE || !process.env.MT01_TEST_PROTOCOL ||
    !process.env.MT013_ARCHIVED_TRAFFIC_ROOT || !process.env.MT013_REFERENCE_FILE,
}, async t => {
  // A disposable AppContainer layout with the frozen page catalog. No runtime,
  // model or ADB executable is staged. This suite never calls the run command.
  const native=JSON.parse(readFileSync(process.env.MT013_BOUNDARY_FIXTURE));
  const exe=resolve(native.desktop);
  const f=fixture(t,exe,{native});
  const host=join(f.profile,"boundary-authority");
  mkdirSync(host);
  writeFileSync(join(host,".kvalah-authority-lab"),"kvalah-host-lab/1");
  const reference = readFileSync(process.env.MT013_REFERENCE_FILE);
  assert.equal(hash(reference),"78ef2d86ebda2309c8b18bd49e99feb9f41f9922b6ad9ea65b06d11ee1d40c9a");
  writeFileSync(join(host,"mt012-loc1-predictions.json"),reference,{flag:"wx"});
  assert.ok(existsSync(join(f.profile,".kvalah-desktop-lab")));
  assert.ok(!existsSync(join(f.packet.root,"model.safetensors")));
  assert.ok(!existsSync(join(f.packet.root,"memory.safetensors")));

  const previous=process.env.KVALAH_LAB_AUTHORITY_DIR;
  process.env.KVALAH_LAB_AUTHORITY_DIR=host;
  t.after(()=>{
    if (previous===undefined) delete process.env.KVALAH_LAB_AUTHORITY_DIR;
    else process.env.KVALAH_LAB_AUTHORITY_DIR=previous;
  });
  const nativeEnv=Object.fromEntries(Object.entries(process.env)
    .filter(([name])=>name.toUpperCase()!=="PATH"));
  nativeEnv.Path="";
  const nativeCli=(...args)=>spawnSync(exe,args,{
    encoding:"utf8",timeout:10000,windowsHide:true,env:nativeEnv,
  });
  const cli=(...args)=>nativeCli(f.profile,...args);
  const succeeded=result=>{
    assert.ifError(result.error);
    assert.equal(result.status,0,result.stderr);
    return JSON.parse(result.stdout);
  };
  const proof=()=>readGrantProof(exe,f.profile,f.routePin,f.routePin,f.recipe,f.current.desktop);
  const consent=()=>cli("--memory-campaign-consent",f.recipe,f.identity,"mt01-score-four","120");
  const refusal=(result,args)=>{
    assert.ifError(result.error);
    assert.notEqual(result.status,0);
    assert.match(result.stderr,args);
  };
  const budgetFiles=["resource-ownership.json","compute-budget-v1.json",
    "mt01-duty-v1.json","mt01-lab-traffic-v1.json"];
  const ledger=()=>Object.fromEntries(budgetFiles.map(name=>[name,
    existsSync(join(host,name)) ? hash(readFileSync(join(host,name))) : null]));
  const policy=succeeded(cli("--lab-limits"));
  succeeded(cli("--lab-limits",String(policy.revision),"4","5","5"));
  const before=ledger();
  const verifier=ephemeralIdentity();
  const build=f.staticFiles.build;
  const anchors={...f.current,apk:build.android_apk,androidNative:build.android_native,
    cargoLock:build.cargo_lock,peerBinaries};
  const verifierPath=join(host,"mt013-evidence-verifier.der");
  const verifierPinPath=join(host,"mt013-evidence-verifier.sha256");
  const approvalPath=join(host,"mt013-evidence-approval-"+f.index+".json");
  const approval=(identity=verifier,change=row=>row)=>{
    const now=Date.now();
    const payload=json(change({...approvalPayload(f.index,anchors),
      issued_ms:now-5000,expires_ms:now+180000}));
    return json({leaf:identity.der.toString("base64"),payload:payload.toString("base64"),
      signature:identity.sign(Buffer.concat([Buffer.from("KVALAH/MT013/approved-evidence/2\0"),payload]))
        .toString("base64")});
  };
  const receipt=join(f.profile,"memory-consent-v2.json");
  const readinessPath=join(f.profile,"session-readiness.json");
  let grant;
  try {
    refusal(consent(),/mt013-evidence-verifier\.der/);
    writeFileSync(verifierPath,verifier.der);
    refusal(consent(),/mt013-evidence-verifier\.sha256/);
    writeFileSync(verifierPinPath,sum("0"));
    refusal(consent(),/differs from its authority pin/);
    writeFileSync(verifierPinPath,verifier.pin+"\n");
    refusal(consent(),/mt013-evidence-approval-/);
    writeFileSync(approvalPath,approval(ephemeralIdentity()));
    refusal(consent(),/approval is invalid/);
    writeFileSync(approvalPath,approval(verifier,row=>({...row,expires_ms:Date.now()-1})));
    refusal(consent(),/approval is invalid/);
    writeFileSync(approvalPath,approval());
    const checked=inspectEvidence(f.evidence,anchors,host,verifier.pin);
    assert.deepEqual(checked.problems,[]);
    assert.equal(checked.approval_verified,true);
    const independent=join(host,"boundary-anchors.json");
    const {commit,tree,desktop,helper,partnerPins}=f.current;
    writeFileSync(independent,json({
      commit,tree,desktop,helper,partnerPins,protocol:bound.protocol,peerBinaries,
      apk:build.android_apk,androidNative:build.android_native,cargoLock:build.cargo_lock,
      trafficProbe:build.traffic_probe,
    }),{flag:"wx"});
    const reviewed=succeeded(nativeCli("--memory-evidence-verify",
      f.evidence,independent,host,verifier.pin));
    assert.equal(reviewed.documents.verified_summaries,10);
    assert.equal(reviewed.traffic_primary.verified,true);
    assert.equal(reviewed.ci_primary.verified,true);
    assert.equal(reviewed.quality_primary.verified,true);
    assert.equal(reviewed.approval.verified,true);
    assert.equal(reviewed.FULL_RUN_ALLOWED,false);
    for (const source of sources) {
      const path=join(f.evidence,source+".json");
      renameSync(path,path+".absent");
      try {
        refusal(consent(),new RegExp("missing \\("+source+"\\.json\\)"));
      } finally {
        renameSync(path+".absent",path);
      }
    }
    assert.ok(!existsSync(receipt));
    const rawCheckout = join(f.evidence, "ci-checkouts.json");
    renameSync(rawCheckout, rawCheckout + ".absent");
    try {
      refusal(consent(), /missing CI primary file/);
    } finally {
      renameSync(rawCheckout + ".absent", rawCheckout);
    }
    const log = join(f.evidence, "ci-logs", f.staticFiles.ci.jobs[0].id + ".log");
    const originalLog = readFileSync(log);
    writeFileSync(log, Buffer.concat([originalLog, Buffer.from("changed")]));
    try {
      refusal(consent(), /CI log digest or checkout differs/);
    } finally {
      writeFileSync(log, originalLog);
    }
    const qualityCatalog = join(f.evidence, "quality-catalog.json");
    const originalCatalog = readFileSync(qualityCatalog);
    writeFileSync(qualityCatalog, Buffer.concat([originalCatalog, Buffer.from("changed")]));
    try {
      refusal(consent(), /quality CUDA primary receipt/);
    } finally {
      writeFileSync(qualityCatalog, originalCatalog);
    }
    const acceptedOne = join(f.evidence, "quality-one-accepted.json");
    renameSync(acceptedOne, acceptedOne + ".absent");
    try {
      refusal(consent(), /missing quality primary file/);
    } finally {
      renameSync(acceptedOne + ".absent", acceptedOne);
    }
    assert.ok(!existsSync(receipt));
    const s21=f.route.peers.s21;
    writeFileSync(join(host,"mt012-s21-enrollment.json"),json({
      version:1,adb:join(host,"missing-test-adb.exe"),adb_sha256:sum("d"),serial:"NO-ADB-DEVICE",
      peer:s21.peer,endpoint:s21.endpoint,apk_sha256:build.android_apk,
      native_sha256:build.android_native,protocol:f.packet.protocol,
    }));
    const admitted=consent();
    assert.ifError(admitted.error);
    assert.equal(admitted.status,0,admitted.stderr);
    grant=await proof();
    assert.equal(grant.campaign_launcher,null);
    assert.match(grant.launcher_denial,/session-readiness\.json/);
    const request=succeeded(cli("--memory-campaign-observation-request"));
    assert.equal(request.generation,grant.generation);
    assert.equal(request.scope,sessionScope(grant,f.current));
    assert.deepEqual(request.plan.read_grants,f.current.peerReadGrants);
    assert.ok(!existsSync(readinessPath));
    const invalid=[
      row=>row.role==="msi"?{...row,generation:row.generation==="2"?"3":"2"}:row,
      row=>row.role==="s21"?{...row,binary:sum("0")}:row,
      row=>row.role==="mac"?{...row,read_grant:sum("0")}:row,
      row=>row.role==="rog"?{...row,observed_ms:Date.now()-5001}:row,
    ];
    for (const change of invalid) {
      writeFileSync(readinessPath,json(f.observations(grant,Date.now(),change)));
      const rejected=await proof();
      assert.equal(rejected.campaign_launcher,null);
      assert.match(rejected.launcher_denial,/readiness is missing, stale or not signed/);
    }
    const observed=f.observations(grant,Date.now());
    writeFileSync(readinessPath,json({...observed,observations:observed.observations.slice(0,3)}));
    assert.match((await proof()).launcher_denial,/readiness is missing, stale or not signed/);
    const fresh=f.observations(grant,Date.now());
    for (const [index,role] of ["msi",...peerRoles].entries()) {
      writeFileSync(join(f.profile,"readiness-"+role+".json"),json(fresh.observations[index]));
    }
    const bundled=cli("--memory-campaign-assemble-readiness");
    assert.ifError(bundled.error);
    assert.equal(bundled.status,0,bundled.stderr);
    grant=await proof();
    assert.equal(grant.launcher_denial,null);
    assert.deepEqual(grant.campaign_launcher.planned_wire_bytes,f.current.peerBudgets);
    assert.deepEqual(grant.campaign_launcher.read_grants,f.current.peerReadGrants);
    requireFullRun({profile:f.profile,routePin:f.routePin,approved:f.current.desktop,packet:f.packet,
      authority:grant});
    assert.equal(JSON.parse(readFileSync(join(f.profile,"FULL-RUN-GATE.json"))).FULL_RUN_ALLOWED,true);
    renameSync(verifierPinPath,verifierPinPath+".revoked");
    try {
      refusal(cli("--memory-campaign-observation-request"),/mt013-evidence-verifier\.sha256/);
    } finally {
      renameSync(verifierPinPath+".revoked",verifierPinPath);
    }
    assert.deepEqual(ledger(),before);
    const stale=grant.generation==="1" ? "2" : "1";
    refusal(cli("--memory-stop",stale),/Stop generation differs from current consent/);
    assert.ok(!existsSync(join(f.profile,"revoked")));
    for(const file of ["consumed","short-network-consumed","terminal","wire-request-v2.json"]) {
      assert.ok(!existsSync(join(f.profile,file)),file);
    }
  } finally {
    if (existsSync(receipt)) {
      const stopped=succeeded(cli("--memory-stop",...(grant?[grant.generation]:[])));
      assert.equal(stopped.observed,"before-dispatch");
      const replayed=succeeded(cli("--memory-stop",stopped.generation));
      assert.equal(replayed.already_requested,true);
      assert.ok(stopped.acknowledgement_sha256);
      assert.equal(replayed.acknowledgement_sha256,stopped.acknowledgement_sha256);
      await assert.rejects(proof());
      assert.deepEqual(ledger(),before);
    }
    // Keep the decision and assertions, never leave the scratch approval active.
    rmSync(approvalPath,{force:true});
    rmSync(verifierPath,{force:true});
    rmSync(verifierPinPath,{force:true});
  }
});


test("S21 diagnostic receipts distinguish listening from an authenticated read", () => {
  const id=ephemeralIdentity();
  const expected={run:"1122334455667788",subject:sum("1"),pin:id.pin,reservation:1081864};
  const observation={
    schema:1,run:expected.run,subject:expected.subject,pid:314,started_at_ms:2000,
    finished_elapsed_ms:150000,stages:[["tls_identity",0],["tls_server_config",1],["bind",8],["listening",10]],
    rejected_sources:1,reservation:expected.reservation,tls_rx:0,tls_tx:0,ok:false,
    error:{kind:"TimedOut",os_error:null},
  };
  const signed=(row,identity=id)=>{
    const payload=json(row);
    return {run:expected.run,event:"stopped",exit:1,wire_reserved:expected.reservation,wire_measured:0,
      native_wire_receipt:{leaf:identity.der.toString("base64"),payload:payload.toString("base64"),
        signature:identity.sign(Buffer.concat([Buffer.from("KVALAH/MT013/android-wire-trace/1\0"),payload]))
          .toString("base64")}};
  };
  assert.deepEqual(verifyS21WireOutcome(signed(observation),expected),
    {row:observation,connected:false,authenticated:false});
  for (const row of [
    {...observation,run:"8877665544332211"},
    {...observation,subject:sum("3")},
    {...observation,tls_rx:128},
    {...observation,stages:[...observation.stages.slice(0,2),["listening",3]]},
    {...observation,stages:[...observation.stages.slice(0,3),["listening",1]]},
    {...observation,ok:true},
  ]) {
    assert.throws(()=>verifyS21WireOutcome(signed(row),expected));
  }
  assert.throws(()=>verifyS21WireOutcome(signed(observation,ephemeralIdentity()),expected),/signature/);
  assert.throws(()=>verifyS21WireOutcome({...signed(observation),event:"terminal",exit:0},expected),/terminal/);
  assert.throws(()=>verifyS21WireOutcome({...signed(observation),native_wire_receipt:null},expected),/unavailable/);
});
