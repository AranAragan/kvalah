import assert from 'node:assert/strict';
import {execFile} from 'node:child_process';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import {setTimeout as sleep} from 'node:timers/promises';
import {fileURLToPath} from 'node:url';
import {promisify} from 'node:util';
import {ollamaProvider} from '../../../providers.mjs';
import {openNativeDesktop} from '../../desktop/backend.mjs';

const args=process.argv.slice(2);
const script=fileURLToPath(import.meta.url);
const usage=()=>{const u=process.resourceUsage();return {cpu_us:u.userCPUTime+u.systemCPUTime,peak_rss_bytes:u.maxRSS*1024};};
const median=n=>n.toSorted((a,b)=>a-b)[Math.floor(n.length/2)];

async function sample([mode,binary,url,profile]){
  const env={KVALAH_TEST_ROOT:path.dirname(profile),KVALAH_RUST_DESKTOP_BINARY:binary};
  const native=mode==='Rust'?await openNativeDesktop(profile,env,{inferenceOnly:true}):null;
  const baseline=ollamaProvider(url);
  const provider=native?native.provider({kind:'ollama',base:url,localOnly:true},baseline,()=>10):baseline;
  const nativeUsage=()=>native?native.call({op:'usage'}):Promise.resolve(null);
  const first=usage(),before=await nativeUsage(),frames=[];
  try{
    for(let i=0;i<5;i++){
      const start=performance.now(),times=[];
      let text='';
      for await(const e of provider.chat({model:'fixture',messages:[{role:'user',content:'fixture'}],options:{temperature:0,maxTokens:8,context:256}})){
        if(e.type==='content'){times.push(performance.now());text+=e.text;}
      }
      assert.equal(text,'Проверка OK');assert.equal(times.length,3);
      frames.push({ttft_ms:times[0]-start,stream_gap_ms:times.slice(1).map((t,j)=>t-times[j]),total_ms:performance.now()-start});
    }
    const controller=new AbortController();let stop,code;
    try{
      for await(const e of provider.chat({model:'fixture',messages:[{role:'user',content:'cancel'}],options:{maxTokens:8,context:256,temperature:0},signal:controller.signal})){
        if(e.type==='content'){stop=performance.now();controller.abort();}
      }
    }catch(e){code=e.code;}
    const cancel_ms=performance.now()-stop;assert.equal(code,'MODEL_CANCELLED');assert.ok(Number.isFinite(cancel_ms));
    const after=await nativeUsage(),last=usage();
    return {mode,frames,cancel_ms,cpu_us_bridge:last.cpu_us-first.cpu_us,peak_rss_bytes_bridge:last.peak_rss_bytes,
      cpu_us_native:after?after.cpu_us-before.cpu_us:null,peak_rss_bytes_native:after?.peak_rss_bytes??null};
  }finally{await native?.close();}
}
if(args[0]==='--child'){
  console.log(JSON.stringify(await sample(args.slice(1))));
}else{
  const [exe,output]=args,binary=await fs.realpath(exe),lab=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-b09-'));
  const profile=path.join(lab,'data');await fs.mkdir(profile);await fs.writeFile(path.join(profile,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
  let requestBytes=0,responseBytes=0,cancelClosed=0;
  const server=http.createServer(async(req,res)=>{
    const parts=[];for await(const p of req)parts.push(p);
    const body=Buffer.concat(parts);requestBytes+=body.length;
    const cancelled=JSON.parse(body).messages[0].content==='cancel';
    if(cancelled)res.on('close',()=>{cancelClosed++;});
    res.writeHead(200,{'Content-Type':'application/x-ndjson'});
    const write=obj=>{const b=Buffer.from(JSON.stringify(obj)+'\n');responseBytes+=b.length;res.write(b);};
    await sleep(8);write({message:{content:'Про'},done:false});if(cancelled)return;
    await sleep(6);write({message:{content:'верка'},done:false});await sleep(6);write({message:{content:' OK'},done:false});
    write({done:true,eval_count:3,prompt_eval_count:1});res.end();
  });
  await new Promise(r=>server.listen(0,'127.0.0.1',r));const url='http://127.0.0.1:'+server.address().port;
  try{
    const runs=[];
    for(const mode of ['Node','Rust','Rust','Node']){
      const reqBefore=requestBytes,respBefore=responseBytes,closed=cancelClosed;
      const {stdout}=await promisify(execFile)(process.execPath,[script,'--child',mode,binary,url,profile],{timeout:30000,windowsHide:true});
      for(let i=0;i<50&&cancelClosed===closed;i++)await sleep(10);
      assert.equal(cancelClosed,closed+1);
      runs.push({...JSON.parse(stdout),upstream_cancel_closed:true,http_body_request_bytes:requestBytes-reqBefore,http_body_response_bytes:responseBytes-respBefore});
    }
    const aggregate=['Node','Rust'].map(mode=>{
      const items=runs.filter(r=>r.mode===mode),frames=items.flatMap(r=>r.frames);
      return {mode,n:frames.length,median_ttft_ms:median(frames.map(f=>f.ttft_ms)),median_total_ms:median(frames.map(f=>f.total_ms)),
        median_stream_gap_ms:median(frames.flatMap(f=>f.stream_gap_ms)),cancel_ms:items.map(r=>r.cancel_ms)};
    });
    await fs.writeFile(output,JSON.stringify({status:'PASS',source:'loopback HTTP synthetic provider, independent child per pair, ABBA',aggregate,runs},null,2)+'\n');
    console.log('PASS paired streaming, cancellation, CPU, process peak RSS and HTTP body measurements');
  }finally{server.closeAllConnections();await new Promise(r=>server.close(r));await fs.rm(lab,{recursive:true,force:true,maxRetries:4});}
}
