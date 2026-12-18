// Local signed supervisor protocol. No control connection to a Worker.
import {begin,online,readAuthority,readGrantProof} from "./stream.mjs";
import {requireFullRun, requireShortRun, requiresFullGate} from "./full-run-gate.mjs";
import {createHash, createPublicKey, verify} from "node:crypto";
import {closeSync, existsSync, fsyncSync, openSync, readFileSync, writeSync} from "node:fs";
import {join, isAbsolute} from "node:path";
import {spawn} from "node:child_process";
import {createInterface} from "node:readline";

const hash=b=>createHash("sha256").update(b).digest("hex");
const check=(ok, reason)=>{if(!ok) throw Error(reason)};
const [exe,profile,approved,recipe]=process.argv.slice(2);
check(isAbsolute(exe)&&isAbsolute(profile)&&hash(readFileSync(exe))===approved,"binary pin");
const file=join(profile,"memory.json");
const bytes=readFileSync(file);
check(hash(bytes)===recipe,"recipe pin");
const config=JSON.parse(bytes);
const {mode,n}=config.packet;
check(!existsSync(join(profile,"consumed"))&&!existsSync(join(profile,"revoked")),"already used");
const keyPrefix=Buffer.from("302a300506032b6570032100","hex");
const fd=openSync(join(profile,"frames.ndjson"),"wx");
const journal=value=>{
  writeSync(fd,JSON.stringify({mono_ns:process.hrtime.bigint().toString(),...value})+"\n");
  fsyncSync(fd);
};
const errors=openSync(join(profile,"diagnostic.log"),"wx");
const routePin = process.argv[6];
let broker, child, done, request, row, session, pk, terminal, primaryError;
let seq = 0;
let phase = "checking-authority";
let verifiedTerminal = false;
const expected = mode === "extract" ? 34 : mode === "fit" ? 49 : n + 1;
const started = process.hrtime.bigint();
journal({schema:2,start:Date.now(),approved,recipe,mode,n});
try {
  phase = "checking-launch";
  if (requiresFullGate(mode,n) || mode === "score-short") {
    const grant = await readGrantProof(exe,profile,config.route_sha256,routePin,recipe,approved)
      .catch(() => null);
    const attempt = {profile,routePin,approved,authority:grant,packet:config.packet};
    if (mode === "score-short") requireShortRun(attempt);
    else requireFullRun(attempt);
  }
  phase = "checking-authority";
  const authority = config.route_sha256 != null
    ? await readAuthority(exe, profile, config.route_sha256, routePin)
    : null;
  phase = "opening-peers";
  broker = online(mode) ? await begin(profile, config.packet, routePin, authority) : null;
  // Assert the original consent and deadline again after preparing the peers.
  authority?.validate();
  phase = "starting-native";
  child = spawn(exe,[profile,"--memory-run"],{stdio:["pipe","pipe",errors],windowsHide:true,shell:false});
  done = new Promise(resolve => {
    let spawnFailed = false;
    child.once("error", () => { spawnFailed = true; });
    child.once("close", (code, signal) => resolve({code,signal,spawnFailed}));
  });
  child.stdin.on("error", () => {});
  journal({state:"native-launch",pid:child.pid ?? null});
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
      if (mode === "score-short") check(r.read_bytes === row.bytes && row.bytes > 0, "short scorer did not read the verified page");
    }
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
  check(native.code===0 && native.signal===null && !native.spawnFailed &&
    terminal?.frozen===true && existsSync(join(profile,"terminal")),"unconfirmed");
  check(readFileSync(join(profile,"terminal")).equals(readFileSync(join(profile,"consumed"))),"generation");
  verifiedTerminal = true;
  phase = "closing-peers";
  if(broker)await broker.close();
  const elapsed = Number((process.hrtime.bigint() - started) / 1000000n);
  journal({end:Date.now(),state:"closed",seq,terminal,status:native.code,native,verifiedTerminal,session,elapsed});
  console.log(JSON.stringify({approved,recipe,mode,seq,session,status:native.code,elapsed}));
} catch(err) {
  primaryError = err;
  // The Desktop supervisor retains responsibility for draining and settlement.
  child?.stdin.destroy();
  try {
    const native = done ? await done : null;
    journal({state:"reconcile",phase,seq,exit:native?.code ?? null,native,verifiedTerminal});
  } catch (journalError) {
    primaryError = new AggregateError([err, journalError], "attempt and journal failed");
    throw primaryError;
  }
  throw err;
} finally {
  try {
    if (broker) await broker.stop();
  } catch (cleanup) {
    if (primaryError) throw new AggregateError([primaryError, cleanup], "attempt and peer cleanup failed");
    throw cleanup;
  } finally {
    closeSync(errors);
    closeSync(fd);
  }
}
