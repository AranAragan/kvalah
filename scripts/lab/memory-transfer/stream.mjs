// MT01 bounded vector client. Never send prompts, answer indices or model files.
import {createHash, randomBytes} from "node:crypto";
import {createInterface} from "node:readline";
import {spawn} from "node:child_process";
import {readFileSync as read,writeFileSync as write,existsSync,appendFileSync,lstatSync} from "node:fs";
import {isAbsolute, join} from "node:path";
import {once} from "node:events";
import {checkTranscript} from "./receipts.mjs";
import {VerifiedRows} from "./verified-rows.mjs";
import {generation} from "./session-readiness.mjs";

const now=()=>process.hrtime.bigint();
const us=t=>Number((now()-t)/1000n);
const sha=b=>createHash("sha256").update(b).digest("hex");
const check=(ok,msg)=>{ if(!ok) throw Error(msg) };
const protocol="728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51";
const appPin="ce6edc5eabfcf9233446cc15abe11d0cf4462f9ed00b16a317b0bc48cef74f13";
const bankPin="9f91b1da22d6cd07696a3bc454ef4743221af37b0e89fee609a0bceb58aa7681";
const rowsPin="bbeefd6e3b5ea8522633db74af125df21a22221143e085db98a2de324beef1f1";
const permitted=["score-local","score-three","score-four","score-phone","score-drop","score-short"];
const routeAuthorities = new WeakSet();
const reader=(path,pin)=>{
  const bytes=read(path);
  check(sha(bytes)===pin,"input digest");
  return JSON.parse(bytes);
};
export const online=mode=>permitted.includes(mode);

function route(key,mode) {
  const all=["msi","rog","mac","s21"];
  const score=node=>sha(Buffer.concat([Buffer.from("MT01/placement/v1"),Buffer.from(protocol+key,"hex"),Buffer.from(node)]));
  const rank=all.slice(0,mode==="score-three"?3:4).sort((a,b)=>score(b).localeCompare(score(a)));
  if(mode==="score-local"||(mode==="score-phone"&&rank[0]!=="s21"))return ["msi"];
  return rank;
}
function body(dir,id){
  const path=join(dir,id),info=lstatSync(path);
  check(info.isFile()&&!info.isSymbolicLink()&&info.size===3072,"row extent");
  const b=read(path);
  check(b.length===3072&&sha(b)===id,"row mismatch");
  return b;
}
async function authorityCommand(exe, args) {
  const processResult = spawn(exe, args, {
    shell: false, windowsHide: true, stdio: ["ignore", "pipe", "ignore"],
  });
  const closed = once(processResult, "close");
  closed.catch(() => {});
  let output = "";
  const timer = setTimeout(() => processResult.kill(), 10_000);
  try {
    for await (const part of processResult.stdout) {
      output += part.toString("utf8");
      check(output.length <= 2048, "local authority response");
    }
    const [code] = await closed;
    check(code === 0, "local route authorization denied");
  } catch (error) {
    if (processResult.exitCode === null) processResult.kill();
    await closed.catch(() => {});
    throw error;
  } finally {
    clearTimeout(timer);
  }
  return output;
}

export async function readGrantProof(exe, profile, approvedRoute, routePin, recipe, approved) {
  check(/^[0-9a-f]{64}$/.test(approvedRoute) && approvedRoute === routePin, "unapproved route");
  const host = process.env.KVALAH_LAB_AUTHORITY_DIR;
  check(typeof host === "string" && isAbsolute(host), "missing local authority");
  const proof = JSON.parse(await authorityCommand(exe, [profile, "--memory-grant-proof", approvedRoute]));
  check(generation(proof.generation) && Number.isSafeInteger(proof.issued) &&
    Number.isSafeInteger(proof.expires) && proof.expires - proof.issued <= 1500 &&
    /^[0-9a-f]{64}$/.test(proof.profile) && proof.config === recipe &&
    proof.route === routePin && proof.desktop === approved, "grant proof");
  const limits = join(host, "lab-compute-limits-v1.json");
  const stored = join(host, "mt01-score-grant-"+proof.profile+".json");
  const initialWall = Date.now();
  const start = now();
  function validate() {
    const wall = Date.now();
    check(wall >= initialWall && wall >= proof.issued * 1000 && wall < proof.expires * 1000 &&
      us(start) < (proof.expires * 1000 - initialWall) * 1000 &&
      !existsSync(join(host, "revoked")) && !existsSync(join(profile, "revoked")) &&
      !existsSync(join(profile, "consumed")) && !existsSync(join(profile, "terminal")) &&
      !existsSync(join(profile, "wire-request-v2.json")) &&
      sha(read(join(profile, "memory-consent-v2.json"))) === proof.consent_sha256 &&
      sha(read(stored)) === proof.consent_sha256 &&
      sha(read(join(profile, "host-binding-v1.json"))) === proof.profile &&
      sha(read(join(profile, "memory.json"))) === recipe &&
      (existsSync(limits) ? sha(read(limits)) : null) === proof.limits &&
      sha(read(join(profile, "route.json"))) === routePin, "grant proof lost");
  }
  validate();
  return {...proof, validate};
}

export async function readAuthority(exe, profile, approvedRoute, routePin) {
  check(/^[0-9a-f]{64}$/.test(approvedRoute) && approvedRoute === routePin, "unapproved route");
  const host = process.env.KVALAH_LAB_AUTHORITY_DIR;
  check(typeof host === "string" && isAbsolute(host), "missing local authority");
  const proof = JSON.parse(await authorityCommand(exe, [profile, "--memory-route-authority", approvedRoute]));
  check(generation(proof.generation) &&
    Number.isSafeInteger(proof.expires) && /^[0-9a-f]{64}$/.test(proof.consent_sha256), "route authorization schema");
  check(proof.limits_sha256 === null || /^[0-9a-f]{64}$/.test(proof.limits_sha256),
    "resource policy authorization");
  const limits = join(host, "lab-compute-limits-v1.json");
  const endWall = proof.expires * 1000;
  const duration = endWall - Date.now();
  check(duration > 0 && duration <= 1_500_000, "route grant window");
  const begin = now();
  const initialWall = Date.now();
  function validate() {
    const currentWall = Date.now();
    check(currentWall >= initialWall && currentWall < endWall && us(begin) < duration * 1000 &&
      !existsSync(join(host, "revoked")) && !existsSync(join(profile, "revoked")) &&
      sha(read(join(profile, "memory-consent-v2.json"))) === proof.consent_sha256 &&
      sha(read(join(profile, "route.json"))) === approvedRoute &&
      (existsSync(limits) ? sha(read(limits)) : null) === proof.limits_sha256,
      "route authority lost");
  }
  validate();
  const authority = Object.freeze({
    validate, generation: proof.generation, consentDigest: proof.consent_sha256,
    input: proof.input,
    async reserve(requests) {
      validate();
      const ticket = JSON.parse(await authorityCommand(exe,
        [profile, "--memory-traffic-reserve", approvedRoute, JSON.stringify(requests)]));
      check(ticket.generation === proof.generation && requests.every(({peer}) =>
        Number.isSafeInteger(ticket.limits?.[peer]) && ticket.limits[peer] > 0), "traffic reservation");
      return ticket.limits;
    },
    finish(peer, run, receipt) {
      return authorityCommand(exe, [profile, "--memory-traffic-finish", approvedRoute, peer, run, receipt ?? "-"]);
    }
  });
  routeAuthorities.add(authority);
  return authority;
}

class PeerEnded extends Error {
  constructor(kind) { super("MT01 peer connection ended"); this.kind = kind; }
}

function channel(conf,peer,dir,name,validate,cacheLimit,authority,run,limit) {
  validate();
  const rx=join(conf.home,"received-"+run);
  const file=join(dir,name+".ndjson");
  check(!existsSync(rx)&&!existsSync(file)&&/^[0-9a-f]{64}$/.test(peer.pin),"fresh store");
  const proc=spawn(conf.app,["pull",peer.address,"-",peer.pin,protocol,run,
    String(limit),authority.generation],{cwd:conf.home,stdio:["pipe","pipe","pipe"],windowsHide:true});
  const reader = createInterface({input:proc.stdout});
  const lines=reader[Symbol.asyncIterator]();
  let wireReport = null;
  let repeatedReport = false;
  reader.on("line", line => {
    if (!line.startsWith('{"wire_usage":')) return;
    if (wireReport !== null || line.length > 2064) repeatedReport = true;
    wireReport = line;
  });
  let settled;
  const settle = () => {
    settled ??= (async () => {
      if (!authority) return;
      let receipt = null;
      if (!repeatedReport && wireReport !== null) {
        try {
          const value = JSON.parse(wireReport).wire_usage;
          if (value) receipt = JSON.stringify(value);
        } catch {
          repeatedReport = true;
        }
      }
      await authority.finish(name,run,receipt);
      const record = JSON.stringify({limit, run, receipt, settled:true});
      appendFileSync(join(dir,name+"-wire.ndjson"),record+"\n");
    })();
    return settled;
  };
  proc.stderr.on("data",b=>appendFileSync(join(dir,name+".log"),b));
  const entries=[];
  const end=once(proc,"close");
  // Keep the rejection observed even if the caller is waiting on stdout.
  end.catch(() => {});
  const cache = new VerifiedRows(cacheLimit);
  const faultJournal = join(dir,name+"-interruption.ndjson");
  let interrupted = false;
  let stopping = false;
  proc.stdin.on("error", () => {});
  async function receive(){
    const line=await lines.next();
    if (stopping) throw Error("local MT01 transfer cancelled");
    check(!line.done&&line.value.length<8192,"closed "+name);
    const v=JSON.parse(line.value);
    if (v.wire_usage !== undefined) return receive();
    if (v.test_partial !== undefined) {
      check(v.test_partial === 1536 && /^[0-9a-f]{64}$/.test(v.id) &&
        Number.isSafeInteger(v.seq) && v.seq === entries.length-1 &&
        !existsSync(join(rx,v.id)), "partial body must never enter the receive store");
      appendFileSync(faultJournal,line.value+"\n");
      return receive();
    }
    if (v.peer_ended !== undefined) {
      check(["UnexpectedEof","ConnectionReset","ConnectionAborted","BrokenPipe",
        "TimedOut","WouldBlock"].includes(v.peer_ended), "unknown transport failure");
      appendFileSync(faultJournal,line.value+"\n");
      interrupted = true;
      throw new PeerEnded(v.peer_ended);
    }
    appendFileSync(file,line.value+"\n");entries.push(v);
    return v;
  }
  async function batch(kind,ids, fault = false){
    const result=[];
    for(let i=0;i<ids.length;i+=16){
      const chunk=ids.slice(i,i+16);
      const start=entries.length-1;
      validate();
      await new Promise((resolve, reject) => proc.stdin.write(
        (fault ? "test-short-read" : kind)+" "+chunk.join(" ")+"\n",
        error => error ? reject(error) : resolve(),
      ));
      for(const [j,id] of chunk.entries()){
        const p=await receive();
        check(p.op===kind&&p.seq===start+j&&p.id===id&&p.first===start&&p.count===chunk.length,"receipt pairing");
        result.push(p);
      }
    }
    return result;
  }
  return {
    async open(){
      const start=now();
      const v=await receive();
      check(v.paired===peer.pin,"server");
      write(join(dir,name+"-link.json"),JSON.stringify({run,pin:peer.pin,open_us:us(start)}),{flag:"wx"});
    },
    async seed(sources){
      const ids=Array.from(sources);
      for(let i=0;i<ids.length;i+=16){
        const exists=await batch("H",ids.slice(i,i+16));
        const fresh=exists.filter(p=>p.status===0).map(p=>p.id);
        const stored=await batch("P",fresh);
        check(stored.every(p=>p.status===2),"new object");
      }
    },
    async get(ids, inject = false){
      validate();
      const found = new Map();
      const missing = [];
      for (const id of ids) {
        const item = cache.get(id);
        if (item) found.set(id, {...item, cached:true});
        else missing.push(id);
      }
      const receivedAt = now();
      if (inject) {
        check(missing.length > 0, "interruption needs a real uncached read");
        await batch("G", [missing[0]], true);
        throw new Error("short-read probe unexpectedly succeeded");
      }
      const reads = await batch("G", missing);
      const wire_us = us(receivedAt);
      check(reads.every(p=>p.status===1&&["stored","existing"].includes(p.body)),"miss");
      const hashAt = now();
      for (const read of reads) {
        // The Rust client has verified this response against the current TLS
        // binding. Independently check the saved bytes before accepting them.
        const item = {data:body(rx,read.id),run,sequence:read.seq};
        cache.put(read.id, item);
        found.set(read.id, {...item, cached:false});
      }
      validate();
      return {items:ids.map(id=>found.get(id)), wire_us, local_verify_us:us(hashAt)};
    },
    async close(){
      await batch("X",["0".repeat(64)]);
      proc.stdin.end();
      const [exit]=await end;
      await settle();
      check(exit===0 && (!authority || wireReport !== null && !repeatedReport),"close");
      cache.clear();
      const stats=checkTranscript(entries,peer.pin,rx);
      write(join(dir,name+"-checked.json"),JSON.stringify(stats),{flag:"wx"});
    },
    async drainInterrupted(){
      check(interrupted, "unexplained peer termination");
      cache.clear();
      proc.stdin.destroy();
      const [exit] = await end;
      await settle();
      check(exit !== 0, "interrupted client falsely reported success");
    },
    abort() {
      if (!stopping) {
        stopping = true;
        cache.clear();
        if (!proc.stdin.destroyed && !proc.stdin.writableEnded) proc.stdin.end("cancel\n");
      }
      return end.then(settle, async error => {
        try { await settle(); }
        catch (settlement) { throw new AggregateError([error, settlement], "peer exit and traffic settlement failed"); }
        throw error;
      });
    }
  };
}

export async function begin(profile,packet,routePin,authority = null) {
  const {mode,n,root,files}=packet;
  const short = mode === "score-short";
  check(online(mode)&&packet.protocol===protocol&&files["bank.json"]===bankPin,"contract");
  check(n === (short ? 1 : 128), "row count");
  check(routeAuthorities.has(authority), "native route authority");
  if (short) check(authority?.input === files["rows.json"], "one-row grant");
  const config=reader(join(profile,"route.json"),routePin);
  const {ids}=reader(join(root,"bank.json"),bankPin);
  const rows=reader(join(root,"rows.json"),short ? files["rows.json"] : rowsPin);
  const cacheLimit = config.verified_cache_rows ?? 0;
  const seedPolicy = config.seed_policy ?? "populate";
  const clientDigest = config.client_sha256 ?? appPin;
  const failover = config.s21_failover ?? "planned";
  const testDrop = config.s21_test_drop_at;
  if (short) check(cacheLimit === 0 && seedPolicy === "already_placed" &&
    testDrop === undefined && config.s21_failover === undefined, "short read-only route");
  check(["planned","replica","none"].includes(failover) &&
    (failover === "planned" || (authority && mode === "score-drop")) &&
    (testDrop === undefined || (failover !== "planned" &&
      Number.isSafeInteger(testDrop) && testDrop >= 0 && testDrop < 128)),
  "unapproved S21 failure scenario");
  check(mode === "score-local" || authority, "distributed route authority");
  const validate = authority ? authority.validate : () => {};
  check(isAbsolute(config.home) && isAbsolute(config.app) &&
    /^[0-9a-f]{64}$/.test(clientDigest) &&
    Object.keys(ids).length===1200 && rows.length===n &&
    sha(read(config.app))===clientDigest, "pinned plan");
  check(Number.isSafeInteger(cacheLimit) && cacheLimit >= 0 && cacheLimit <= 512 &&
    (seedPolicy === "populate" || seedPolicy === "already_placed") &&
    (authority || (cacheLimit === 0 && clientDigest === appPin && seedPolicy === "populate")),
  "cache, placement and runtime must be approved by the local authority");
  validate();
  const peers={};
  const sends={};
  const hits = row => row.query.map(group => group.find(key => Object.hasOwn(ids,key))).filter(Boolean);
  const keys = short ? new Set(hits(rows[0])) : Object.keys(ids);
  for(const key of keys){
    const rank=route(key,mode);
    const replica = mode === "score-drop" && rank[0] === "s21" && failover !== "none";
    for(const node of rank.slice(0,replica?2:1)){
      if(node!=="msi")(sends[node]??=new Set()).add(ids[key]);
    }
  }
  const names=["rog","mac","s21"].filter(node=>node in sends);
  if (short) {
    check(names.length > 0 && Object.keys(config.short_reads ?? {}).length === names.length &&
      names.every(role => Array.isArray(config.short_reads[role]) &&
        JSON.stringify([...config.short_reads[role]].sort()) === JSON.stringify([...sends[role]].sort())),
    "one-row fragment plan");
  }
  const plan=names.map(peer=>({peer,run:randomBytes(8).toString("hex"),
    commands:1+(seedPolicy==="populate"?2*sends[peer].size:0)}));
  const requested=new Map(plan.map(item=>[item.peer,item]));
  for(const row of rows){
    const reads=new Map();
    for(const key of hits(row)){
      const rank=route(key,mode);
      const copies=mode==="score-drop"&&rank[0]==="s21"&&failover!=="none"?2:1;
      for(const peer of rank.slice(0,copies)){
        if(!requested.has(peer))continue;
        if(!reads.has(peer))reads.set(peer,new Set());
        reads.get(peer).add(ids[key]);
      }
    }
    for(const [peer,objects] of reads)requested.get(peer).commands+=objects.size;
  }
  for(const {peer,run} of plan){
    check(/^[0-9a-f]{64}$/.test(config[peer]?.pin) &&
      !existsSync(join(config.home,"received-"+run)) &&
      !existsSync(join(profile,peer+".ndjson")), "fresh route");
  }
  const log=join(profile,"route.ndjson");
  const keepAlive = authority ? setInterval(() => {
    try { validate(); }
    catch {
      stop().catch(() => {});
    }
  }, 250) : null;
  keepAlive?.unref();
  let stopped;
  const stop = () => {
    if (keepAlive) clearInterval(keepAlive);
    stopped ??= Promise.allSettled(Object.values(peers).map(peer => peer.abort()))
      .then(results => {
        const failed = results.filter(result => result.status === "rejected");
        if (failed.length) throw new AggregateError(failed.map(result => result.reason), "peer cleanup failed");
      });
    return stopped;
  };
  let next=0;
  let switched = false;
  try {
    const opening=now();
    const limits = plan.length ? await authority.reserve(plan) : {};
    for(const {peer,run} of plan){
      check(!stopped, "local MT01 transfer cancelled before peer admission");
      peers[peer]=channel(config,config[peer],profile,peer,validate,cacheLimit,authority,run,limits[peer]);
      requested.delete(peer);
    }
    await Promise.all(Object.values(peers).map(c=>c.open()));
    if (seedPolicy === "populate") {
      await Promise.all(Object.entries(peers).map(([name,node])=>node.seed(sends[name])));
    }
    write(log,JSON.stringify({mode,prepare_us:us(opening),sources:Object.keys(peers),
      ...(authority ? {generation:authority.generation,cache_rows_per_peer:cacheLimit,
        seed_policy:seedPolicy,s21_failover:failover} : {})})+"\n",{flag:"wx"});
    return {
      async supply(i){
        validate();
        check(i===next++&&i<n,"row order");
        if(i===64&&mode==="score-drop"&&failover==="planned"){
          await peers.s21.close();delete peers.s21;
        }
        const start=now();
        const remote={};
        const needs=[];
        const assignments = () => {
          const groups = new Map();
          const refs = [];
          for (const {rank,id} of needs) {
            const substitute = mode === "score-drop" && rank[0] === "s21" &&
              ((failover === "planned" && i >= 64) || switched);
            const node = substitute ? rank[1] : rank[0];
            if (!groups.has(node)) groups.set(node,new Set());
            groups.get(node).add(id);
            refs.push(node+id);
          }
          return {groups,refs};
        };
        for(const key of hits(rows[i])){
          const rank=route(key,mode);
          needs.push({rank,id:ids[key]});
        }
        const pages=new Map(), provenance={}, groups={};
        async function fetch([node,unique], inject = false) {
          const keys=Array.from(unique);
          if (node === "msi") {
            for (const id of keys) pages.set(node+id,body(join(config.home,"fragments"),id));
            remote[node] = (remote[node] ?? 0) + keys.length;
          } else {
            const batch = await peers[node].get(keys, inject);
            const history = provenance[node] ??= [];
            let reads = 0;
            for (const [i, id] of keys.entries()) {
              const {data, run, sequence, cached} = batch.items[i];
              pages.set(node+id, data);
              history.push({id,run,sequence,cached});
              if (!cached) reads++;
            }
            remote[node] = (remote[node] ?? 0) + reads;
            const timing = groups[node] ??= {wire_us: 0, local_verify_us: 0};
            timing.wire_us += batch.wire_us;
            timing.local_verify_us += batch.local_verify_us;
          }
        }
        let request = assignments();
        if (i === testDrop) check(request.groups.has("s21"), "no phone read at the chosen input");
        const attempt = await Promise.allSettled(Array.from(request.groups,
          item=>fetch(item, item[0]==="s21" && i===testDrop)));
        const failed = attempt.flatMap((result,index)=>result.status==="rejected"
          ? [{peer:Array.from(request.groups.keys())[index],error:result.reason}] : []);
        if (failed.length > 0) {
          check(failed.length === 1 && failed[0].peer === "s21" &&
            failed[0].error instanceof PeerEnded && failover !== "planned", "page input not verified");
          validate();
          await peers.s21.drainInterrupted();
          delete peers.s21;
          const failure = {i,peer:"s21",kind:failed[0].error.kind,replica:failover==="replica"};
          appendFileSync(join(profile,"failover.ndjson"),JSON.stringify(failure)+"\n");
          check(failover==="replica","no authorized replica");
          switched = true;
          request = assignments();
          await Promise.all(Array.from(request.groups,([node,ids])=>fetch([node,
            new Set(Array.from(ids).filter(id=>!pages.has(node+id)))])));
        }
        validate();
        const blob=Buffer.concat(request.refs.map(ref=>pages.get(ref)));
        write(join(root,"page-"+i),blob,{flag:"wx"});
        const item={i,remote,bytes:blob.length,row_digest:sha(blob),lookup_us:us(start),
          ...(authority ? {groups,provenance} : {})};
        appendFileSync(log,JSON.stringify(item)+"\n");
        return item;
      },
      async close(){
        check(next===n,"partial run");
        for(const c of Object.values(peers))await c.close();
      },
      stop
    };
  } catch (error) {
    try {
      // A ticket cannot be charged before Desktop writes its one-use marker.
      // If the command failed after that write, reconcile the named operations.
      const unstarted = existsSync(join(profile,"wire-request-v2.json"))
        ? Array.from(requested.values(), ({peer,run}) => authority.finish(peer,run,null))
        : [];
      const retired = await Promise.allSettled([stop(),...unstarted]);
      const failures = retired.filter(result=>result.status==="rejected");
      if(failures.length)throw new AggregateError(failures.map(result=>result.reason), "peer reconciliation");
    } catch (cleanup) {
      throw new AggregateError([error, cleanup], "peer setup and cleanup failed");
    }
    throw error;
  }
}
