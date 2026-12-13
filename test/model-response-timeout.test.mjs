import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import fs from 'node:fs/promises';
import path from 'node:path';
import {once} from 'node:events';
import {ollamaProvider,openaiProvider} from '../providers.mjs';
import {responseDeadline,validResponseMinutes} from '../offload/compute/model-deadline.mjs';
import {guardedOpenai} from '../offload/compute/bridge.mjs';
import {DICTS,tr} from '../i18n.mjs';
import {startApp,tempDir} from './helpers.mjs';

const input={model:'fixture',messages:[{role:'user',content:'Привет'}],options:{context:512,maxTokens:30,temperature:0}};
const content=s=>JSON.stringify({message:{content:s}})+'\n';
const done=JSON.stringify({done:true,eval_count:3})+'\n';
const finish='data: {"choices":[{"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n';
const collect=iter=>Array.fromAsync(iter);

class Clock {
  time=0; timers=new Map();id=0;
  now=()=>this.time;
  schedule=(f,ms)=>{this.timers.set(++this.id,{f,at:this.time+ms});return this.id;};
  clear=id=>this.timers.delete(id);
  advance(ms){this.time+=ms;for(const [id,t] of this.timers){if(t.at<=this.time){this.timers.delete(id);t.f();}}}
}
async function listen(t,handler){
  const server=http.createServer(handler);server.listen(0,'127.0.0.1');await once(server,'listening');
  t.after(()=>{server.closeAllConnections();return new Promise(resolve=>server.close(resolve));});
  return 'http://127.0.0.1:'+server.address().port;
}
async function appFixture(t,url){
  const root=await tempDir(),data=path.join(root,'data'),workspace=path.join(root,'workspace');
  await fs.mkdir(data);await fs.mkdir(workspace);
  const env={};
  if(process.env.KVALAH_RUST07_TEST_BINARY){
    await fs.writeFile(path.join(data,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
    // An interrupted stream can leave this simulated host quarantined.
    // Reuse it across restarts of this scenario only.
    const host=path.join(root,'authority');
    await fs.mkdir(host,{mode:0o700});
    await fs.writeFile(path.join(host,'.kvalah-authority-lab'),'kvalah-host-lab/1',{flag:'wx',mode:0o600});
    Object.assign(env,{KVALAH_LAB_AUTHORITY_DIR:host,KVALAH_TEST_ROOT:root,KVALAH_DESKTOP_BACKEND:'rust-lab',KVALAH_RUST_DESKTOP_BINARY:path.resolve(process.env.KVALAH_RUST07_TEST_BINARY)});
  }
  await fs.writeFile(path.join(data,'settings.json'),JSON.stringify({workspace,context:16384,model:'fixture',ollamaUrl:url}));
  let app;
  t.after(async()=>{
    try{await app?.stop();}
    finally{await fs.rm(root,{recursive:true,force:true,maxRetries:3});}
  });
  app=await startApp({data,workspace,modelUrl:url,env});
  return {get app(){return app;},base:{workspace,context:16384,model:'fixture'},restart:async()=>{await app.stop();app=await startApp({data,workspace,modelUrl:url,env});}};
}
const configApp=t=>appFixture(t,'http://127.0.0.1:1');

test('timeout 01 old profile uses ten minutes',async t=>{
  const f=await configApp(t);assert.equal((await f.app.api('/api/state')).body.settings.modelResponseTimeoutMinutes,10);
});
test('timeout 02 preserves thirty minutes across restart',async t=>{
  const f=await configApp(t);assert.equal((await f.app.api('/api/settings',{...f.base,modelResponseTimeoutMinutes:30})).status,200);
  await f.restart();assert.equal((await f.app.api('/api/state')).body.settings.modelResponseTimeoutMinutes,30);
});
test('timeout 03 rejects invalid values without modifying settings',async t=>{
  const f=await configApp(t);
  for(const value of [null,'30',0,1.25,-1,1441]){assert.equal(validResponseMinutes(value),false);assert.notEqual((await f.app.api('/api/settings',{...f.base,modelResponseTimeoutMinutes:value})).status,200);}
  assert.equal((await f.app.api('/api/state')).body.settings.modelResponseTimeoutMinutes,10);
});
test('timeout 04 first token after the old limit',async t=>{
  const clock=new Clock(),url=await listen(t,(_req,res)=>{clock.advance(650000);res.end(content('первый')+done);});
  const events=await collect(ollamaProvider(url,{clock,getMinutes:()=>30}).chat(input));
  assert.equal(events[0].text,'первый');assert.equal(events.at(-1).type,'done');
});
test('timeout 05 a pause inside a stream uses the original budget',async t=>{
  const clock=new Clock(),resume=Promise.withResolvers();
  const url=await listen(t,async(_req,res)=>{res.write(content('a'));await resume.promise;res.end(content('b')+done);});
  const it=ollamaProvider(url,{clock,getMinutes:()=>30}).chat(input);
  assert.equal((await it.next()).value.text,'a');clock.advance(650000);resume.resolve();assert.equal((await it.next()).value.text,'b');await collect(it);
});
test('timeout 06 new deadline expires while reading the response',async t=>{
  const clock=new Clock(),url=await listen(t,(_req,res)=>res.write(content('before')));
  const it=ollamaProvider(url,{clock,getMinutes:()=>30}).chat(input);await it.next();
  const after=it.next();clock.advance(1800000);
  await assert.rejects(after,{code:'MODEL_TIMEOUT',minutes:30});assert.equal(clock.timers.size,0);
});
test('timeout 07 compatibility retry only has the remaining time',async t=>{
  const clock=new Clock(),seen=[];
  const url=await listen(t,async(req,res)=>{
    let data='';for await(const bytes of req)data+=bytes;seen.push(JSON.parse(data));
    if(seen.length===1){clock.advance(110000);res.writeHead(400);res.end('unsupported stream_options');}
    else{assert.equal(clock.timers.size,1);clock.advance(10001);res.end(finish);}
  });
  await assert.rejects(collect(openaiProvider(url,'',{clock,getMinutes:()=>2}).chat(input)),{code:'MODEL_TIMEOUT',minutes:2});
  assert.equal(seen.length,2);assert.ok(seen[0].stream_options);assert.equal(seen[1].stream_options,undefined);
});
test('timeout 08 cancel before first token closes the upstream',async t=>{
  const connected=Promise.withResolvers(),closed=Promise.withResolvers(),ac=new AbortController();
  const url=await listen(t,(_req,res)=>{res.once('close',closed.resolve);connected.resolve();});
  const next=ollamaProvider(url).chat({...input,signal:ac.signal}).next();
  await connected.promise;ac.abort();await assert.rejects(next,{code:'MODEL_CANCELLED'});await closed.promise;
});
test('timeout 09 cancel after a token',async t=>{
  const ac=new AbortController(),url=await listen(t,(_req,res)=>res.write(content('before')));
  const it=ollamaProvider(url).chat({...input,signal:ac.signal});assert.equal((await it.next()).value.text,'before');
  ac.abort();await assert.rejects(it.next(),{code:'MODEL_CANCELLED'});
});
test('timeout 10 caller cancellation wins when both events are observable',()=>{
  const clock=new Clock(),ac=new AbortController(),d=responseDeadline(1,ac.signal,clock);
  clock.advance(60000);ac.abort();assert.throws(()=>d.check(),{code:'MODEL_CANCELLED'});d.close();assert.equal(clock.timers.size,0);
});
test('timeout 11 a changed setting starts with the next model invocation',async t=>{
  const clock=new Clock();let minutes=1;const url=await listen(t,(_req,res)=>res.write(content('a')));
  const provider=ollamaProvider(url,{clock,getMinutes:()=>minutes}),first=provider.chat(input);await first.next();
  minutes=30;clock.advance(61000);await assert.rejects(first.next(),{code:'MODEL_TIMEOUT',minutes:1});
  const second=provider.chat(input);assert.equal((await second.next()).value.text,'a');clock.advance(61000);await second.return();assert.equal(clock.timers.size,0);
});
test('timeout 12 Ollama returns the final token count and Unicode',async t=>{
  const url=await listen(t,(_req,res)=>res.end(content('ответ')+done));const rows=await collect(ollamaProvider(url).chat(input));
  assert.deepEqual(rows[0],{type:'content',text:'ответ'});assert.equal(rows.at(-1).stats.tokens,3);
});
test('timeout 13 OpenAI-compatible SSE completion and provider errors',async t=>{
  let ok=true;const url=await listen(t,(_req,res)=>{if(ok)res.end(finish);else{res.writeHead(503);res.end('busy');}});
  const p=openaiProvider(url);assert.equal((await collect(p.chat(input))).at(-1).type,'done');ok=false;
  await assert.rejects(collect(p.chat(input)),{code:'MODEL_PROVIDER_ERROR'});
});
test('timeout 14 remote peer receives only the remaining generation budget',async t=>{
  const clock=new Clock(),budget=[];
  const url=await listen(t,(req,res)=>{budget.push(Number(req.headers['x-kvalah-model-budget-ms']));
    if(budget.length===1){clock.advance(90000);res.writeHead(400);res.end('unsupported stream_options');}else res.end(finish);});
  await collect(openaiProvider(url,'',{peer:true,clock,getMinutes:()=>2}).chat(input));assert.deepEqual(budget,[120000,30000]);
});
test('timeout 15 guarded Hybrid local provider keeps one budget through retry',async t=>{
  const clock=new Clock();let count=0;
  const url=await listen(t,(_req,res)=>{if(++count===1){clock.advance(50000);res.writeHead(400);res.end('response_format');}else{clock.advance(10001);res.end(finish);}});
  const p=guardedOpenai(url,'',{clock,getMinutes:()=>1});
  await assert.rejects(collect(p.chat(input)),{code:'MODEL_TIMEOUT',minutes:1});assert.equal(count,2);
});
test('timeout 16 interrupted stream preserves the partial answer in chat storage',async t=>{
  const parts=Array.from({length:40},(_,i)=>'сохранено '+i+'。');
  const expected=parts.join('');
  const url=await listen(t,(req,res)=>{if(req.url==='/api/show')res.end('{"capabilities":[]}');else res.end(parts.map(content).join(''));});
  const f=await appFixture(t,url),chat=(await f.app.api('/api/chats',{})).body;
  const events=await f.app.turn({chatId:chat.id,text:'test',agent:false});
  assert.equal(events.at(-1).code,'MODEL_STREAM_INTERRUPTED');
  assert.equal(events.filter(e=>e.type==='delta').map(e=>e.text).join(''),expected);
  await f.restart();
  const record=(await f.app.api('/api/chats/get?id='+chat.id)).body;
  assert.ok(record.messages.some(m=>m.role==='assistant'&&m.content===expected));
});
test('timeout 17 cancellation releases the chat slot for a subsequent request',async t=>{
  let calls=0;const url=await listen(t,(req,res)=>{if(req.url==='/api/show')res.end('{"capabilities":[]}');else if(req.url==='/api/ps')res.end('{"models":[]}');else if(++calls===1)res.write(content('started'));else res.end(content('next')+done);});
  const f=await appFixture(t,url),chat=(await f.app.api('/api/chats',{})).body;let run;
  const e=await f.app.turn({chatId:chat.id,text:'first',agent:false},async event=>{if(event.type==='start')run=event.runId;if(event.type==='delta')await f.app.api('/api/cancel',{id:run});});
  assert.equal(e.at(-1).code,'MODEL_CANCELLED');assert.deepEqual((await f.app.api('/api/state')).body.active,[]);
  const second=await f.app.turn({chatId:chat.id,text:'again',agent:false});assert.equal(second.at(-1).type,'done');
});
test('timeout 18 labels, limits and the applied duration in all locales',()=>{
  for(const lang of Object.keys(DICTS)){assert.ok(DICTS[lang]['settings.modelResponseTimeout']);assert.ok(tr('srv.timeout',{minutes:73},lang).includes('73'));assert.ok(tr('srv.badResponseTimeout',{max:1440},lang).includes('1440'));}
});
test('timeout 19 health and discovery do not allocate a generation deadline',async t=>{
  const clock=new Clock();let reads=0;const url=await listen(t,(_req,res)=>res.end('{"models":[]}'));
  const provider=ollamaProvider(url,{clock,getMinutes:()=>{reads++;return 30;}});await provider.health();await provider.models();assert.equal(reads,0);assert.equal(clock.timers.size,0);
  const devices=await fs.readFile(new URL('../devices.mjs',import.meta.url),'utf8');assert.match(devices,/STALL_STOP_MS=Number\(process.env.KVALAH_POOL_STALL_STOP_MS\)\|\|600000/);
});
