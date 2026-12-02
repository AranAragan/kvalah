import {spawn} from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import {Readable} from 'node:stream';
import {tr} from '../../i18n.mjs';
import {DEFAULT_RESPONSE_MINUTES,modelError} from '../../offload/compute/model-deadline.mjs';

const protocol='kvalah-desktop-lab/1';
const limit=32<<20;

// Only Electron main or the local HTTP server owns these anonymous pipes.
// Renderer requests cannot select an executable, a profile or an operation.
export async function openNativeDesktop(profile,env=process.env,{inferenceOnly=false}={}){
  if(!env.KVALAH_TEST_ROOT||!env.KVALAH_RUST_DESKTOP_BINARY)throw Error('An isolated desktop lab and a native binary are required');
  const [root,dir]=await Promise.all([fs.realpath(env.KVALAH_TEST_ROOT),fs.realpath(profile)]);
  if(path.relative(root,dir)!=='data'||!path.isAbsolute(env.KVALAH_RUST_DESKTOP_BINARY))throw Error('Invalid desktop lab directory');
  if(await fs.readFile(path.join(dir,'.kvalah-desktop-lab'),'utf8')!==protocol)throw Error('Invalid desktop lab marker');
  const child=spawn(env.KVALAH_RUST_DESKTOP_BINARY,inferenceOnly?[dir,'--inference']:[dir],{windowsHide:true,stdio:['pipe','pipe','pipe']});
  const held=new Set(),pending=new Map();
  let seq=0,buffer=Buffer.alloc(0),closed=false;
  function releasePause(id){held.delete(id);if(!held.size)child.stdout.resume();}
  function stop(){
    if(closed)return;
    closed=true;
    for(const item of pending.values())item.reject(Error('Desktop backend disconnected'));
    pending.clear();held.clear();child.stdin.destroy();child.kill();
  }
  child.stderr.resume();child.on('error',stop);child.on('exit',stop);child.stdin.on('error',stop);
  child.stdout.on('data',part=>{
    buffer=Buffer.concat([buffer,part]);
    try{
      while(buffer.length>=4){
        const n=buffer.readUInt32BE(0);
        if(!n||n>limit)throw Error('Invalid desktop frame');
        if(buffer.length<4+n)break;
        const frame=JSON.parse(buffer.toString('utf8',4,4+n));buffer=buffer.subarray(4+n);
        const item=pending.get(frame.id);if(!item)throw Error('Unknown desktop reply');
        if('event' in frame){item.event(frame.event);continue;}
        pending.delete(frame.id);releasePause(frame.id);
        if(frame.error)item.reject(modelError(frame.error,frame.error));
        else item.resolve(frame.result);
      }
    }catch{stop();}
  });
  function request(command,event=()=>{}){
    if(closed)throw Error('Desktop backend disconnected');
    const id=++seq,frame=Buffer.from(JSON.stringify({id,command}));
    if(frame.length>limit)throw Error('Desktop request exceeds frame limit');
    const header=Buffer.alloc(4);header.writeUInt32BE(frame.length);
    const promise=new Promise((resolve,reject)=>{
      pending.set(id,{resolve,reject,event});child.stdin.write(Buffer.concat([header,frame]));
    });
    if(env.KVALAH_DESKTOP_TIMINGS==='1'&&command.op!=='generate'){
      const started=performance.now();
      const record=()=>console.error(JSON.stringify({event:'desktop_control_ipc',op:command.op,microseconds:(performance.now()-started)*1000}));
      promise.then(record,record);
    }
    return {id,promise};
  }
  const call=command=>request(command).promise;
  const workspace=path.join(root,'workspace');
  function relative(target){
    const name=path.relative(workspace,target);
    if(!path.isAbsolute(target)||path.isAbsolute(name)||name==='..'||name.startsWith('..'+path.sep))throw Error('File is outside the Desktop lab workspace');
    return name;
  }
  const files={
    createProject:target=>call({op:'project_directory',path:relative(target)}),
    git:(target,operation)=>call({op:'git',path:relative(target),operation}),
    read:async target=>Buffer.from((await call({op:'file_read',path:relative(target)})).base64,'base64'),
    list:target=>call({op:'directory_list',path:relative(target)}),
    change:(target,expected,bytes)=>call({op:'file_change',path:relative(target),expected,contents:bytes?.toString('base64')??null}),
  };
  try{if((await call({op:'hello'})).protocol!==protocol)throw Error('Desktop protocol mismatch');}
  catch(error){stop();throw error;}
  function provider(wire,existing,getMinutes){
    return {...existing,async *chat(input){
      const {signal,...args}=input;
      const minutes=input.responseTimeoutMinutes??getMinutes?.()??DEFAULT_RESPONSE_MINUTES;
      if(signal?.aborted)throw modelError('MODEL_CANCELLED',tr('srv.replyStopped'));
      let cancelled=false,terminalError;
      const events=new Readable({objectMode:true,read(){releasePause(job.id);}});
      const job=request({op:'generate',endpoint:wire,input:{...args,responseTimeoutMinutes:minutes}},event=>{
        if(!cancelled&&!events.push(event)){held.add(job.id);child.stdout.pause();}
      });
      const cancel=()=>{
        if(cancelled)return;
        cancelled=true;releasePause(job.id);
        if(pending.has(job.id))call({op:'cancel',target:job.id}).catch(()=>{});
      };
      const settled=job.promise.then(()=>events.push(null),error=>{
        if(error.code==='MODEL_TIMEOUT'){error.minutes=minutes;error.message=tr('srv.timeout',{minutes});}
        if(error.code==='MODEL_CANCELLED')error.message=tr('srv.replyStopped');
        if(error.code==='MODEL_STREAM_INTERRUPTED')error.message=tr('srv.streamBroken');
        if(error.code==='MODEL_CANCELLED'||signal?.aborted)events.destroy(error);
        else {
          // IPC can deliver content and the terminal frame in one read. EOF lets
          // the consumer persist every accepted delta before observing the error.
          terminalError=error;
          events.push(null);
        }
      });
      signal?.addEventListener('abort',cancel,{once:true});
      try{
        yield* events;
        if(terminalError)throw terminalError;
      }finally{
        signal?.removeEventListener('abort',cancel);cancel();await settled;
      }
    }};
  }
  const keeper=new Set();
  function write(command){
    const promise=call(command);keeper.add(promise);promise.then(()=>keeper.delete(promise),()=>keeper.delete(promise));return promise;
  }
  return {
    provider,call,files,workspace,
    async checkWorkspace(target){
      relative(target);
      const real=await fs.realpath(target);
      relative(real);
      return real;
    },
    close:async()=>{child.stdin.end();if(!closed)await new Promise(resolve=>child.once('exit',resolve));},
    async store(){return {chats:await call({op:'list_chats'}),dir:path.join(dir,'chats'),
      save:chat=>write({op:'save_chat',chat}),remove:chat_id=>write({op:'remove_chat',chat_id}),flush:()=>Promise.all([...keeper])};},
  };
}
