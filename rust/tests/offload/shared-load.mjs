import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {pathToFileURL} from 'node:url';
import {performance} from 'node:perf_hooks';

const load=relative=>import(pathToFileURL(path.resolve(relative)).href);
const {Client}=await load('offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/index.js');
const {StdioClientTransport}=await load('offload/node_modules/@modelcontextprotocol/sdk/dist/esm/client/stdio.js');
const {startNative}=await load('rust/tests/rust07completion/http-client.mjs');
const [desktop,mcp,dest]=process.argv.slice(2).map(arg=>path.resolve(arg));
const root=await fs.realpath(os.tmpdir());
const scratch=await fs.mkdtemp(path.join(root,'kvalah-shared-ipc-qa-'));
const workspace=path.join(scratch,'workspace');
const clients=[];
const parallel=10;
const rounds=8;
const file='fixture.txt';
const content='Synthetic local IPC source with no user data. Ω\n'.repeat(2700);
const digest=data=>createHash('sha256').update(data).digest('hex');
const expected=digest(content);
const report={status:'FAIL',source:process.env.KVALAH_TEST_SHA,platform:process.platform,arch:process.arch,
    parallel,rounds,bytesPerOperation:Buffer.byteLength(content),expected,latencyMs:[],errors:[]};
let app;
try{
    await fs.mkdir(workspace);
    await fs.writeFile(path.join(workspace,file),content);
    let ready;
    app=await startNative(desktop,{data:path.join(scratch,'data'),onReady:value=>ready=value,env:{
        KVALAH_NATIVE_OFFLOAD:'1',KVALAH_NATIVE_OFFLOAD_IPC:'1',KVALAH_NATIVE_COMPUTE_FIXTURE:'0',
    }});
    const ipc=ready.offloadIpc;
    try{
        await Promise.all(Array.from({length:parallel},(_,index)=>index).map(async index=>{
            const client=new Client({name:'offload-qos-'+index,version:'1.0.0'});
            clients.push(client);
            await client.connect(new StdioClientTransport({command:mcp,args:['--workspace',workspace],env:{
                PATH:'',KVALAH_NATIVE_OFFLOAD:'1',KVALAH_NATIVE_OFFLOAD_IPC:'1',
                KVALAH_OFFLOAD_IPC_ENDPOINT:ipc.endpoint,KVALAH_OFFLOAD_IPC_TOKEN:ipc.workspaceToken,
            }}));
        }));
        for(let round=0;round<rounds;round++){
            await Promise.all(clients.map(async (client,index)=>{
                const start=performance.now();
                const reply=await client.callTool({name:'kvalah_compute',arguments:{op:'hash',paths:[file]}});
                report.latencyMs.push(performance.now()-start);
                if(reply.isError){
                    report.errors.push({round,index,code:reply.structuredContent?.error?.code});
                    return;
                }
                assert.equal(reply.structuredContent.files[0].sha256,expected);
            }));
            if(report.errors.length)break;
        }
        assert.equal(report.errors.length,0,JSON.stringify(report.errors));
        const reply=await clients[0].callTool({name:'kvalah_status',arguments:{}});
        report.service=reply.structuredContent.service;
        assert.equal(report.service.submissions,parallel*rounds);
        assert.equal(report.service.completed,parallel*rounds);
        assert.equal(report.service.pendingSubscribers,0);
        assert.equal(report.service.activeJobs,0);
    }finally{
        await Promise.allSettled(clients.map(client=>client.close()));
        await app.stop();
        app=null;
    }
    report.desktopSha256=digest(await fs.readFile(desktop));
    report.mcpSha256=digest(await fs.readFile(mcp));
    report.status='PASS';
}catch(error){
    report.failure=error.message;
    process.exitCode=1;
}finally{
    if(app)await app.stop();
    await fs.writeFile(dest,JSON.stringify(report,null,2)+'\n');
    const resolved=await fs.realpath(scratch);
    assert.equal(path.dirname(resolved),root);
    assert.ok(path.basename(resolved).startsWith('kvalah-shared-ipc-qa-'));
    await fs.rm(resolved,{recursive:true,force:true,maxRetries:5});
}
console.log(JSON.stringify({status:report.status,source:report.source,latencies:report.latencyMs.length,service:report.service,failure:report.failure}));
