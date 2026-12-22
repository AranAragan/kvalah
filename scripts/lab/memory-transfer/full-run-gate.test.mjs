import assert from "node:assert/strict";
import {createHash, generateKeyPairSync, sign} from "node:crypto";
import {mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync} from "node:fs";
import {tmpdir} from "node:os";
import {dirname, join, resolve} from "node:path";
import {spawnSync} from "node:child_process";
import test from "node:test";
import {fileURLToPath} from "node:url";
import {assessFullReadiness, checkReadiness, expectedJobNames, requireFullRun, requiresFullGate, sources} from "./full-run-gate.mjs";
import {approvalPayload, checkApproval, inspectEvidence} from "./evidence-intake.mjs";
import {generation, peerRoles, sessionScope} from "./session-readiness.mjs";
import {assessUiEvidence} from "./ui-evidence.mjs";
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
    kernel_intervals:[{start_ms:20_000,end_ms:30_000}]},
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

function fixture(t, desktopPath) {
  const base = resolve(tmpdir());
  const profile = mkdtempSync(join(base,"mt01-ready-"));
  t.after(() => {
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
  const helper = join(profile,"fixture-helper");
  writeFileSync(helper,"unexecutable test helper");
  const current = {
    ...run,scope:null,helper:hash(readFileSync(helper)),
    desktop:desktopPath ? hash(readFileSync(desktopPath)) : run.desktop,
    partnerPins:Object.fromEntries(peerRoles.map(role=>[role,ids[role].pin])),
    peerBudgets:Object.fromEntries(peerRoles.map(role=>[role,32768])),
  };
  const scope = {commit:current.commit,tree:current.tree,desktop:current.desktop,helper:current.helper,protocol:bound.protocol};
  const file = (name, data) => {
    writeFileSync(join(evidence,name),data);
    return hash(data);
  };
  const files = {};
  const page = Buffer.alloc(3072,1);
  const bodyDigest = hash(page);
  function transcript(role) {
    const id = ids[role];
    const binding = Buffer.alloc(32,peerRoles.indexOf(role)+3);
    const row = (seq,op,object) => {
      const number = Buffer.alloc(4);
      number.writeUInt32BE(seq);
      const message = Buffer.concat([Buffer.from("Kvalah-MT01-ack/v1"),binding,Buffer.from("KVM01"),
        number,Buffer.from(op),Buffer.from(wireProtocol,"hex"),Buffer.from(object,"hex"),Buffer.from([1])]);
      return {seq,op,id:object,status:1,elapsed_us:1,tls:[20+seq,21+seq],signature:id.sign(message).toString("hex")};
    };
    mkdirSync(join(evidence,role));
    writeFileSync(join(evidence,role,bodyDigest),page);
    const messages = [{paired:id.pin,certificate:id.der.toString("hex"),binding:binding.toString("hex"),tls:[1,1]},
      row(0,"G",bodyDigest),row(1,"X",sum("0"))];
    files[role] = file(role+".ndjson",Buffer.from(messages.map(x=>JSON.stringify(x)).join("\n")));
    return {role,pin:id.pin,use_digest:bodyDigest,received_at_ms:1,use_at_ms:2,terminal_ms:3,release_ms:4};
  }
  const staticFiles = {
    build:{scope,android_apk:sum("a"),android_native:sum("b"),cargo_lock:sum("c"),
      peer_binaries:peerBinaries,peer_pins:current.partnerPins},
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
    traffic:{scope,rows_scored:1,shared_probe:peerRoles.map(role=>({
      ...transcript(role),verified_fragment:bodyDigest,verified_uses:1,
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
    compatibility:{scope,parent_mt:git("1"),parent_ne:git("2"),test_tree:git("3"),
      platforms:["linux-x64","macos-arm64","windows-x64"],fixture:{signed_inputs:1,terminal_exit:0,corrupt_copy_exit:1}},
    ci:{scope,jobs:expectedJobNames.map((key,i)=>{
      const [dir,name] = key.split(".yml/");
      return {id:i+1,workflow:dir+".yml",name,conclusion:"success",head_sha:current.commit,
        checkout_sha:current.commit,checkout_tree:current.tree};
    })},
  };
  for (const [name, value] of Object.entries(staticFiles)) {
    files[name] = file(name+".json",name==="protocol" && protocolPath ? readFileSync(protocol) : json(value));
  }
  const {commit,tree,desktop,helper:helperPin}=scope;
  const index = file("INDEX.json",json({schema:2,commit,tree,desktop,helper:helperPin,files}));
  const route = {app:helper,client_sha256:current.helper,full_run_evidence_sha256:index,
    planned_wire_bytes:current.peerBudgets,
    ...Object.fromEntries(peerRoles.map(role=>[role,{pin:ids[role].pin}]))};
  const routePin = hash(json(route));
  writeFileSync(join(profile,"route.json"), json(route));
  const packet = {mode:"score-four",n:128,protocol:wireProtocol,files:inputs,root:join(profile,"never-opened")};
  const config = {route_sha256:routePin,packet,python:helper,runtime:join(profile,"runtime"),
    package:"Kvalah.MT01."+"1".repeat(32),sid:sum("1"),uuid:"GPU-11111111-1111-1111-1111-111111111111",
    excluded:["a","b","c"].map(name=>join(profile,name))};
  const recipe = hash(json(config));
  writeFileSync(join(profile,"memory.json"),json(config));
  writeFileSync(join(profile,"leaf.der"),ids.msi.der);
  const observations = (grant, now, modify = x => x) => ({
    schema:1,observations:Object.entries(ids).map(([role,id])=>{
      const payload = json(modify({role,scope:sessionScope(grant,current),
        binary:role==="msi"?current.desktop:peerBinaries[role],
        observed_ms:now-5,expires_ms:now+500,resource_holder:null,remaining_bytes:65536,
        debt_percent_ms:0,planned_bytes:32768}));
      const signature = id.sign(Buffer.concat([Buffer.from("KVALAH/MT01/current-readiness/1\0"),payload]));
      return {leaf:id.der.toString("base64"),payload:payload.toString("base64"),signature:signature.toString("base64")};
    }),
  });
  return {profile,evidence,index,packet,routePin,recipe,current,staticFiles,observations,identity:ids.msi.pin};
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
