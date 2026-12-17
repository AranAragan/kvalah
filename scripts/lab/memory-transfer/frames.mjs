// Local signed supervisor protocol. No control connection to a Worker.
import {begin,online,readAuthority} from "./stream.mjs";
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
const authority = config.route_sha256 !== undefined
  ? await readAuthority(exe, profile, config.route_sha256, routePin)
  : null;
const broker = online(mode) ? await begin(profile, config.packet, routePin, authority) : null;
let request,row;
const child=spawn(exe,[profile,"--memory-run"],{stdio:["pipe","pipe",errors],windowsHide:true,shell:false});
const done=new Promise((resolve,reject)=>{child.once("error",reject);child.once("exit",resolve)});
let session,pk,seq=0,terminal;
const expected=mode==="extract"?34:mode==="fit"?49:n+1;
const started=Date.now();
journal({start:started,approved,recipe,mode,n,pid:child.pid});
try {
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
    check(Date.now()-started<1500000 && msg.budget.wall_ms>0,"window");
    terminal=msg.payload.data.terminal;
    check(Boolean(terminal)===(seq===expected),"unexpected terminal");
    const arrival=process.hrtime.bigint();
    if(broker&&seq>0&&!terminal){
      const r=msg.payload.data.data;
      check(r.row===seq-1 && row.i===r.row && row.row_digest===r.digest && r.hits*3072===row.bytes,"generation binding");
    }
    journal({seq,envelope,...(broker&&seq>0&&!terminal?{ttft_us:Number((arrival-request)/1000n)}:{})});
    if(broker&&seq<n){
      request=process.hrtime.bigint();
      row=await broker.supply(seq);
    }
    seq+=1;
    child.stdin.write(JSON.stringify({seq,session,op:terminal?"close":"next"})+"\n");
    if(terminal)child.stdin.end();
  }
  const status=await done;
  check(status===0&&terminal?.frozen===true&&existsSync(join(profile,"terminal")),"unconfirmed");
  check(readFileSync(join(profile,"terminal")).equals(readFileSync(join(profile,"consumed"))),"generation");
  if(broker)await broker.close();
  journal({end:Date.now(),state:"closed",seq,terminal,status,session});
  console.log(JSON.stringify({approved,recipe,mode,seq,session,status,elapsed:Date.now()-started}));
} catch(err) {
  // Closing stdin does not clear an ambiguous dispatch. Only the Desktop
  // supervisor can prove the process tree drained and settle the debit.
  child.stdin.destroy();
  journal({state:"reconcile",seq,exit:await done.catch(()=>null)});
  throw err;
} finally {
  if(broker)broker.stop();
  closeSync(errors);
  closeSync(fd);
}
