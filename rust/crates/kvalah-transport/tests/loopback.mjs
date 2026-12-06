// Native, isolated acceptance. All credentials originate in this process and expire with it.
import assert from 'node:assert/strict';
import https from 'node:https';
import net from 'node:net';
import {Transform} from 'node:stream';
import {createHash,createPrivateKey,X509Certificate} from 'node:crypto';
import {spawn} from 'node:child_process';
import {mkdtemp,writeFile,rm} from 'node:fs/promises';
import {createInterface} from 'node:readline';
import {tmpdir} from 'node:os';
import {join,resolve} from 'node:path';
import {fileURLToPath} from 'node:url';
import {once} from 'node:events';
import {setTimeout as delay} from 'node:timers/promises';
import {makeCertificate} from '../../../../compute/coordinator/tls.mjs';
import {createApi} from '../../../../compute/coordinator/api.mjs';
import {createClient} from '../../../../compute/worker/client.mjs';
import {newKeyPair,requestPayload,verifyBytes} from '../../../../compute/protocol/sign.mjs';
import {ComputeError} from '../../../../compute/protocol/errors.mjs';

const health='/v2/health/live';
const payload={session_id:'session-alpha',text:'Привет 🌍'};
const id='synthetic-loopback';

function run(exe,args,traceUpload=false){
  return new Promise((resolve,reject)=>{
    const child=spawn(exe,args,{stdio:['ignore','pipe','pipe'],windowsHide:true,timeout:90000,
      env:traceUpload?{...process.env,KVALAH_LAB_PROFILE_PHASES:'1'}:process.env});
    let out='',err='';
    child.stdout.on('data',s=>out+=s);
    child.stderr.on('data',s=>err+=s);
    child.on('error',reject);
    child.on('close',code=>{
      if(code!==0)return reject(new Error(err.slice(-2048)||'subprocess failed'));
      try{
        const value=JSON.parse(out);
        if(traceUpload)value.sender=err.split(/\r?\n/).filter(line=>line.startsWith('{"')).map(line=>JSON.parse(line))
          .filter(event=>event.event==='upload_transport');
        resolve(value);
      }catch(error){reject(error);}
    });
  });
}
function startNode(material,pub) {
  const requests=new Map(), ledger=new Set();
  const handshakeStarts=new Map(),tlsSamples=[];
  let bulk=null;
  const server=https.createServer({cert:material.cert,key:material.key,minVersion:'TLSv1.2'},async(req,res)=>{
    const path=req.url.split('?')[0];requests.set(path,(requests.get(path)??0)+1);
    const chunks=[];for await (const c of req)chunks.push(c);
    const body=Buffer.concat(chunks);
    const json=(obj,status=200,headers={})=>{
      res.writeHead(status,{'content-type':'application/json',...headers});res.end(JSON.stringify(obj));
    };
    const error=(status,code)=>json({error:{code,correlation_id:'lab-correlation'}},status,{'retry-after':'1'});
    switch(path){
      case health:return json({ok:true});
      case '/v2/echo':{
        const h=req.headers, nonce=h['x-kc-nonce'],ts=Number(h['x-kc-ts']);
        const signed=requestPayload({method:req.method,path:req.url,bodySha:createHash('sha256').update(body).digest('hex'),ts,nonce,deviceId:id});
        if(h['x-kc-device']!==id || !verifyBytes(pub,signed,h['x-kc-sig']))return error(403,'BAD_SIGNATURE');
        if(Math.abs(Date.now()-ts)>120000)return error(403,'CLOCK_SKEW');
        if(ledger.has(nonce))return error(403,'REPLAY');ledger.add(nonce);
        if(JSON.parse(body).session_id!=='session-alpha')return error(403,'SESSION_SUPERSEDED');
        res.end(body);return;
      }
      case '/v2/429':return error(429,'RATE_LIMITED');
      case '/v2/503':return error(503,'UNAVAILABLE');
      case '/v2/redirect':return error(302,'UNUSED');
      case '/v2/slow':await delay(350);if(!res.destroyed)json({});return;
      case '/v2/drop':assert.equal(req.method,'POST');assert.equal(body.toString(),'one-update');req.socket.destroy();return;
      case '/v2/restart':{
        if(requests.get(path)>1)return json({ok:true});
        const port=server.address().port;
        req.socket.destroy();server.closeAllConnections();
        server.close(()=>setTimeout(()=>server.listen(port,'127.0.0.1'),150));return;
      }
      case '/v2/reset-body':
        res.writeHead(200,{'content-length':1000});res.write('short');await delay(25);req.socket.destroy();return;
      case '/v2/pause-body':
        res.writeHead(200,{'content-length':1000});res.write('short');await delay(400);res.destroy();return;
      case '/v2/large':
        res.writeHead(200,{'content-length':40000});res.end(Buffer.alloc(40000));return;
      case '/v2/slow-reader':res.end(Buffer.alloc(24*1024));return;
      case '/v2/bulk':{
        if(bulk)return error(429,'RATE_LIMITED');
        res.setHeader('content-type','application/octet-stream');const chunk=Buffer.alloc(4096);res.write(chunk);
        // Fixed sender pacing and bounded socket buffering. Client drains concurrently.
        const interval=setInterval(()=>{if(!res.writableNeedDrain)res.write(chunk);},4);
        bulk=res;res.on('close',()=>{bulk=null;clearInterval(interval);});return;
      }
      case '/v2/bulk-active':return json({active:!!bulk});
      case '/v2/bulk-finish':if(bulk)bulk.end();return json({});
      default:return error(404,'NOT_FOUND');
    }
  });
  server.on('connection',s=>{
    const key=s.remotePort;handshakeStarts.set(key,performance.now());
    s.once('close',()=>handshakeStarts.delete(key));
  });
  server.on('secureConnection',s=>{
    const start=handshakeStarts.get(s.remotePort);
    if(start!==undefined)tlsSamples.push(performance.now()-start);
  });
  return {server,requests,tlsSamples};
}
async function nodeMatrix(origin,pin,identity){
  const c=createClient({endpoint:origin,fingerprint:pin,identity});
  const errors=[];
  try{
    const ok=await c.get(health,{signed:false});assert.deepEqual(ok,{ok:true});
    const echo=await c.post('/v2/echo?sample=1',payload);assert.deepEqual(echo,payload);
    for(const [route,expected] of [['429','RATE_LIMITED'],['503','UNAVAILABLE'],['redirect','FORBIDDEN_SCOPE']]){
      await assert.rejects(c.get('/v2/'+route,{signed:false}),e=>e.code===expected);errors.push(expected);
    }
    const wrong=createClient({endpoint:origin,fingerprint:'00'.repeat(32),identity});
    try{await assert.rejects(wrong.get(health,{signed:false}),e=>e.code==='UNAUTHORIZED');}finally{wrong.close();}
    const stop=new AbortController();const at=performance.now();
    setTimeout(()=>stop.abort(new ComputeError('UNAVAILABLE','cancelled')),25);
    await assert.rejects(c.get('/v2/slow',{signal:stop.signal,signed:false}),e=>e.code==='UNAVAILABLE');
    const cancelMs=performance.now()-at;
    const bounded=createClient({endpoint:origin,fingerprint:pin,identity,controlMs:40});
    try{await assert.rejects(bounded.get('/v2/slow',{signed:false}),e=>e.code==='UNAVAILABLE');}finally{bounded.close();}
    await c.get(health,{signed:false});
    return {health:ok,echo,errors,pin_rejected:true,cancelled:true,cancel_ms:cancelMs,recovered:true,response_timeout:true};
  }finally{c.close();}
}
async function nodeBench(origin,pin,count){
  const c=createClient({endpoint:origin,fingerprint:pin,identity:{}});
  const get=p=>c.get(p,{signed:false});const samples=[];
  try{
    const t0=performance.now();assert.deepEqual(await get(health),{ok:true});const first=performance.now()-t0;
    for(let i=0;i<32;i++)await get(health);
    for(const loaded of [false,true]){
      let transfer,start;
      if(loaded){transfer=c.get('/v2/bulk',{signed:false,json:false,payload:true});const deadline=performance.now()+5000;
        while(!(await get('/v2/bulk-active')).active){assert.ok(performance.now()<deadline,'bulk start deadline');}start=performance.now();}
      const ms=[];
      for(let i=0;i<count;i++){const t=performance.now();assert.deepEqual(await get(health),{ok:true});ms.push(performance.now()-t);}
      if(loaded){await get('/v2/bulk-finish');assert.ok((await transfer).bytes.length>0);}
      samples.push({mode:loaded?'bulk':'idle',ms,bulk_wall_ms:loaded?performance.now()-start:null});
    }
    return {cold_first_https_ms:first,samples};
  }finally{c.close();}
}
function q(values,p){const a=values.toSorted((a,b)=>a-b);return a[Math.ceil(p*a.length)-1];}
// Fixed synthetic HTTPS fixture on 127.0.0.1, with ciphertext passing end to end.
// Each direction delays socket chunks and limits throughput without terminating TLS.
async function rttMatrix(node,exe,pin){
  const fixedPort=node.server.address().port,entries=[];
  for(const rtt of [0,2,10,50,100]){
    const peers=new Set();
    const proxy=net.createServer(incoming=>{
      const outgoing=net.connect(fixedPort,'127.0.0.1');
      const leg=()=>{
        let sample=0;
        return new Transform({transform(buf,_encoding,cb){
          const jitter=[0,0.1,-0.1,0.05,-0.05][sample++%5], bandwidth=4*1024*1024;
          const ms=rtt===0?0:Math.round(rtt*(1+jitter)/2+1000*buf.length/bandwidth);
          if(ms)setTimeout(()=>cb(null,buf),ms);else cb(null,buf);
        }});
      };
      incoming.setNoDelay(true);outgoing.setNoDelay(true);
      for(const socket of [incoming,outgoing]){
        peers.add(socket);socket.on('error',()=>socket.destroy());
        socket.on('close',()=>{peers.delete(socket);incoming.destroy();outgoing.destroy();});
      }
      incoming.pipe(leg()).pipe(outgoing);outgoing.pipe(leg()).pipe(incoming);
    });
    proxy.listen(0,'127.0.0.1');await once(proxy,'listening');
    try{
      const origin='https://127.0.0.1:'+proxy.address().port;
      for(let pair=1;pair<=20;pair++){
        for(const impl of pair%2?['node','rust']:['rust','node']){
          const before=node.tlsSamples.length;
          const data=impl==='rust'?await run(exe,['cold',origin,pin]):
            await run(process.execPath,[fileURLToPath(import.meta.url),'node-cold',origin,pin]);
          entries.push({configured_rtt_ms:rtt,pair,implementation:impl,...data,server_tls_ms:node.tlsSamples.slice(before)});
        }
      }
    }finally{for(const s of peers)s.destroy();await new Promise(r=>proxy.close(r));}
  }
  return {source:'TCP ciphertext over two fixed loopback sockets',per_direction_rate_bytes_s:4194304,
    jitter_pattern:[0,.1,-.1,.05,-.05],pairs_per_rtt:20,entries};
}
function summary(runs){
  const modes={};
  for(const mode of ['idle','bulk']){
    const pair={};for(const impl of ['node','rust']){
      const raw=runs.filter(r=>r.implementation===impl).flatMap(r=>r.result.samples.find(x=>x.mode===mode).ms);
      pair[impl]={n:raw.length,p50_ms:q(raw,.5),p95_ms:q(raw,.95),p99_ms:q(raw,.99),requests_s:raw.length*1000/raw.reduce((a,b)=>a+b,0)};
    }
    const pairRatios=(p)=>{
      const n=runs.filter(r=>r.implementation==='node'),s=runs.filter(r=>r.implementation==='rust');
      const ratios=n.map((a,i)=>{
        const baseline=q(a.result.samples.find(x=>x.mode===mode).ms,p),rust=q(s[i].result.samples.find(x=>x.mode===mode).ms,p);
        const limit=baseline<1?baseline+1:baseline*(p===.95?1.10:1.15);
        return {ratio:rust/baseline,delta_ms:rust-baseline,gate_margin_ms:rust-limit,pass:rust<=limit};
      });
      const resamples=[];
      // Exact enumeration of all bootstrap resamples for five paired runs.
      const bootstrap=(v,l)=>{if(l===5){resamples.push(q(v,.5));return;}for(const x of ratios)bootstrap([...v,x.delta_ms],l+1);};
      bootstrap([],0);return {pairs:ratios,median_delta_95ci_ms:[q(resamples,.025),q(resamples,.975)]};
    };
    modes[mode]={...pair,p95_paired:pairRatios(.95),p99_paired:pairRatios(.99)};
  }
  return modes;
}
async function main(){
  if(process.argv[2]==='node-cold'){
    const c=createClient({endpoint:process.argv[3],fingerprint:process.argv[4],identity:{}});
    try{
      const t=performance.now();assert.deepEqual(await c.get(health,{signed:false}),{ok:true});
      const cold=performance.now()-t,warm=performance.now();
      assert.deepEqual(await c.get(health,{signed:false}),{ok:true});
      console.log(JSON.stringify({cold_first_https_ms:cold,warm_https_ms:performance.now()-warm}));
    }finally{c.close();}return;
  }
  if(process.argv[2]==='node-bench'){
    console.log(JSON.stringify(await nodeBench(process.argv[3],process.argv[4],Number(process.argv[5]))));return;
  }
  const exe=resolve(process.argv[2]),bench=process.argv.includes('--bench');
  const dir=await mkdtemp(join(tmpdir(),'kvalah-transport-'));
  const material=makeCertificate(),device=newKeyPair();
  const identity={device_id:id,private_key:device.privateKey};
  const node=startNode(material,device.publicKey);
  let child;
  try{
    for(const [file,bytes] of [['leaf.der',new X509Certificate(material.cert).raw],['key.der',createPrivateKey(material.key).export({format:'der',type:'pkcs8'})],['spki',device.publicKey],['synthetic-identity',device.privateKey]]){
      await writeFile(join(dir,file),bytes,{mode:0o600});
    }
    node.server.listen(0,'127.0.0.1');await once(node.server,'listening');
    const origin='https://127.0.0.1:'+node.server.address().port;
    child=spawn(exe,['server',dir],{stdio:['pipe','pipe','inherit'],windowsHide:true});
    const line=createInterface({input:child.stdout});
    const [{endpoint}]=await Promise.race([once(line,'line').then(([s])=>[JSON.parse(s)]),once(child,'exit').then(()=>{throw new Error('rust listener exited');})]);
    const result={platform:process.platform,arch:process.arch,node:process.version,fixture:'ephemeral Node-generated CA:TRUE P-256 + enrolled leaf SHA-256',matrix:{}};
    result.adaptive_upload=await run(exe,['adaptive-upload',dir,endpoint,material.fingerprint],true);
    assert.equal(result.adaptive_upload.sender.length,2);
    for(const [name,url] of [['node',origin],['rust',endpoint]]){
      const n=await nodeMatrix(url,material.fingerprint,identity);
      const r=await run(exe,['matrix',dir,url,material.fingerprint]);
      for(const key of ['health','echo','errors','pin_rejected','cancelled','response_timeout','recovered'])assert.deepEqual(r[key],n[key]);
      result.matrix['node/'+name]=n;result.matrix['rust/'+name]=r;
    }
    result.faults=await run(exe,['fault',origin,material.fingerprint]);
    assert.equal(node.requests.get('/v2/drop'),1);
    result.faults.ambiguous_ack_attempts=node.requests.get('/v2/drop');
    const seen=new Set(),oracle=createApi({
      authDevice(deviceId){assert.equal(deviceId,id);return {public_key:device.publicKey};},
      useNonce(n){if(seen.has(n))throw new ComputeError('REPLAY');seen.add(n);}
    },{...material,fusionWork:{renew(_dev,_assignment,input){return {input};}}});
    oracle.listen(0,'127.0.0.1');await once(oracle,'listening');
    try{result.coordinator_oracle=await run(exe,['oracle',dir,'https://127.0.0.1:'+oracle.address().port,material.fingerprint]);}
    finally{oracle.closeAllConnections();await new Promise(r=>oracle.close(r));}
    for(const [name,opts] of [['expired',{days:-2}],['client_purpose',{client:true}]]){
      const bad=makeCertificate(opts),fixture=startNode(bad,device.publicKey);
      fixture.server.listen(0,'127.0.0.1');await once(fixture.server,'listening');
      try{
        result.faults[name]=await run(exe,['tls-fault','https://127.0.0.1:'+fixture.server.address().port,bad.fingerprint]);
        assert.equal(fixture.requests.size,0);
      }finally{fixture.server.closeAllConnections();await new Promise(r=>fixture.server.close(r));}
    }
    if(process.argv.includes('--rtt'))result.rtt=await rttMatrix(node,exe,material.fingerprint);
    if(bench){
      const pairs=[],cold=[];
      const python=process.platform==='win32'?'python':'python3';
      const wrapper=fileURLToPath(new URL('./process_metrics.py',import.meta.url));
      for(let i=0;i<5;i++){
        for(const impl of i%2===0?['node','rust']:['rust','node']){
          const cmd=impl==='node'?process.execPath:exe;
          const args=impl==='node'?[fileURLToPath(import.meta.url),'node-bench',origin,material.fingerprint,'1000']:['bench',origin,material.fingerprint,'1000'];
          const before=node.tlsSamples.length;
          pairs.push({pair:i+1,implementation:impl,result:await run(python,[wrapper,cmd,...args]),server_tls_ms:node.tlsSamples.slice(before)});
        }
      }
      for(let i=0;i<20;i++){
        for(const impl of i%2===0?['node','rust']:['rust','node']){
          const cmd=impl==='node'?process.execPath:exe;
          const args=impl==='node'?[fileURLToPath(import.meta.url),'node-cold',origin,material.fingerprint]:['cold',origin,material.fingerprint];
          const before=node.tlsSamples.length;
          cold.push({pair:i+1,implementation:impl,result:await run(python,[wrapper,cmd,...args]),server_tls_ms:node.tlsSamples.slice(before)});
        }
      }
      result.b05={server:'single Node loopback HTTPS server',units:'ms',warmup:32,operations:1000,pairs,cold,summary:summary(pairs)};
    }
    const output=process.argv.indexOf('--output');
    if(output>=0)await writeFile(process.argv[output+1],JSON.stringify(result,null,2)+'\n');
    console.log(JSON.stringify({status:'PASS',cells:Object.keys(result.matrix),faults:result.faults,b05:result.b05?.summary}));
  }finally{
    if(child&&child.exitCode===null){const done=once(child,'exit');child.stdin.end();await done;}
    node.server.closeAllConnections();await new Promise(r=>node.server.close(r));await rm(dir,{recursive:true,force:true});
  }
}
await main();

