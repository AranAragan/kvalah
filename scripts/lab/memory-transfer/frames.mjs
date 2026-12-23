// Local signed supervisor protocol. No control connection to a Worker.
import {begin,online,readAuthority,readGrantProof} from "./stream.mjs";
import {requireFullRun, requiresFullGate} from "./full-run-gate.mjs";
import {assertAcceptedShort, assertVerifiedCudaUse} from "./short-transition.mjs";
import {assertCudaStartupIsolation} from "./short-isolation.mjs";
import {createHash, createPublicKey, verify} from "node:crypto";
import {closeSync, existsSync, fsyncSync, openSync, readFileSync, writeSync} from "node:fs";
import {join, isAbsolute} from "node:path";
import {execFile,spawn} from "node:child_process";
import {createInterface} from "node:readline";
import {promisify} from "node:util";

const hash=b=>createHash("sha256").update(b).digest("hex");
function check(ok, reason, code = "frame_validation") {
  if (!ok) throw Object.assign(new Error(reason), {observationCode:code});
}
const [exe,profile,approved,recipe]=process.argv.slice(2);
check(isAbsolute(exe)&&isAbsolute(profile)&&hash(readFileSync(exe))===approved,"binary pin");
const file=join(profile,"memory.json");
const bytes=readFileSync(file);
check(hash(bytes)===recipe,"recipe pin");
const config=JSON.parse(bytes);
const {mode,n}=config.packet;
const protectedShort=["score-short","score-short-four","score-short-cache-v1"].includes(mode);
const campaign=mode==="score-four"&&n===128;
const protectedRun=protectedShort||campaign;
const routePin = process.argv[6];
check(!existsSync(join(profile,"revoked")),"already used");
async function acceptedShort(expectedGeneration) {
  const {stdout} = await promisify(execFile)(exe,[profile,campaign?"--memory-campaign-result":"--memory-short-result"],
    {windowsHide:true,timeout:campaign?12000:5000,maxBuffer:8192}).catch(()=>{
    throw Object.assign(new Error("native short result is unconfirmed"),
      {observationCode:"acceptance_receipt_unconfirmed"});
  });
  const accepted = JSON.parse(stdout);
  assertAcceptedShort(accepted,expectedGeneration,n,mode);
  return accepted;
}
if(protectedRun){
  check(n===(campaign?128:mode==="score-short"?1:3),"authorized protected row count");
  check(hash(readFileSync(join(profile,"route.json")))===routePin && routePin===config.route_sha256,
    "protected short route pin");
  if(existsSync(join(profile,"consumed"))){
    console.log(JSON.stringify(await acceptedShort(readFileSync(join(profile,"consumed"),"utf8"))));
    process.exit(0);
  }
}
check(!existsSync(join(profile,"consumed")),"already used");
const keyPrefix=Buffer.from("302a300506032b6570032100","hex");
const fd=openSync(join(profile,"frames.ndjson"),"wx");
const errors=openSync(join(profile,"diagnostic.log"),"wx");
let journalSeq = 0;
let prior = null;
const journal=value=>{
  const record=JSON.stringify({journal_seq:journalSeq,previous_sha256:prior,
    mono_ns:process.hrtime.bigint().toString(),...value});
  prior=hash(record);
  writeSync(fd,record.slice(0,-1)+',"record_sha256":"'+prior+'"}\n');
  fsyncSync(fd);
  journalSeq+=1;
};
const diagnosticLimit=8*1024*1024;
let diagnosticBytes=0;
const diagnosticHash=createHash("sha256");
let captureError;
let diagnosticClosed = false;
let broker, child, done, request, row, session, pk, terminal, primaryError;
let shortProof, shortGeneration;
let shortRows = 0;
let seq = 0;
let phase = "checking-authority";
let verifiedTerminal = false;
const expected = mode === "extract" ? 34 : mode === "fit" ? 49 : n + 1;
const started = process.hrtime.bigint();
const errorRecord = error => ({
  code:typeof error.observationCode==="string" ? error.observationCode : "process_or_control_failure",
  reason:String(error.message).slice(0,512),
});
function diagnosticTerminal() {
  if (diagnosticClosed) return;
  fsyncSync(errors);
  diagnosticClosed=true;
  journal({state:"native-diagnostics-closed",bytes:diagnosticBytes,sha256:diagnosticHash.digest("hex"),
    capture_complete:!captureError});
}
function generationMarker(file) {
  if (!existsSync(join(profile,file))) return null;
  const text=readFileSync(join(profile,file),"utf8");
  check(/^[1-9][0-9]{0,19}$/.test(text) && BigInt(text) <= 18446744073709551615n,
    "invalid native generation marker", "generation_mismatch");
  return text;
}
journal({schema:3,start:Date.now(),approved,recipe,route_pin:routePin??null,mode,n});
try {
  let campaignGrant;
  phase = "checking-launch";
  if (!protectedShort && requiresFullGate(mode,n)) {
    const grant = await readGrantProof(exe,profile,config.route_sha256,routePin,recipe,approved)
      .catch(() => null);
    const attempt = {profile,routePin,approved,authority:grant,packet:config.packet};
    requireFullRun(attempt);
    check(campaign && grant.campaign_launcher,"native protected campaign authority required");
    campaignGrant = grant;
  }
  phase = "checking-authority";
  const authority = !protectedRun && config.route_sha256 != null
    ? await readAuthority(exe, profile, config.route_sha256, routePin)
    : null;
  phase = "opening-peers";
  broker = !protectedRun && online(mode) ? await begin(profile, config.packet, routePin, authority) : null;
  // Assert the original consent and deadline again after preparing the peers.
  authority?.validate();
  campaignGrant?.validate();
  phase = "starting-native";
  child = spawn(exe,[profile,campaign?"--memory-campaign-run":protectedShort?"--memory-short-run":"--memory-run"],
    {stdio:["pipe","pipe","pipe"],windowsHide:true,shell:false});
  done = new Promise(resolve => {
    let spawnError = null;
    child.once("error", error => { spawnError = error.code??"spawn_failed"; });
    child.once("close", (code, signal) => resolve({code,signal,spawnFailed:spawnError!==null,spawnError}));
  });
  child.stdin.on("error", () => {});
  function captureFailed(error) {
    if (captureError) return;
    captureError=Object.assign(new Error("native diagnostic capture failed", {cause:error}),
      {observationCode:"diagnostic_capture_failed"});
    child.stdin.destroy();
  }
  child.stderr.on("data", chunk => {
    if (captureError) return;
    try {
      check(diagnosticBytes+chunk.length<=diagnosticLimit,"native diagnostics exceed capture limit");
      const bytes=writeSync(errors,chunk);
      check(bytes===chunk.length,"partial native diagnostic write");
      diagnosticHash.update(chunk);
      diagnosticBytes+=bytes;
    } catch (error) {
      captureFailed(error);
    }
  });
  child.stderr.on("error",captureFailed);
  journal({state:"native-launch",pid:child.pid ?? null,generation:campaignGrant?.generation??null});
  phase = "receiving-frames";
  const stream=createInterface({input:child.stdout,crlfDelay:Infinity});
  for await (const line of stream){
    check(line.length<16384 && !terminal && seq<=expected,"frame boundary");
    const envelope=JSON.parse(line);
    const payload=Buffer.from(envelope.receipt,"base64");
    const key=Buffer.from(envelope.key,"base64");
    check(key.length===32&&(!pk||pk.equals(key)),"same process signing key");
    const leaf=createPublicKey({key:Buffer.concat([keyPrefix,key]),type:"spki",format:"der"});
    check(verify(null,payload,leaf,Buffer.from(envelope.signature,"base64")),"signature");
    const msg=JSON.parse(payload);
    if(seq===0){
      pk=key;
      session=msg.session;
      check(typeof session==="string" && msg.payload.data?.data?.container===true,"sandbox");
      if(protectedRun) assertCudaStartupIsolation(msg.payload.data,mode);
    }
    check(msg.session===session&&msg.payload.seq===seq&&msg.payload.role===(mode==="fit"?"train":"evaluate"),"out of order");
    check(msg.budget.gpu_target_pct<=25&&msg.budget.cpu_target_pct<=25&&msg.budget.daily_hours<=24,"limits");
    check(msg.free_bytes>=msg.budget.memory_floor&&msg.ram_available>=msg.budget.ram_floor,"reserve");
    check(process.hrtime.bigint()-started<1500000000000n && msg.budget.wall_ms>0,"window");
    terminal=msg.payload.data.terminal;
    check(Boolean(terminal)===(seq===expected),"unexpected terminal");
    const arrival=process.hrtime.bigint();
    if(broker&&seq>0&&!terminal){
      const r=msg.payload.data.data;
      check(r.row===seq-1 && row.i===r.row && row.row_digest===r.digest && r.hits*3072===row.bytes,"generation binding");
    }
    if(protectedRun&&seq>0&&!terminal){
      shortProof ??= JSON.parse(readFileSync(join(profile,"short-pages.json"),"utf8"));
      shortGeneration ??= readFileSync(join(profile,"consumed"),"utf8");
      assertVerifiedCudaUse(shortProof, shortGeneration, n, seq-1, msg.payload.data.data,mode);
      shortRows+=1;
    }
    if(protectedRun&&terminal)check(shortRows===n,"incomplete protected rows");
    journal({seq,envelope,...(broker&&seq>0&&!terminal?{ttft_us:Number((arrival-request)/1000n)}:{})});
    if(broker&&seq<n){
      request=process.hrtime.bigint();
      phase = "waiting-for-pages";
      row=await broker.supply(seq);
      phase = "receiving-frames";
    }
    seq+=1;
    const message = JSON.stringify({seq,session,op:terminal?"close":"next"})+"\n";
    await new Promise((resolve, reject) => {
      child.stdin.write(message, error => error ? reject(error) : resolve());
    });
    if(terminal)child.stdin.end();
  }
  phase = "validating-terminal";
  const native = await done;
  diagnosticTerminal();
  journal({state:"native-process-terminal",native,generation:shortGeneration??null,
    received_frame_count:seq,signed_terminal_received:!!terminal});
  if (captureError) throw captureError;
  check(!native.spawnFailed, "native process did not start", "native_spawn_failed");
  check(native.signal===null, "native process terminated by signal", "native_signal_exit");
  check(native.code===0, "native process exited before acceptance", "native_nonzero_exit");
  check(terminal?.frozen===true, "signed terminal frame unconfirmed", "terminal_frame_missing");
  const consumeGeneration=generationMarker("consumed");
  const terminalGeneration=generationMarker("terminal");
  journal({state:"native-markers",consumed_generation:consumeGeneration,terminal_generation:terminalGeneration});
  check(terminalGeneration!==null, "native terminal marker unconfirmed", "terminal_marker_missing");
  check(terminalGeneration===consumeGeneration, "terminal generation mismatch", "generation_mismatch");
  let accepted;
  if(protectedRun){
    check(terminalGeneration===shortGeneration, "short terminal generation mismatch", "generation_mismatch");
    phase="verifying-accepted-receipt";
    accepted=await acceptedShort(shortGeneration);
  }
  verifiedTerminal = true;
  phase = "closing-peers";
  if(broker)await broker.close();
  const elapsed = Number((process.hrtime.bigint() - started) / 1000000n);
  journal({end:Date.now(),state:"closed",seq,terminal,status:native.code,native,verifiedTerminal,session,elapsed,accepted:accepted?.sha256});
  console.log(JSON.stringify({approved,recipe,mode,seq,session,status:native.code,elapsed,accepted:accepted?.sha256}));
} catch(err) {
  primaryError = err;
  // The Desktop supervisor retains responsibility for Stop, Job drain and settlement.
  // Losing the control pipe is a cancellation request, never proof of cleanup.
  child?.stdin.destroy();
  try {
    journal({state:"first-failure",phase,seq,pid:child?.pid??null,generation:shortGeneration??null,
      error:errorRecord(err)});
    if (child) journal({state:"control-pipe-closed",phase,pid:child.pid??null});
    const native = done ? await done : null;
    diagnosticTerminal();
    journal({state:"reconcile",phase,seq,exit:native?.code ?? null,native,verifiedTerminal});
  } catch (journalError) {
    primaryError = new AggregateError([err, journalError], "attempt and journal failed");
    throw primaryError;
  }
  throw err;
} finally {
  try {
    if (broker) {
      journal({state:"peer-cleanup-requested"});
      await broker.stop();
      journal({state:"peer-cleanup-returned"});
    }
  } catch (cleanup) {
    try { journal({state:"peer-cleanup-failed",error:errorRecord(cleanup)}); } catch {}
    if (primaryError) throw new AggregateError([primaryError, cleanup], "attempt and peer cleanup failed");
    throw cleanup;
  } finally {
    closeSync(errors);
    closeSync(fd);
  }
}
