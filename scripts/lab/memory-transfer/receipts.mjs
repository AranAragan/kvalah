// Verify a bounded Kvalah MT01 session independently from the Rust endpoint.
// Inputs are a private client transcript, separately trusted TLS pin, protocol
// digest and (for reads) the newly received local content directory.
import { X509Certificate, verify, createHash } from "node:crypto";
import { readFileSync, lstatSync } from "node:fs";
import { join } from "node:path";

const assert=(yes,why)=>{ if(!yes) throw Error(why) };
const id=x=>{assert(typeof x==="string" && /^[a-f0-9]{64}$/.test(x),"digest");return Buffer.from(x,"hex")};
const hash=b=>createHash("sha256").update(b).digest("hex");
const protocol="728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51";

function trusted(publicRecord,pin) {
  const der=Buffer.from(publicRecord.certificate,"hex");
  const cert=new X509Certificate(der);
  assert(hash(der)===pin && publicRecord.paired===pin && cert.verify(cert.publicKey),"untrusted peer");
  assert(cert.publicKey.asymmetricKeyType==="ec" && cert.publicKey.asymmetricKeyDetails.namedCurve==="prime256v1","wrong key");
  return cert;
}

export function checkTranscript(packets,pin,root) {
  const [open,...ops]=packets;
  const cert=trusted(open,pin);
  const binding=id(open.binding);
  let last=open.tls;
  const seen=new Set();
  const stats={binding:open.binding,get:0,put:0,replayed:0,misses:0,disk_hits:0,bytes:0,operations:ops.length};
  assert(ops.length>=1 && ops.length<=65536 && ops.at(-1).op==="X","unclosed session");
  for(let i=0;i<ops.length;i++){
    const r=ops[i];
    assert(r.seq===i&&Number.isInteger(r.status)&&Number.isSafeInteger(r.elapsed_us)&&r.elapsed_us>=0,"sequence");
    assert((r.op==="X")===(i===ops.length-1)&&["G","H","P","X"].includes(r.op),"unexpected operation");
    const first=r.first??i,count=r.count??1;
    assert(Number.isInteger(count)&&count>=1&&count<=16&&Number.isInteger(first)&&first>=0&&
      first<=i&&i<first+count&&first+count<=ops.length,"window bounds");
    const prev=ops[i-1];
    assert(first===i?(!prev||((prev.first??(i-1))+(prev.count??1)===i)):
      prev?.first===first&&prev.count===count&&prev.op===r.op,"window order");
    assert(r.op!=="X"||count===1,"single close");
    assert(Array.isArray(r.tls)&&r.tls.length===2&&r.tls.every((v,j)=>Number.isSafeInteger(v)&&
      (first===i?v>last[j]:v>=last[j])),"meter");
    const seq=Buffer.alloc(4);seq.writeUInt32BE(i);
    const msg=Buffer.concat([Buffer.from("Kvalah-MT01-ack/v1"),binding,Buffer.from("KVM01"),seq,
      Buffer.from(r.op),id(protocol),id(r.id),Buffer.from([r.status])]);
    assert(/^[a-f0-9]+$/.test(r.signature)&&r.signature.length%2===0&&
      verify("sha256",msg,cert.publicKey,Buffer.from(r.signature,"hex")),"signature");
    last=r.tls;
    if(r.op==="G" && r.status===1){
      const path=join(root,r.id);
      const stat=lstatSync(path);
      assert(stat.isFile() && stat.size===3072 && !stat.isSymbolicLink(),"file");
      const body=readFileSync(path);
      assert(hash(body)===r.id,"bytes");
      for(let j=0;j<body.length;j+=2)assert((body.readUInt16LE(j)&0x7c00)!==0x7c00,"nonfinite");
      if(seen.has(r.id))stats.replayed+=3072;
      seen.add(r.id);stats.get++;stats.bytes+=3072;
    }else if(r.op==="P"){
      assert(r.status===2||r.status===1,"upload");
      if(r.status===1)stats.replayed+=3072;
      stats.put++;stats.bytes+=3072;
    }else if(r.op==="H"||r.op==="G"){
      assert(r.status===0||r.status===1,"cache");
      if(r.status===1)stats.disk_hits++;else stats.misses++;
    }else assert(r.status===1,"close");
  }
  // Metering and latency come from the local client, not from the server signature.
  return {...stats,tls:last,distinct_gets:seen.size,verified_generation:false};
}

if(process.argv[2]==="check"){
  const [, , ,file,pin,root]=process.argv;
  const stat=lstatSync(file);
  assert(stat.isFile()&&stat.size<64*1024*1024,"size");
  console.log(JSON.stringify(checkTranscript(readFileSync(file,"utf8").trimEnd().split("\n").map(s=>JSON.parse(s)),pin,root)));
}
