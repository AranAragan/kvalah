import assert from "node:assert/strict";
import {spawnSync} from "node:child_process";
import {createHash} from "node:crypto";
import {mkdtempSync, readFileSync, rmSync, writeFileSync} from "node:fs";
import {tmpdir} from "node:os";
import {join} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";

const sha = bytes => createHash("sha256").update(bytes).digest("hex");
const frames = fileURLToPath(new URL("./frames.mjs", import.meta.url));
const binary = sha(readFileSync(process.execPath));
const generation = "18446744073709551614";

const fixture = `
const {readFileSync, writeFileSync} = require("node:fs");
const {join} = require("node:path");
const {generateKeyPairSync, sign} = require("node:crypto");
const {createInterface} = require("node:readline");
const read = name => readFileSync(join(__dirname, name), "utf8");
const input = JSON.parse(read("fixture.json"));
if (process.argv[2] === "--memory-short-result") {
  console.log(read("fixture-accepted.json"));
  process.exit(0);
}
if (process.argv[2] !== "--memory-short-run") process.exit(2);
if (input.refuseBeforeFrames) {
  require("node:fs").writeSync(2,JSON.stringify({event:"mt013-failure",
    code:"gpu_sample_deadline",phase:"gpu_observation",role:"msi",generation:input.generation,
    pid:process.pid,sequence:0,mono_ns:"10"})+"\\n");
  process.exit(3);
}
const {publicKey, privateKey} = generateKeyPairSync("ed25519");
const key = publicKey.export({format:"der", type:"spki"}).subarray(-32).toString("base64");
writeFileSync(join(__dirname, "consumed"), input.generation, {flag:"wx"});
function emit(seq, data, terminal = null) {
  const content = JSON.stringify({
    session: seq === input.badSessionAt ? "different-session" : "fixture-session",
    budget:{gpu_target_pct:25,cpu_target_pct:25,daily_hours:1,memory_floor:1,ram_floor:1,wall_ms:1000},
    free_bytes:2,ram_available:2,
    payload:{seq,role:"evaluate",data:{data,terminal,pid:123,index:seq,mode:input.mode}},
  });
  const payload = Buffer.from(input.infiniteAt === seq ? content.replace('"infinite"', "1e309") : content);
  const signature = sign(null,payload,privateKey);
  if (seq === input.badSignatureAt) signature[0] ^= 1;
  console.log(JSON.stringify({key,receipt:payload.toString("base64"),signature:signature.toString("base64")}));
}
const denied = ["full_source","alternate_path","unrelated_file","wrong_fragment"]
  .map(role => ({role,source:"win32",code:5}));
if (input.badStartup) denied[0].code = 2;
emit(0, {container:true,capabilities:0,probes:denied.length,access_denials:denied});
const controls = createInterface({input:process.stdin,crlfDelay:Infinity});
controls.on("line", line => {
  const {seq, op} = JSON.parse(line);
  if (op === "close") {
    writeFileSync(join(__dirname,"terminal"),input.generation,{flag:"wx"});
    if (!input.dropAcceptance) writeFileSync(join(__dirname,"fixture-accepted.json"),JSON.stringify({
      format:input.format,generation:input.generation,row_count:3,
      sha256:"ab".repeat(32),replayed:true,gpu_dispatched:false,network_opened:false
    }),{flag:"wx"});
  } else if (seq <= input.rows.length) {
    emit(seq,input.rows[seq-1]);
  } else if (input.eof) {
    controls.close();
    process.stdin.destroy();
  } else {
    emit(seq, null, {frozen:true});
  }
});
`;

function trial(t, {order = [0, 1, 2], ...options} = {}) {
  const profile = mkdtempSync(join(tmpdir(), "kvalah-frame-test-"));
  t.after(() => rmSync(profile, {recursive:true, force:true, maxRetries:3}));
  const route = '{"fixture":"route"}';
  const routePin = sha(route);
  const mode = options.mode ?? "score-short-four";
  const config = JSON.stringify({packet:{mode,n:3},route_sha256:routePin});
  const format = options.format ?? (mode === "score-short-cache-v1" ?
    "kvalah.mt013.cache-qualification-accepted/1" : "kvalah.mt012.short-accepted/1");
  const pages = [96, 7, 18].map((count,i)=>{
    const object = sha("first-fragment"+i);
    return {i,source_index:i+1,row:sha("row"+i),row_digest:sha("page"+i),bytes:count*3072,
      positions:[{position:0,object,read:{object}}]};
  });
  const rows = order.map(i=>{
    const p = pages[i];
    return {row:i,source_index:p.source_index,row_hash:p.row,digest:p.row_digest,read_bytes:p.bytes,
      hits:p.bytes/3072,page_tensor_device:"cuda:0",compute_device:"cuda:0",logits:[0,1,-1,0.25],
      fragment_read:{position:0,offset:0,bytes:3072,sha256:p.positions[0].object,started_ns:"11",finished_ns:"12"},
      ...options.replaceAt?.[i]};
  });
  for(const [name,value] of Object.entries({
    "memory.json":config,"route.json":route,"package.json":'{"main":"fixture.cjs"}',"fixture.cjs":fixture,
    "short-pages.json":JSON.stringify({broker:true,generation:options.proofGeneration??generation,
      selection:options.proofMode??mode,pages}),
    "fixture.json":JSON.stringify({generation,format,rows,mode,badSignatureAt:options.badSignatureAt,badStartup:options.badStartup,
      badSessionAt:options.badSessionAt,infiniteAt:options.infiniteAt,eof:options.eof,
      dropAcceptance:options.dropAcceptance,refuseBeforeFrames:options.refuseBeforeFrames}),
  })) writeFileSync(join(profile,name),value);
  const invoke = () => spawnSync(process.execPath,[frames,process.execPath,profile,binary,sha(config),routePin],{
    encoding:"utf8",timeout:15000,windowsHide:true,
  });
  const native=invoke();
  assert.ifError(native.error);
  return {native,invoke,profile};
}

test("signed frame driver accepts exactly three pages in their sealed order",t=>{
  const {native}=trial(t);
  assert.equal(native.status,0,native.stderr);
  assert.equal(JSON.parse(native.stdout).seq,5);
});

test("an accepted result replays through the native read-only entry point",t=>{
  const {native,invoke,profile}=trial(t);
  assert.equal(native.status,0,native.stderr);
  const journal=readFileSync(join(profile,"frames.ndjson"));
  const replay=invoke();
  assert.equal(replay.status,0,replay.stderr);
  assert.equal(JSON.parse(replay.stdout).replayed,true);
  assert.ok(readFileSync(join(profile,"frames.ndjson")).equals(journal));
});

test("cache qualification requires a separate sealed route and result",t=>{
  const mode = "score-short-cache-v1";
  const {native} = trial(t, {mode});
  assert.equal(native.status,0,native.stderr);
  const wrongProof = trial(t, {mode,proofMode:"score-short-four"}).native;
  assert.notEqual(wrongProof.status,0);
  assert.match(wrongProof.stderr,/verified short CUDA page usage/);
  const wrongResult = trial(t, {mode,format:"kvalah.mt012.short-accepted/1"}).native;
  assert.notEqual(wrongResult.status,0);
  assert.match(wrongResult.stderr,/native short result is unconfirmed/);
});

for(const [label,options,reason] of [
  ["duplicate rows",{order:[0,0,0]},/verified short CUDA page usage/],
  ["reversed rows",{order:[2,1,0]},/verified short CUDA page usage/],
  ["permuted rows",{order:[0,2,1]},/verified short CUDA page usage/],
  ["early terminal",{order:[0,1]},/unexpected terminal/],
  ["missing terminal",{order:[0,1,2],eof:true},/unconfirmed/],
  ["extra row",{order:[0,1,2,0]},/unexpected terminal/],
  ["wrong source index",{replaceAt:{1:{source_index:1}}},/verified short CUDA page usage/],
  ["wrong digest",{replaceAt:{1:{digest:"0".repeat(64)}}},/verified short CUDA page usage/],
  ["wrong row hash",{replaceAt:{1:{row_hash:"1".repeat(64)}}},/verified short CUDA page usage/],
  ["wrong byte count",{replaceAt:{1:{read_bytes:0}}},/verified short CUDA page usage/],
  ["wrong fragment count",{replaceAt:{1:{hits:1}}},/verified short CUDA page usage/],
  ["missing measured read",{replaceAt:{1:{fragment_read:null}}},/verified short CUDA page usage/],
  ["invalid startup denial",{badStartup:true},/CUDA startup denied object/],
  ["nonfinite logits",{replaceAt:{1:{logits:[null,1,2,3]}}},/verified short CUDA page usage/],
  ["overflowing JSON score",{replaceAt:{1:{logits:["infinite",1,2,3]}},infiniteAt:2},/verified short CUDA page usage/],
  ["wrong device",{replaceAt:{1:{compute_device:"cpu"}}},/verified short CUDA page usage/],
  ["foreign generation",{proofGeneration:"8"},/verified short CUDA page usage/],
  ["foreign session",{badSessionAt:2},/out of order/],
  ["invalid frame signature",{badSignatureAt:2},/signature/],
  ["terminal without accepted result",{dropAcceptance:true},/native short result is unconfirmed/],
]){
  test("signed frame driver rejects "+label,t=>{
    const {native}=trial(t,options);
    assert.notEqual(native.status,0,native.stdout);
    assert.match(native.stderr,reason);
  });
}


test("a native refusal before frames preserves primary diagnostics and independent terminal facts",t=>{
  const {native,profile}=trial(t,{refuseBeforeFrames:true});
  assert.notEqual(native.status,0);
  assert.match(native.stderr,/native process exited before acceptance/);
  const raw=readFileSync(join(profile,"diagnostic.log"));
  assert.equal(JSON.parse(raw).code,"gpu_sample_deadline");
  let previous=null;
  const rows=readFileSync(join(profile,"frames.ndjson"),"utf8").trimEnd().split("\n").map((line,at)=>{
    const row=JSON.parse(line);
    const {record_sha256,...payload}=row;
    assert.equal(payload.journal_seq,at);
    assert.equal(payload.previous_sha256,previous);
    assert.equal(record_sha256,sha(JSON.stringify(payload)));
    previous=record_sha256;
    return row;
  });
  const captured=rows.find(row=>row.state==="native-diagnostics-closed");
  assert.equal(captured.sha256,sha(raw));
  assert.equal(captured.capture_complete,true);
  assert.equal(rows.find(row=>row.state==="native-process-terminal").native.code,3);
  assert.equal(rows.find(row=>row.state==="first-failure").error.code,"native_nonzero_exit");
  assert.equal(rows.some(row=>row.state==="closed"||row.state==="native-markers"),false);
});
