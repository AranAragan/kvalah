import {fork,spawn} from 'node:child_process';
import {groupIsEmpty} from './shell-group.mjs';

export function runShell(command,cwd,run,send,timeoutSeconds=300){
  const stopped='Команда остановлена пользователем';
  const unconfirmed='Завершение группы процессов не подтверждено.';
  const signal=run.controller.signal;
  if(signal.aborted)return Promise.resolve({exitCode:null,output:'',error:stopped});
  const windows=process.platform==='win32';
  return new Promise((resolve,reject)=>{
    let child;
    if(windows){
      const encoded=Buffer.from('[Console]::OutputEncoding=[System.Text.Encoding]::UTF8\n$ErrorActionPreference="Stop"\n$global:LASTEXITCODE=0\n'+command+'\nif($LASTEXITCODE -ne 0){exit $LASTEXITCODE}','utf16le').toString('base64');
      child=spawn('powershell.exe',['-NoLogo','-NoProfile','-NonInteractive','-OutputFormat','Text','-EncodedCommand',encoded],{cwd,windowsHide:true,stdio:['ignore','pipe','pipe']});
    }else{
      child=fork(new URL('./shell-group.mjs',import.meta.url),[command],
        {cwd,detached:true,execArgv:[],stdio:['ignore','pipe','pipe','ipc']});
    }
    run.child=child;
    let output='',settled=false,bytes=0,forced=null,killTimer;

    function finish(error,code,closed=true){
      if(closed&&run.child===child)run.child=null;
      if(settled)return;
      settled=true;
      clearTimeout(timeout);
      clearTimeout(killTimer);
      signal.removeEventListener('abort',abort);
      if(error)reject(error);
      else resolve({exitCode:code,output:output.slice(-40000),error:forced});
    }

    function terminate(reason){
      if(forced||settled)return;
      forced=reason;
      if(windows){
        if(child.pid){
          const killer=spawn('taskkill.exe',['/PID',String(child.pid),'/T','/F'],{windowsHide:true,stdio:'ignore'});
          killer.on('error',()=>child.kill());
          killer.on('close',code=>{if(code!==0)child.kill();});
        }
        killTimer=setTimeout(()=>{child.kill();child.stdout.destroy();child.stderr.destroy();finish(null,null);},3000);
      }else{
        if(child.connected)child.send('stop',()=>{});
        // Keep observing close after this deadline. A timer can only report
        // uncertainty, never successful termination.
        killTimer=setTimeout(()=>finish(Error(reason+' '+unconfirmed),null,false),4000);
      }
    }

    const timeout=setTimeout(()=>terminate('Превышено время команды: '+timeoutSeconds+' секунд. Сборка не считается завершённой.'),timeoutSeconds*1000);
    const abort=()=>terminate(stopped);
    signal.addEventListener('abort',abort,{once:true});
    function capture(chunk,kind){
      if(settled)return;
      bytes+=chunk.length;
      if(bytes<200000){
        const text=chunk.toString('utf8');
        output+=text;
        send('terminal',{kind,text});
      }else terminate('Вывод превысил 200 КБ');
    }
    child.stdout.on('data',chunk=>capture(chunk,'stdout'));
    child.stderr.on('data',chunk=>capture(chunk,'stderr'));
    child.on('error',error=>{if(windows||!child.pid)finish(error);});
    child.on('close',async code=>{
      clearTimeout(timeout);
      if(run.child===child)run.child=null;
      if(settled)return;
      if(!windows&&child.pid){
        let empty=false;
        try{empty=await groupIsEmpty(child.pid);}catch{}
        if(!empty){finish(Error(unconfirmed));return;}
      }
      finish(null,code);
    });
    if(signal.aborted)abort();
  });
}
