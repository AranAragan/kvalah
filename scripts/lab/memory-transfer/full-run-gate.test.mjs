import assert from "node:assert/strict";
import {createHash} from "node:crypto";
import {mkdtempSync, readFileSync, rmSync, writeFileSync} from "node:fs";
import {tmpdir} from "node:os";
import {join} from "node:path";
import {spawnSync} from "node:child_process";
import test from "node:test";
import {fileURLToPath} from "node:url";
import {checkReadiness, requireFullRun, requiresFullGate, sources} from "./full-run-gate.mjs";

test("each absent source independently closes readiness", () => {
  const malformed = Object.fromEntries(sources.map(name => [name, {pass:true}]));
  for(const name of sources){
    const present = {...malformed};
    delete present[name];
    assert.ok(checkReadiness(present, {}).includes(name));
  }
  assert.deepEqual(checkReadiness(malformed, {}), sources);
});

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
  const build={scope:bound,android_apk:sum("e"),android_native:sum("f"),cargo_lock:sum("a")};
  assert.ok(!checkReadiness({build},run).includes("build"));
  assert.ok(checkReadiness({build},{...run,helper:sum("a")}).includes("build"));
  assert.ok(checkReadiness({build},{...run,tree:git("e")}).includes("build"));
});

test("Stop proof requires each observed phase and a matching terminal generation", () => {
  const attempts=["before-owner","before-first-byte","partial-frame","isolated-loading","executing"]
    .map(phase=>({phase,generation:3,terminal_generation:3,next_generation:4,stop_exit:0,result_commits:0,
      phase_ms:1,kernel_at_ms:2,stop_ms:3,ack_ms:4,kernel_done_ms:5,terminal_ms:6,
      quiescent_ms:7,settled_ms:8,release_ms:9,readmit_ms:10}));
  const check = rows => checkReadiness({stop:{scope:bound,attempts:rows}},run).includes("stop");
  assert.equal(check(attempts),false);
  for(const phase of attempts.map(e=>e.phase))assert.equal(check(attempts.filter(e=>e.phase!==phase)),true);
  assert.equal(check(attempts.map(e=>({...e,terminal_generation:4}))),true);
  assert.equal(check(attempts.map(e=>({...e,kernel_done_ms:3}))),true);
});
