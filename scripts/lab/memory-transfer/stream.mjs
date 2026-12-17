// MT01 bounded vector client. Never send prompts, answer indices or model files.
import {createHash, randomBytes} from "node:crypto";
import {createInterface} from "node:readline";
import {spawn} from "node:child_process";
import {readFileSync as read,writeFileSync as write,existsSync,appendFileSync,lstatSync} from "node:fs";
import {isAbsolute, join} from "node:path";
import {once} from "node:events";
import {checkTranscript} from "./receipts.mjs";
import {VerifiedRows} from "./verified-rows.mjs";

const now=()=>process.hrtime.bigint();
const us=t=>Number((now()-t)/1000n);
const sha=b=>createHash("sha256").update(b).digest("hex");
const check=(ok,msg)=>{ if(!ok) throw Error(msg) };
const protocol="728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51";
const appPin="ce6edc5eabfcf9233446cc15abe11d0cf4462f9ed00b16a317b0bc48cef74f13";
const bankPin="9f91b1da22d6cd07696a3bc454ef4743221af37b0e89fee609a0bceb58aa7681";
const permitted=["score-local","score-three","score-four","score-phone","score-drop"];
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
export async function readAuthority(exe, profile, approvedRoute, routePin) {
  check(/^[0-9a-f]{64}$/.test(approvedRoute) && approvedRoute === routePin, "unapproved route");
  const host = process.env.KVALAH_LAB_AUTHORITY_DIR;
  check(typeof host === "string" && isAbsolute(host), "missing local authority");
  const processResult = spawn(exe, [profile, "--memory-route-authority", approvedRoute], {
    shell: false, windowsHide: true, stdio: ["ignore", "pipe", "ignore"],
  });
  const closed = once(processResult, "close");
  let output = "";
  const timer = setTimeout(() => processResult.kill(), 10_000);
  try {
    for await (const part of processResult.stdout) {
      output += part.toString("utf8");
      check(output.length <= 2048, "route authorization response");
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
  const proof = JSON.parse(output);
  check(/^[1-9][0-9]{0,19}$/.test(proof.generation) &&
    Number.isSafeInteger(proof.expires) && /^[0-9a-f]{64}$/.test(proof.consent_sha256), "route authorization schema");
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
      sha(read(join(profile, "route.json"))) === approvedRoute, "route authority lost");
  }
  validate();
  return { validate, generation: proof.generation };
}

function channel(conf,peer,dir,name,validate,cacheLimit) {
  validate();
  const run=randomBytes(8).toString("hex");
  const rx=join(conf.home,"received-"+run);
  const file=join(dir,name+".ndjson");
  check(!existsSync(rx)&&!existsSync(file)&&/^[0-9a-f]{64}$/.test(peer.pin),"fresh store");
  const proc=spawn(conf.app,["pull",peer.address,"-",peer.pin,protocol,run],
    {cwd:conf.home,stdio:["pipe","pipe","pipe"],windowsHide:true});
  const lines=createInterface({input:proc.stdout})[Symbol.asyncIterator]();
  proc.stderr.on("data",b=>appendFileSync(join(dir,name+".log"),b));
  const entries=[];
  const end=once(proc,"close");
  // Keep the rejection observed even if the caller is waiting on stdout.
  end.catch(() => {});
  const cache = new VerifiedRows(cacheLimit);
  async function receive(){
    const line=await lines.next();
    check(!line.done&&line.value.length<8192,"closed "+name);
    const v=JSON.parse(line.value);
    appendFileSync(file,line.value+"\n");entries.push(v);
    return v;
  }
  async function batch(kind,ids){
    const result=[];
    for(let i=0;i<ids.length;i+=16){
      const chunk=ids.slice(i,i+16);
      const start=entries.length-1;
      validate();
      await new Promise((resolve, reject) => proc.stdin.write(
        kind+" "+chunk.join(" ")+"\n", error => error ? reject(error) : resolve(),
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
    async get(ids){
      validate();
      const found = new Map();
      const missing = [];
      for (const id of ids) {
        const item = cache.get(id);
        if (item) found.set(id, {...item, cached:true});
        else missing.push(id);
      }
      const receivedAt = now();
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
      check(exit===0,"close");
      cache.clear();
      const stats=checkTranscript(entries,peer.pin,rx);
      write(join(dir,name+"-checked.json"),JSON.stringify(stats),{flag:"wx"});
    },
    abort(){cache.clear();proc.stdin.destroy();if(proc.exitCode===null)proc.kill();}
  };
}

export async function begin(profile,packet,routePin,authority = null) {
  const {mode,root,files}=packet;
  check(online(mode)&&packet.protocol===protocol&&files["bank.json"]===bankPin,"contract");
  const config=reader(join(profile,"route.json"),routePin);
  const {ids}=reader(join(root,"bank.json"),bankPin);
  const rows=reader(join(root,"rows.json"),"bbeefd6e3b5ea8522633db74af125df21a22221143e085db98a2de324beef1f1");
  const cacheLimit = config.verified_cache_rows ?? 0;
  const seedPolicy = config.seed_policy ?? "populate";
  const clientDigest = config.client_sha256 ?? appPin;
  const validate = authority ? authority.validate : () => {};
  check(isAbsolute(config.home) && isAbsolute(config.app) &&
    /^[0-9a-f]{64}$/.test(clientDigest) &&
    Object.keys(ids).length===1200 && rows.length===128 &&
    sha(read(config.app))===clientDigest, "pinned plan");
  check(Number.isSafeInteger(cacheLimit) && cacheLimit >= 0 && cacheLimit <= 512 &&
    (seedPolicy === "populate" || seedPolicy === "already_placed") &&
    (authority || (cacheLimit === 0 && clientDigest === appPin && seedPolicy === "populate")),
  "cache, placement and runtime must be approved by the local authority");
  validate();
  const peers={};
  const sends={};
  for(const [key,id] of Object.entries(ids)){
    const rank=route(key,mode);
    for(const node of rank.slice(0,mode==="score-drop"&&rank[0]==="s21"?2:1)){
      if(node!=="msi")(sends[node]??=new Set()).add(id);
    }
  }
  const log=join(profile,"route.ndjson");
  const stop=()=>Object.values(peers).forEach(p=>p.abort());
  let next=0;
  try {
    const opening=now();
    for(const name of ["rog","mac","s21"].filter(n=>n in sends)){
      peers[name]=channel(config,config[name],profile,name,validate,cacheLimit);
    }
    await Promise.all(Object.values(peers).map(c=>c.open()));
    if (seedPolicy === "populate") {
      await Promise.all(Object.entries(peers).map(([name,node])=>node.seed(sends[name])));
    }
    write(log,JSON.stringify({mode,prepare_us:us(opening),sources:Object.keys(peers),
      ...(authority ? {generation:authority.generation,cache_rows_per_peer:cacheLimit,seed_policy:seedPolicy} : {})})+"\n",{flag:"wx"});
    return {
      async supply(i){
        validate();
        check(i===next++&&i<128,"row order");
        if(i===64&&mode==="score-drop"){
          await peers.s21.close();delete peers.s21;
        }
        const start=now();
        const requests=new Map(),remote={};
        const refs=[];
        for(const group of rows[i].query){
          const key=group.find(k=>Object.hasOwn(ids,k));
          if(!key)continue;
          const rank=route(key,mode);
          const node=mode==="score-drop"&&i>=64&&rank[0]==="s21"?rank[1]:rank[0];
          const id=ids[key];
          if(!requests.has(node))requests.set(node,new Set());
          requests.get(node).add(id);
          refs.push(node+id);
        }
        const pages=new Map(), provenance={}, groups={};
        await Promise.all(Array.from(requests,async([node,unique])=>{
          const keys=Array.from(unique);
          if (node === "msi") {
            for (const id of keys) pages.set(node+id,body(join(config.home,"fragments"),id));
            remote[node] = keys.length;
          } else {
            const batch = await peers[node].get(keys);
            keys.forEach((id,i)=>pages.set(node+id,batch.items[i].data));
            remote[node] = batch.items.filter(item=>!item.cached).length;
            groups[node] = {wire_us:batch.wire_us, local_verify_us:batch.local_verify_us};
            provenance[node] = keys.map((id,i)=>{
              const {run,sequence,cached}=batch.items[i];
              return {id,run,sequence,cached};
            });
          }
        }));
        validate();
        const blob=Buffer.concat(refs.map(ref=>pages.get(ref)));
        write(join(root,"page-"+i),blob,{flag:"wx"});
        const item={i,remote,bytes:blob.length,row_digest:sha(blob),lookup_us:us(start),
          ...(authority ? {groups,provenance} : {})};
        appendFileSync(log,JSON.stringify(item)+"\n");
        return item;
      },
      async close(){
        check(next===128,"partial run");
        for(const c of Object.values(peers))await c.close();
      },
      stop
    };
  } catch(e){stop();throw e;}
}
