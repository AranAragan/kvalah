import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import {createKvalahOffload} from '../../../offload/compute/index.mjs';
import {mockModel} from '../../../test/helpers.mjs';
import {acquireLocalOwnership} from '../../desktop/ownership.mjs';
import {setTimeout as sleep} from 'node:timers/promises';

const [executable,output]=process.argv.slice(2),binary=await fs.realpath(executable);
const lab=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-hybrid-'));
const profile=path.join(lab,'data'),workspace=path.join(lab,'workspace');await fs.mkdir(profile);await fs.mkdir(workspace);
await fs.writeFile(path.join(profile,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
await fs.writeFile(path.join(workspace,'fixture.js'),'export const fixture = 7;\n');
const local=await mockModel(()=>({content:JSON.stringify({summary:'Fixture defines a constant.',draft:'',findings:[],uncertainty:''})}));
let cloudCalls=0,cloudBytes=0;
const cloud=http.createServer(async(req,res)=>{
  let size=0;for await(const part of req)size+=part.length;
  cloudCalls++;cloudBytes+=size;res.end('simulated answer');
});
await new Promise(r=>cloud.listen(0,'127.0.0.1',r));
const rows=[];
try{
  for(const mode of ['node','rust-lab']){
    const env={KVALAH_TEST_ROOT:lab,KVALAH_RUST_DESKTOP_BINARY:binary,KVALAH_DESKTOP_BACKEND:mode,
      KVALAH_WORKSPACE:workspace,KVALAH_CACHE:'off',KVALAH_LAN:'0',KVALAH_DASHBOARD:'0',KVALAH_DET_WORKER:'0',
      KVALAH_LOCAL_URL:local.url,KVALAH_MODEL:'mock:latest',KVALAH_MODEL_RESPONSE_TIMEOUT_MINUTES:'30'};
    const stack=await createKvalahOffload({env});
    try{
      const clouds=cloudCalls,offset=local.requests.length;
      const deterministic=await stack.auto({goal:'What is the SHA-256 checksum?',paths:['fixture.js']});
      assert.equal(deterministic.route.level,1);
      assert.ok(JSON.stringify(deterministic).includes(createHash('sha256').update('export const fixture = 7;\n').digest('hex')));
      const held=mode==='rust-lab'?await acquireLocalOwnership('training',{env:{...process.env,...env}}):null;
      const generation=stack.auto({goal:'Summarize this file',paths:['fixture.js'],prefer:'local'});
      if(held){
        try{await sleep(100);assert.equal(local.requests.slice(offset).filter(r=>r.url==='/api/chat').length,0);}
        finally{await held.release();}
      }
      const generated=await generation;
      assert.equal(generated.route.level,2,JSON.stringify(generated));
      const localRequests=local.requests.slice(offset).filter(r=>r.url==='/api/chat');
      assert.ok(localRequests.length>0);assert.ok(localRequests.some(r=>JSON.stringify(r.body).includes('fixture = 7')));
      const declined=await stack.auto({goal:'Summarize this short inline description',context:'synthetic input'});
      assert.equal(declined.route.level,3);assert.equal(cloudCalls,clouds);
      const sent=cloudBytes;
      const reply=await fetch('http://127.0.0.1:'+cloud.address().port,{method:'POST',body:'synthetic input'});
      assert.equal(await reply.text(),'simulated answer');
      assert.equal(cloudCalls,clouds+1);assert.equal(cloudBytes-sent,Buffer.byteLength('synthetic input'));
      rows.push({mode,levels:[deterministic.route.level,generated.route.level,declined.route.level],training_excluded_during_local_offload:!!held,
        local_model_calls:localRequests.length,local_json_request_bytes:localRequests.reduce((n,r)=>n+Buffer.byteLength(JSON.stringify(r.body)),0),
        cloud_simulator_received_bytes:cloudBytes-sent,product_cloud_calls:0,client_simulated_cloud_calls:1});
    }finally{await stack.close();}
  }
  await fs.writeFile(output,JSON.stringify({status:'PASS',scope:'real Offload routing, deterministic file operation, loopback model and separate synthetic cloud client',rows},null,2)+'\n');
  console.log('PASS deterministic, guarded local and client-simulated cloud dispositions');
}finally{await local.close();cloud.closeAllConnections();await new Promise(r=>cloud.close(r));await fs.rm(lab,{recursive:true,force:true,maxRetries:5});}
