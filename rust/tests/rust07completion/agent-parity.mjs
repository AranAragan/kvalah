import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import {execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {mockModel,startApp,tempDir} from '../../../test/helpers.mjs';
import {startNative} from './http-client.mjs';

const [binary,output,cycles]=process.argv.slice(2);
const exe=await fs.realpath(binary);
const root=await tempDir('kvalah-direct-agent-');
const before=Buffer.from('\ufeffHello\r\nСтарая строка\r\n');
const after=Buffer.from('\ufeffHello\r\nНовая строка\r\n');
const sum=b=>createHash('sha256').update(b).digest('hex');
const call=(name,args)=>({tool_calls:[{function:{name,arguments:args}}]});
const rows=[];
const sequence=cycles?Array.from({length:Number(cycles)},()=>['node','bridge','rust','rust','bridge','node']).flat():
  ['node','rust','rust','node'];

try{
  for(const mode of sequence){
    const lab=path.join(root,'run-'+rows.length),data=path.join(lab,'data'),workspace=path.join(lab,'workspace');
    const project=path.join(workspace,'project'),file=path.join(project,'article.txt');
    await fs.mkdir(project,{recursive:true});await fs.mkdir(data);await fs.writeFile(file,before);
    function git(args){return execFileSync('git',args,{cwd:project,encoding:'utf8',windowsHide:true}).trim();}
    git(['init','-q']);git(['add','article.txt']);git(['-c','user.name=Fixture','-c','user.email=fixture@example.invalid','commit','-qm','baseline']);
    const replies=[
      call('inspect_project',{path:'.'}),
      call('search_code',{pattern:'Hello'}),
      call('read_file',{path:'article.txt'}),
      call('update_plan',{steps:[{title:'Edit and test a temporary file'}]}),
      call('edit_file',{path:'article.txt',old_text:'Старая строка',new_text:'Новая строка'}),
      call('git_diff',{file:'article.txt'}),
      call('git_commit',{message:'Update lab description',files:['article.txt']}),
      {content:'Готово.'}
    ];
    const fence=async()=>JSON.parse(await fs.readFile(path.join(data,'resource-ownership.json'),'utf8'));
    const model_fences=[];
    const upstream=await mockModel(async(url,_body,index)=>{
      if(mode==='rust'&&url==='/api/chat')model_fences.push(await fence());
      return replies[index]||replies.at(-1);
    });
    const env={OLLAMA_URL:upstream.url,KVALAH_LANG:'ru',KVALAH_COMPUTE_LINK:'0',KVALAH_DESKTOP_TIMINGS:'1'};
    if(mode==='bridge'){
      await fs.writeFile(path.join(data,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
      Object.assign(env,{KVALAH_TEST_ROOT:lab,KVALAH_DESKTOP_BACKEND:'rust-lab',KVALAH_RUST_DESKTOP_BINARY:exe});
    }
    let runtime;
    try{
      runtime=mode==='rust'?await startNative(exe,{data,env}):await startApp({data,workspace,modelUrl:upstream.url,env});
      const room=(await runtime.api('/api/chats',{})).body;
      const opened=await runtime.api('/api/project/open',{chatId:room.id,path:project});
      assert.equal(opened.status,200,JSON.stringify(opened.body));
      const approvals=[];
      let approval_fence=null;
      const started=performance.now();
      let first=null;
      const events=await runtime.turn({chatId:room.id,text:'Внеси запланированное изменение в файл.',agent:true,model:'mock:latest'},async(event,api)=>{
        first??=performance.now()-started;
        if(event.type!=='approval')return;
        if(mode==='rust'){
          approval_fence=await fence();
          assert.equal(approval_fence.owner,null,'An idle model must yield before waiting for approval');
        }
        approvals.push(event.name);await api('/api/approve',{id:event.id,runId:event.runId,allowed:event.name==='git_commit'});
      });
      const duration=performance.now()-started;
      const results=events.filter(e=>e.type==='tool_result').map(e=>e.result);
      assert.equal(events.at(-1).type,'done',JSON.stringify(results));
      assert.ok(results.some(r=>r.committed),JSON.stringify(results));
      assert.deepEqual(approvals,['git_commit']);
      if(mode==='rust'){
        assert.equal(model_fences.length,8);
        assert.ok(model_fences.every(row=>row.owner==='agent_task'));
        assert.ok(model_fences.at(-1).generation>approval_fence.generation);
        assert.equal((await fence()).owner,null);
      }
      const changed=await fs.readFile(file);
      assert.deepEqual(changed,after);
      assert.equal(git(['rev-list','--count','HEAD']),'2');
      const observed=(await runtime.api('/api/project?chatId='+room.id)).body;
      const blockedReport=mode==='rust'&&!rows.some(row=>row.report_pending_persists);
      let report,backup,reportPendingPersists=false;
      if(blockedReport){
        report=path.join(project,observed.workflow.managedFiles['STATUS.md']);
        backup=report+'.fixture-saved';
        await fs.rename(report,backup);
        await fs.mkdir(report);
      }
      const check=await runtime.api('/api/project/undo',{chatId:room.id,changeId:observed.workflow.changes.at(-1).id});
      assert.equal(check.status,200,JSON.stringify(check.body));
      const undone=await fs.readFile(file);
      assert.deepEqual(undone,before);
      if(blockedReport){
        assert.equal(check.body.workflowReportPending,true);
        await fs.rmdir(report);
        await fs.rename(backup,report);
        await runtime.stop(); runtime=null;
        runtime=await startNative(exe,{data,env});
        const reopened=(await runtime.api('/api/project?chatId='+room.id)).body;
        assert.equal(reopened.workflow.managedReportPending,true);
        assert.equal(reopened.workflow.changes.at(-1).undone,true);
        assert.equal((await runtime.api('/api/project/undo',{chatId:room.id,changeId:observed.workflow.changes.at(-1).id})).status,400);
        assert.deepEqual(await fs.readFile(file),before);
        reportPendingPersists=true;
      }
      const timings=runtime.log().split(/\r?\n/).flatMap(line=>{
        try {const parsed=JSON.parse(line);return ['agent_timings','desktop_control_ipc'].includes(parsed.event)?[parsed]:[];}catch{return [];}
      });
      rows.push({mode,duration_ms:duration,http_first_event_ms:first,
        calls:events.filter(e=>e.type==='tool').map(e=>e.name),approvals,effects:[sum(before),sum(changed),sum(undone)],
        provider_calls:upstream.requests.filter(row=>row.url==='/api/chat').length,commit_count:2,timings,report_pending_persists:reportPendingPersists,
        ownership:mode==='rust'?{model_fences,approval_fence,terminal_owner:null}:null});
    }finally{await runtime?.stop();await upstream.close();}
  }
  const [reference,...compared]=rows;
  for(const row of compared){
    assert.deepEqual(row.effects,reference.effects);
    assert.deepEqual(row.calls,reference.calls);
    assert.equal(row.provider_calls,reference.provider_calls);
  }
  await fs.writeFile(output,JSON.stringify({status:'PASS',sequence,platform:process.platform,rows},null,2)+'\n');
  console.log('PASS direct Rust Agent effects, approvals, Git and undo against Node');
}finally{await fs.rm(root,{recursive:true,force:true,maxRetries:5});}
