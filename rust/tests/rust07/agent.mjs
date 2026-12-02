import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import {mockModel,startApp,tempDir} from '../../../test/helpers.mjs';

const [exe,output]=process.argv.slice(2);const binary=await fs.realpath(exe);
const parent=await tempDir('kvalah-agent-parity-'),rows=[];
const before=Buffer.from('\ufeffHello\r\nСтарая строка\r\n');
const after=Buffer.from('\ufeffHello\r\nНовая строка\r\n');
const sum=b=>createHash('sha256').update(b).digest('hex');
const call=(name,args)=>({tool_calls:[{function:{name,arguments:args}}]});
try{
  for(const backend of ['node','rust-lab']){
    const lab=path.join(parent,backend),data=path.join(lab,'data'),workspace=path.join(lab,'workspace'),repo=path.join(workspace,'project');
    await fs.mkdir(repo,{recursive:true});await fs.mkdir(data);
    await fs.writeFile(path.join(data,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
    const file=path.join(repo,'article.txt'),added=path.join(repo,'nested','added.txt'),outside=path.join(lab,'unapproved.txt');
    await fs.writeFile(file,before);await fs.writeFile(outside,'fixture outside selected workspace');
    const git=(...args)=>execFileSync('git',args,{cwd:repo,encoding:'utf8',windowsHide:true}).trim();
    git('init','-q');git('add','article.txt');git('-c','user.name=Fixture','-c','user.email=fixture@example.invalid','commit','-qm','baseline');
    const initial=git('rev-parse','HEAD');
    const turns=[call('list_files',{path:'.'}),call('search_code',{pattern:'Hello'}),call('read_file',{path:'article.txt'}),
      call('update_plan',{steps:[{title:'Edit and check the two files'}]}),
      call('edit_file',{path:'article.txt',old_text:'Старая строка',new_text:'Новая строка'}),
      call('apply_patch',{patch:'*** Begin Patch\n*** Add File: nested/added.txt\n+verified\n*** End Patch'}),
      call('git_diff',{file:'article.txt'}),call('git_commit',{message:'Update lab article',files:['article.txt','nested/added.txt']}),
      call('read_file',{path:outside}),{content:'Готово.'}];
    const mock=await mockModel(async(_url,_body,i)=>turns[i]||{content:'Готово.'});
    let app;
    try{
      app=await startApp({modelUrl:mock.url,data,workspace,env:{KVALAH_TEST_ROOT:lab,KVALAH_DESKTOP_BACKEND:backend,KVALAH_RUST_DESKTOP_BINARY:binary}});
      const chat=(await app.api('/api/chats',{})).body;
      assert.equal((await app.api('/api/project/open',{chatId:chat.id,path:repo})).status,200);
      const approvals=[];
      const start=performance.now();
      const events=await app.turn({chatId:chat.id,text:'Проверь файл и внеси запланированные изменения.',model:'mock:latest',agent:true},async(e,api)=>{
        if(e.type!=='approval')return;
        assert.ok(['request_access','git_commit'].includes(e.name),e.name);
        approvals.push(e.name);await api('/api/approve',{id:e.id,runId:e.runId,allowed:e.name==='git_commit'});
      });
      const task_ms=performance.now()-start;
      const toolResults=events.filter(e=>e.type==='tool_result').map(e=>e.result);
      assert.deepEqual(approvals,['git_commit','request_access'],JSON.stringify(toolResults));
      assert.ok(toolResults.some(r=>r.denied));assert.ok(toolResults.some(r=>r.committed),JSON.stringify(toolResults));
      assert.ok(!JSON.stringify(events).includes('fixture outside selected workspace'));
      assert.deepEqual(await fs.readFile(file),after);assert.equal(await fs.readFile(added,'utf8'),'verified\n');
      assert.notEqual(git('rev-parse','HEAD'),initial);assert.equal(git('rev-list','--count','HEAD'),'2');
      const history=(await app.api('/api/project?chatId='+chat.id)).body;
      for(const change of history.workflow.changes.toReversed()){
        const r=await app.api('/api/project/undo',{chatId:chat.id,changeId:change.id});assert.equal(r.status,200,JSON.stringify(r.body));
      }
      assert.deepEqual(await fs.readFile(file),before);await assert.rejects(fs.stat(added),{code:'ENOENT'});
      rows.push({backend,task_ms,approvals,tools:events.filter(e=>e.type==='tool').map(e=>e.name),before:sum(before),applied:sum(after),
        undone:sum(await fs.readFile(file)),file_add_undone:true,commit_count:2,private_read_denied:true,events:events.map(e=>e.type)});
    }finally{await app?.stop();await mock.close();}
  }
  assert.deepEqual(rows[0].tools,rows[1].tools);assert.deepEqual(rows[0].events,rows[1].events);
  await fs.writeFile(output,JSON.stringify({status:'PASS',scope:'real desktop API with synthetic model, temporary Git repository, exact byte-level effects',rows},null,2)+'\n');
  console.log('PASS agent tools, rejections, commit and both undo operations on Node and Rust');
}finally{await fs.rm(parent,{recursive:true,force:true,maxRetries:3});}
