import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import {createHash} from 'node:crypto';
import {mockModel,startApp,tempDir} from '../../../test/helpers.mjs';

const [executable,output]=process.argv.slice(2);
if(!executable||!output)throw Error('Usage: node desktop.mjs NATIVE_BINARY RESULT_JSON');
const binary=await fs.realpath(executable),root=await tempDir('kvalah-rust07-');
const results=[];
const reply='Проверено — 日本語. Streaming over localhost.';
const model=await mockModel(()=>({content:reply}));
const legacy={id:'fixture-legacy',title:'Старый чат',messages:[],uploads:[],updated:1,custom:{retained:true}};
try{
  for(const provider of ['ollama','openai']){
    for(const backend of ['node','rust']){
      const testRoot=path.join(root,backend+'-'+provider),data=path.join(testRoot,'data'),workspace=path.join(testRoot,'workspace');
      await fs.mkdir(data,{recursive:true});await fs.mkdir(workspace);
      await fs.writeFile(path.join(data,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
      await fs.writeFile(path.join(data,'chats.json'),JSON.stringify([legacy]));
      const env={KVALAH_TEST_ROOT:testRoot,KVALAH_DESKTOP_BACKEND:backend==='rust'?'rust-lab':'node',KVALAH_RUST_DESKTOP_BINARY:binary};
      let app=await startApp({data,workspace,modelUrl:model.url,env});
      try{
        assert.deepEqual((await app.api('/api/chats/get?id='+legacy.id)).body,legacy);
        const saved=await app.api('/api/settings',{workspace,context:16384,model:'mock',provider,baseUrl:model.url+'/v1',ollamaUrl:model.url,modelResponseTimeoutMinutes:30});
        assert.equal(saved.status,200,JSON.stringify(saved.body));
        const uploaded=await app.api('/api/upload',{chatId:legacy.id,name:'Заметка.txt',mime:'text/plain',base64:Buffer.from('Файл 日本語').toString('base64')});
        assert.equal(uploaded.status,200);assert.equal(uploaded.body.kind,'text');
        assert.equal(await fs.readFile(path.join(data,'uploads',uploaded.body.id),'utf8'),'Файл 日本語');
        const stream=await app.turn({chatId:legacy.id,text:'What is the status?',agent:false,attachments:[uploaded.body.id]});
        assert.equal(stream.at(-1).type,'done',JSON.stringify(stream));
        assert.equal(stream.filter(e=>e.type==='delta').map(e=>e.text).join(''),reply);
        const stored=(await app.api('/api/chats/get?id='+legacy.id)).body;
        assert.equal(stored.messages.at(-1).content,reply);
        assert.equal(stored.custom.retained,true);
        assert.equal(stored.uploads[0].id,uploaded.body.id);
        if(backend==='rust'){
          const denied=await app.api('/api/project/open',{chatId:legacy.id,path:root});assert.ok(denied.status>=400);
        }
        const digest=createHash('sha256').update(await fs.readFile(path.join(data,'chats',legacy.id+'.json'))).digest('hex');
        await app.stop();app=null;
        const fallback=await startApp({data,workspace,modelUrl:model.url,env:{...env,KVALAH_DESKTOP_BACKEND:'node'}});
        try{
          assert.equal((await fallback.api('/api/state')).body.settings.modelResponseTimeoutMinutes,30);
          assert.deepEqual((await fallback.api('/api/chats/get?id='+legacy.id)).body,stored);
          assert.equal(createHash('sha256').update(await fs.readFile(path.join(data,'chats',legacy.id+'.json'))).digest('hex'),digest);
        }finally{await fallback.stop();}
        results.push({backend,provider,stream:stream.map(e=>e.type),partial:stream.filter(e=>e.type==='delta').length,
          content_sha256:createHash('sha256').update(reply).digest('hex'),persisted_sha256:digest,node_reopen:true,old_fields_preserved:true});
      }finally{if(app)await app.stop();}
    }
    const [n,r]=results.slice(-2);
    assert.deepEqual(n.stream,r.stream,provider+' renderer event order');
    assert.equal(n.content_sha256,r.content_sha256);
  }
  await fs.writeFile(output,JSON.stringify({status:'PASS',scope:'isolated Desktop HTTP, IPC and synthetic loopback providers',results},null,2)+'\n');
  console.log('PASS four desktop/provider cases, Unicode, history and Node reopen');
}finally{
  await model.close();
  await fs.rm(root,{recursive:true,force:true,maxRetries:3});
}
