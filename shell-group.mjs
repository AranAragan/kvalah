import {execFile,execFileSync,spawn} from 'node:child_process';
import {fileURLToPath} from 'node:url';

export function groupIsEmpty(group,leader){
  return new Promise((resolve,reject)=>{
    const probe=execFile('/bin/ps',['-ax','-o','pid=','-o','pgid=','-o','stat='],
      {encoding:'utf8',timeout:1000,maxBuffer:1024*1024},(error,stdout)=>{
        if(error){reject(error);return;}
        const entries=stdout.trim().split('\n').map(line=>/^\s*(\d+)\s+(\d+)\s+(\S+)\s*$/.exec(line));
        if(entries.some(entry=>!entry)){reject(Error('Unexpected process group information'));return;}
        const active=entries.some(([,pid,pgid,status])=>
          Number(pgid)===group&&Number(pid)!==leader&&Number(pid)!==probe.pid&&!status.startsWith('Z'));
        resolve(!active);
      });
  });
}

// Only the detached leader can signal the group. It remains present even if
// the command shell exits, so a delayed escalation never uses a recycled PID.
function supervise(command){
  const pid=process.pid;
  const group=Number(execFileSync('/bin/ps',['-p',String(pid),'-o','pgid='],
    {encoding:'utf8',timeout:1000}).trim());
  if(group!==pid)throw Error('The shell supervisor does not own its process group.');
  let stopping=false,finished=false,checking=false,poll,escalation,exitCode;

  function stop(){
    if(stopping||finished)return;
    stopping=true;
    process.kill(0,'SIGTERM');
    escalation=setTimeout(()=>process.kill(0,'SIGKILL'),750);
    void check();
  }

  function finish(){
    finished=true;
    clearTimeout(poll);
    clearTimeout(escalation);
    process.removeListener('disconnect',stop);
    if(process.connected)process.disconnect();
    process.exitCode=exitCode??1;
  }

  async function check(){
    if(finished||checking)return;
    checking=true;
    try{
      if(await groupIsEmpty(group,pid))finish();
      else poll=setTimeout(()=>void check(),125);
    }catch(error){
      process.stderr.write('Shell supervisor could not inspect its process group: '+error.message+'\n');
      stop();
    }finally{
      checking=false;
    }
  }

  process.on('message',message=>{if(message==='stop')stop();});
  process.on('SIGTERM',stop);
  process.once('disconnect',stop);
  const child=spawn('/bin/sh',['-c',command],{stdio:['ignore','inherit','inherit']});
  child.on('error',error=>{
    process.stderr.write(error.message+'\n');
    exitCode=1;
    void check();
  });
  child.on('exit',code=>{
    exitCode=code;
    if(!stopping)void check();
  });
}

if(process.platform!=='win32'&&process.send&&process.argv[1]===fileURLToPath(import.meta.url)){
  supervise(process.argv[2]);
}
