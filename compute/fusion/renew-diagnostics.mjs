import fs from 'node:fs';
import {performance} from 'node:perf_hooks';

const identifier=value=>typeof value==='string'&&/^[\w.-]{1,80}$/.test(value)?value:null;
const stages=new Set(['tls','connect','send','read','decode','timeout','admission','request','response','limit']);
export const transientRenew=category=>['UNAVAILABLE','RATE_LIMITED','TRANSPORT_ERROR','TIMEOUT','UNKNOWN'].includes(category);

export function renewCategory({code,status,errno,source}){
  if(code==='BAD_SIGNATURE')return 'INVALID_SIGNATURE';
  if(code==='LEASE_EXPIRED')return 'EXPIRED_LEASE';
  if(source==='http'&&status===429&&code==='RATE_LIMITED')return 'RATE_LIMITED';
  if(source==='http'&&status===503&&code==='UNAVAILABLE')return 'UNAVAILABLE';
  if(errno==='ETIMEDOUT'||errno==='ESOCKETTIMEDOUT'||errno==='TIMEOUT')return 'TIMEOUT';
  if(source==='transport')return 'TRANSPORT_ERROR';
  return 'UNKNOWN';
}

export function createRenewJournal(file){
  return record=>{
    if(!file)return;
    try{
      if(fs.existsSync(file)&&fs.statSync(file).size>1024*1024)fs.renameSync(file,file+'.previous');
      fs.appendFileSync(file,JSON.stringify(record)+'\n',{mode:0o600});
    }catch(error){
      if(error.code!=='ENOENT')return false;
    }
  };
}

export function createRenewObserver(write,onEvent,now=Date.now){
  const failures=new Map();
  return async (assignmentId,call)=>{
    const began=performance.now(),attempt=failures.get(assignmentId);
    const publish=record=>{
      const value={assignment_id:identifier(assignmentId),at:now(),duration_ms:Math.round(performance.now()-began),...record};
      write(value);onEvent(record.event,value);
    };
    try{
      const reply=await call();
      if(attempt){
        failures.delete(assignmentId);
        publish({event:'renew.recovered',retry_count:attempt.count,correlation_id:identifier(reply.correlation_id),
          source:'http',status:200,paused_ms:now()-attempt.since});
      }
      return reply;
    }catch(error){
      const rpc=error.rpc??{},code=identifier(error.code),status=rpc.status??error.httpStatus??null;
      const source=['http','transport','local','circuit'].includes(rpc.source)?rpc.source:status?'http':'local';
      const errno=identifier(rpc.errno),category=renewCategory({code,status,errno,source});
      const record={event:'renew.failed',correlation_id:identifier(rpc.correlation_id??error.correlationId),code,status,errno,
        stage:stages.has(rpc.stage)?rpc.stage:'request',source,category,retry_count:attempt?.count??0};
      failures.set(assignmentId,{count:(attempt?.count??0)+1,since:attempt?.since??now()});
      if(failures.size>64)failures.delete(failures.keys().next().value);
      publish(record);
      error.renewCategory=category;
      throw error;
    }
  };
}
