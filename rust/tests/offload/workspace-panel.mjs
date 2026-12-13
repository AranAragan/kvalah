import {startNative} from '../rust07completion/http-client.mjs';
import fs from 'node:fs/promises';
import os from 'node:os';
import {join,resolve} from 'node:path';
import {createHash} from 'node:crypto';
import assert from 'node:assert/strict';

const binary=resolve(process.argv[2]);
const root=await fs.mkdtemp(join(os.tmpdir(),'kvalah-offload-panel-'));
const data=join(root,'profile');
const workspace=join(root,'workspace');
const doc='Unicode Ω 🎻 файл';
const name='Тест.txt';
const sha=createHash('sha256').update(doc).digest('hex');
const route='/api/workspace/offload';
let app;
async function start(enabled,ipc){
  app=await startNative(binary,{data,env:{KVALAH_NATIVE_OFFLOAD:enabled?'1':'0',KVALAH_NATIVE_OFFLOAD_IPC:ipc?'1':'0'}});
  const {body,status}=await app.api(route);
  assert.equal(status,200);
  assert.equal(body.remote,false);
  assert(!JSON.stringify(body).match(/apiKey|Token|password|Bearer|\\Users\\/i));
  return body;
}
try{
  await fs.mkdir(workspace);
  await fs.writeFile(join(workspace,name),doc);
  assert.equal((await start(false,false)).reason,'OFFLOAD_DISABLED');await app.stop();
  assert.equal((await start(true,false)).reason,'IPC_DISABLED');await app.stop();
  const s=await start(true,true);
  const id={workspace:s.workspace,epoch:s.epoch};
  assert.equal(s.enabled,true);
  assert.equal(s.operations.length,8);
  const task={...id,arguments:{op:'hash',paths:[name]}};
  for(const bad of [{...task,workspace:'bad'},{...task,epoch:'bad'},{...task,arguments:{op:'hash',paths:['../other']}},{...task,arguments:{op:'shell'}},{...task,extra:true},{...task,arguments:{op:'stats'}},{...task,arguments:{op:'hash',glob:'*'}}]){
    const r=await app.api(route+'/run',bad);
    assert.ok(r.status>=400,'unsafe request was accepted');
  }
  const r=await app.api(route+'/run',task);
  assert.equal(r.status,200,JSON.stringify(r.body));
  assert.equal(r.body.llm,false);
  assert(JSON.stringify(r.body.result).includes(sha));
  assert((await app.api(route+'/cancel',{...id,id:r.body.id})).status>=400);
  const final=(await app.api(route)).body;
  assert.equal(final.panelTask,null);
  assert.equal(final.queue.activeJobs,0);
  await app.stop();
  const fresh=await start(true,true);
  assert.notEqual(fresh.epoch,s.epoch);
  assert.ok((await app.api(route+'/run',task)).status>=400);
  assert.equal(await fs.readFile(join(workspace,name),'utf8'),doc);
  console.log(JSON.stringify({binary:createHash('sha256').update(await fs.readFile(binary)).digest('hex'),disabled:true,withoutIpc:true,ops:s.operations,queue:final.queue,sha,restart:true,denials:9}));
}finally{await app?.stop();await fs.rm(root,{recursive:true,force:true});}
