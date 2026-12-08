import assert from 'node:assert/strict';
import {execFileSync,fork} from 'node:child_process';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import fs from 'node:fs/promises';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import {launch,until} from '../../../scripts/compute-desktop-review.mjs';

const [exe,native,output]=process.argv.slice(2).map(value=>path.resolve(value));
assert.equal(process.platform,'win32');
const root=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-node-writer-v4-'));
const evidence={revision:process.env.KVALAH_CANDIDATE_SHA??null,platform:process.platform,status:'FAIL',checks:{}};
const shell=path.join(root,'normal');
const forced=path.join(root,'forced');
let app,child,childExit;
const markers=async dir=>(await fs.readdir(dir)).filter(name=>/^\.kvalah-node-\d+-[a-f0-9]{16}\.writer$/.test(name));
const marker=async dir=>{
  const found=await markers(dir);
  assert.equal(found.length,1);
  const value=await fs.readFile(path.join(dir,found[0]),'utf8');
  return {name:found[0],format:value.startsWith('{')?JSON.parse(value).format:value.trim()};
};
function cli(source,destination,operation,...args){
  try{
    return JSON.parse(execFileSync(native,['profile-migration',operation,source,destination,'--offline',...args],
      {encoding:'utf8',timeout:45000,windowsHide:true}));
  }catch(error){if(error.stdout)return JSON.parse(error.stdout);throw error;}
}
async function appApi(route,value){
  const result=await app.evaluate(`(async()=>{
    const response=await fetch(${JSON.stringify(route)},{method:${JSON.stringify(value===undefined?'GET':'POST')},
      headers:{'X-Local-Token':await window.kvalahDesktop.getToken(),'Content-Type':'application/json'},
      body:${JSON.stringify(value===undefined?undefined:JSON.stringify(value))}});
    return {status:response.status,body:await response.json()};
  })()`);
  assert.equal(result.status,200,JSON.stringify(result.body));
  return result.body;
}
async function dataDigest(dir){
  const names=(await fs.readdir(dir,{recursive:true,withFileTypes:true}))
    .filter(entry=>entry.isFile()&&!entry.name.startsWith('.kvalah-node-'))
    .map(entry=>path.relative(dir,path.join(entry.parentPath,entry.name))).sort();
  const hash=createHash('sha256');
  for(const name of names)hash.update(name).update(await fs.readFile(path.join(dir,name)));
  return hash.digest('hex');
}
async function closeNormal(dir){
  try{await app.evaluate('window.kvalahDesktop.quit()');}catch{}
  await until(async()=>(await markers(dir)).length===0,'Node marker removed by ordinary shutdown',18000);
  app.quit();
  app=null;
}

try{
  const nodeData=path.join(shell,'data');
  app=await launch(exe,{args:['--user-data-dir='+shell],env:{KVALAH_TEST_ROOT:''}});
  await until(()=>app.evaluate('Boolean(window.kvalahDesktop?.getToken)'),'ordinary Electron renderer');
  const normalOwner=await marker(nodeData);
  const chat=await appApi('/api/chats',{});
  await appApi('/api/rename',{id:chat.id,title:'Профиль закрытого Node'});
  const uploaded=await appApi('/api/upload',{chatId:chat.id,name:'sample.txt',mime:'text/plain',
    base64:Buffer.from('Пример ζ').toString('base64')});
  const dest=path.join(root,'normal-native');
  assert.equal(cli(shell,dest,'plan').code,'SOURCE_REQUIRES_QUIESCENCE');
  await closeNormal(nodeData);
  const before=await dataDigest(nodeData);
  const plan=cli(shell,dest,'plan');
  assert.equal(plan.status,'READY');
  assert.equal(await dataDigest(nodeData),before);
  assert.equal(cli(shell,dest,'apply','--plan',plan.plan_id).status,'APPLIED');
  const imported=JSON.parse(await fs.readFile(path.join(dest,'rust-storage','chats',chat.id+'.json'),'utf8'));
  assert.equal(imported.title,'Профиль закрытого Node');
  assert.equal(imported.uploads[0].id,uploaded.id);
  assert.equal(await fs.readFile(path.join(dest,'rust-storage','uploads',uploaded.id),'utf8'),'Пример ζ');
  assert.equal(await dataDigest(nodeData),before);
  app=await launch(exe,{args:['--user-data-dir='+shell],env:{KVALAH_TEST_ROOT:''}});
  await until(()=>app.evaluate('Boolean(window.kvalahDesktop?.getToken)'),'ordinary Electron reopen');
  await closeNormal(nodeData);
  evidence.checks.graceful={owner:normalOwner,active_refused:true,source_unchanged:true,
    marker_count_after_two_closes:(await markers(nodeData)).length,attachment:true};

  const bind=net.createServer().listen(0,'127.0.0.1');
  await once(bind,'listening');
  const port=bind.address().port;
  await new Promise(resolve=>bind.close(resolve));
  const server=path.join(path.dirname(exe),'resources/app/server.mjs');
  child=fork(server,[],{env:{...process.env,LOCAL_CODEX_DATA:forced,LOCAL_CODEX_PORT:String(port),
    KVALAH_WORKSPACE:path.join(root,'forced-workspace')},silent:true,windowsHide:true});
  childExit=once(child,'exit');
  child.stdout.resume();
  child.stderr.resume();
  const [ready]=await Promise.race([once(child,'message'),childExit.then(()=>{throw Error('Node backend exited before readiness');}),
    new Promise((_,reject)=>setTimeout(()=>reject(Error('Node backend startup timed out')),20000).unref())]);
  assert.equal(ready.type,'ready');
  const live=await marker(forced);
  const reply=await fetch(ready.origin+'/api/chats',{method:'POST',headers:{Origin:ready.origin,
    'X-Local-Token':ready.token,'Content-Type':'application/json'},body:'{}'});
  assert.equal(reply.status,200);
  const forceChat=await reply.json();
  assert.equal(cli(forced,path.join(root,'forced-native'),'plan').code,'SOURCE_REQUIRES_QUIESCENCE');
  child.kill('SIGKILL');
  await childExit;
  assert.deepEqual(await markers(forced),[live.name]);
  const original=await dataDigest(forced);
  const revived=cli(forced,path.join(root,'forced-native'),'plan');
  assert.equal(revived.status,'READY');
  assert.equal(cli(forced,path.join(root,'forced-native'),'apply','--plan',revived.plan_id).status,'APPLIED');
  const saved=JSON.parse(await fs.readFile(path.join(root,'forced-native','rust-storage','chats',forceChat.id+'.json'),'utf8'));
  assert.equal(saved.id,forceChat.id);
  assert.equal(await dataDigest(forced),original);
  assert.deepEqual(await markers(forced),[live.name]);
  evidence.checks.forced={owner:live,active_refused:true,dead_owner_recognized:true,source_unchanged:true};
  evidence.status='PASS';
}catch(error){
  evidence.error=error.message;
  throw error;
}finally{
  if(app){
    try{await app.evaluate('window.kvalahDesktop.quit()');}catch{}
    app.quit();
  }
  if(child?.exitCode===null&&child.signalCode===null)child.kill();
  await childExit?.catch(()=>{});
  await fs.writeFile(output,JSON.stringify(evidence,null,2)+'\n');
}
