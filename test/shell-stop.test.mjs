import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';
import {test} from 'node:test';
import {runShell} from '../shell-runner.mjs';

const win=process.platform==='win32';
const quote=value=>"'"+value.replaceAll("'","'\\''")+"'";
function alive(pid){
  try{
    const state=execFileSync('/bin/ps',['-p',String(pid),'-o','stat='],{encoding:'utf8'}).trim();
    return state!==''&&!state.startsWith('Z');
  }catch(error){
    if(error.status===1)return false;
    throw error;
  }
}

test('shell returns its exit status and bounded output on the host',async()=>{
  const run={controller:new AbortController()};
  const result=await runShell(win?'Write-Output ready':"printf 'ready\\n'",os.tmpdir(),run,()=>{},5);
  assert.equal(result.exitCode,0);
  assert.match(result.output,/ready/);
  assert.equal(result.error,null);
  assert.equal(run.child,null);
});

for(const kind of ['Stop','timeout','output cap']){
  test('POSIX '+kind+' drains the owned group even when a child ignores SIGTERM', {skip:win,timeout:12000},async t=>{
    const cwd=await fs.mkdtemp(path.join(os.tmpdir(),'kvalah-shell-stop-'));
    const run={controller:new AbortController()};
    const fixture=path.join(cwd,'stubborn.mjs');
    let pid;
    t.after(async()=>{
      // The fixture has its own deadline, including on test failure.
      if(pid)for(let i=0;i<70&&alive(pid);i++)await delay(100);
      if(pid)assert.equal(alive(pid),false,'fixture still present after its own deadline');
      await fs.rm(cwd,{recursive:true,force:true});
    });
    await fs.writeFile(fixture,`
      process.on('SIGTERM',()=>{});
      console.log('PID='+process.pid);
      if(process.argv[2]==='output cap')setTimeout(()=>process.stdout.write(Buffer.alloc(230000,65)),150);
      setTimeout(()=>process.exit(0),6000);
    `);
    const leaderAction=kind==='Stop'?'exit 0':'wait';
    const command=quote(process.execPath)+' '+quote(fixture)+' '+quote(kind)+' & '+leaderAction;
    const result=await runShell(command,cwd,run,(_event,{text})=>{
      const found=/PID=(\d+)/.exec(text);
      if(found&&!pid){
        pid=Number(found[1]);
        if(kind==='Stop')setTimeout(()=>run.controller.abort(),180);
      }
    },kind==='timeout'?1.5:5);
    const messages={'Stop':/остановлена/,timeout:/Превышено время/,'output cap':/Вывод превысил/};
    assert.ok(pid,'the actual stubborn child started');
    assert.match(result.error,messages[kind]);
    assert.equal(alive(pid),false,'shell completed before its child stopped');
    assert.equal(run.child,null);
  });
}
