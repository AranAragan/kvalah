import assert from 'node:assert/strict';
import {createPrivateKey,X509Certificate} from 'node:crypto';
import {createServer,request} from 'node:https';
import {once} from 'node:events';
import {canonicalJSON,hashJSON} from '../../../compute/protocol/hash.mjs';

// Loopback-only test ingress. The synthetic authority supplies its own TLS
// identity, and the real Coordinator still authenticates every forwarded call.
export async function evaluationFaultProxy(coordinator){
  const origin=new URL(coordinator.endpoint);
  assert.equal(origin.hostname,'127.0.0.1');
  const {identity}=coordinator;
  const certificate=new X509Certificate(Buffer.from(identity.cert,'base64')).toString();
  const key=createPrivateKey({key:Buffer.from(identity.key,'base64'),format:'der',type:'pkcs8'}).export({format:'pem',type:'pkcs8'});
  const trace=[];
  let receiptFault=false,dropAck=false,holdStatus=false,blockedPart=null,blockedRenewal=null;
  let staging=null,statusFault=null,dropRelease=null;
  let blockedRelease=null,stageRetrySeconds=2,trackRenew=false;
  let activeData=0,maxData=0;
  const response503=(reply,seconds=2)=>{
    reply.writeHead(503,{'Content-Type':'application/json','Retry-After':String(seconds)});
    reply.end(JSON.stringify({error:{code:'UNAVAILABLE',message:'controlled test pause'}}));
  };
  const server=createServer({cert:certificate,key},async (incoming,reply)=>{
    try{
      const path=incoming.url.split('?')[0];
      const evaluation=path.startsWith('/v2/fusion/evaluation/');
      const receipt=evaluation&&path.endsWith('/receipt');
      const status=evaluation&&path.endsWith('/status');
      const renew=evaluation&&path.endsWith('/renew');
      const release=evaluation&&path.endsWith('/release');
      const storagePart=path.startsWith('/v2/storage/')&&path.includes('/parts/');
      const data=receipt||path.includes('/parts/');
      if(data){
        activeData++;
        maxData=Math.max(maxData,activeData);
        let counted=true;
        const released=()=>{if(counted){activeData--;counted=false;}};
        reply.once('finish',released);
        reply.once('close',released);
      }
      if(path==='/v2/devices/heartbeat'||evaluation&&path.endsWith('/renew'))trace.push({event:'control',path,at:Date.now()});
      if(blockedRenewal&&evaluation&&path.endsWith('/'+blockedRenewal+'/renew')){
        trace.push({event:'renew_503',path,at:Date.now()});
        response503(reply);
        return;
      }
      if(release&&blockedRelease&&(blockedRelease==='*'||path.includes('/'+blockedRelease+'/'))){
        trace.push({event:'expiry_release_blocked',path,at:Date.now()});
        response503(reply);
        return;
      }
      if((holdStatus&&status)||(status&&statusFault?.count>0&&path.includes('/'+statusFault.id+'/'))){
        if(statusFault?.count>0&&path.includes('/'+statusFault.id+'/'))statusFault.count--;
        trace.push({event:'status_503',path,at:Date.now()});
        response503(reply);
        return;
      }
      if(evaluation&&staging&&path.includes('/parts/')){
        trace.push({event:'staging_'+staging,path,at:Date.now()});
        if(staging==='blocked')response503(reply,stageRetrySeconds);
        else{
          reply.writeHead(403,{'Content-Type':'application/json'});
          reply.end(JSON.stringify({error:{code:'FORBIDDEN_SCOPE',message:'controlled scope failure'}}));
        }
        return;
      }
      if(blockedPart&&storagePart&&path.includes('/'+blockedPart+'/')){
        trace.push({event:'storage_503',path,at:Date.now()});
        response503(reply);
        return;
      }
      let payload;
      if(receipt){
        const chunks=[];
        let length=0;
        for await(const chunk of incoming){
          length+=chunk.length;
          if(length>2*1024*1024)throw Error('Receipt exceeds fixture upload budget');
          chunks.push(chunk);
        }
        payload=Buffer.concat(chunks);
        const {envelope}=JSON.parse(payload);
        trace.push({event:receiptFault?'receipt_503':'receipt_forwarded',at:Date.now(),
          digest:hashJSON(envelope),payload_bytes:Buffer.byteLength(canonicalJSON(envelope)),wire_body_bytes:length});
        if(receiptFault){
          response503(reply);
          return;
        }
      }
      const upstream=request(origin,{method:incoming.method,path:incoming.url,headers:incoming.headers,ca:certificate,
        checkServerIdentity:()=>undefined},async response=>{
        if(release&&response.statusCode===200)trace.push({event:'release_accepted',path,at:Date.now()});
        if(receipt&&dropAck&&response.statusCode===200){
          dropAck=false;
          holdStatus=true;
          trace.push({event:'receipt_ack_dropped',at:Date.now()});
          response.resume();
          reply.destroy();
          return;
        }
        if(release&&dropRelease&&path.includes('/'+dropRelease+'/')&&response.statusCode===200){
          dropRelease=null;
          trace.push({event:'release_ack_dropped',path,at:Date.now()});
          response.resume();
          reply.destroy();
          return;
        }
        if((status||renew&&trackRenew)&&response.statusCode===200){
          try {
            const chunks=[];
            let length=0;
            for await(const chunk of response){
              length+=chunk.length;
              if(length>65536)throw Error('Status exceeds fixture budget');
              chunks.push(chunk);
            }
            const bytes=Buffer.concat(chunks);
            const body=JSON.parse(bytes);
            trace.push({event:status?'status_confirmed':'renew_confirmed',path,at:Date.now(),
              body:status?body:{expires:body.expires}});
            reply.writeHead(response.statusCode,response.headers);
            reply.end(bytes);
          }catch{
            if(!reply.headersSent&&!reply.destroyed)response503(reply);
            else reply.destroy();
          }
          return;
        }
        reply.writeHead(response.statusCode,response.headers);
        response.pipe(reply);
      });
      upstream.on('error',()=>{if(!reply.headersSent&&!reply.destroyed)response503(reply);else reply.destroy();});
      reply.on('close',()=>{if(!reply.writableFinished)upstream.destroy();});
      if(payload)upstream.end(payload);
      else incoming.pipe(upstream);
    }catch{
      if(!reply.headersSent&&!reply.destroyed)response503(reply);
      else reply.destroy();
    }
  });
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  return {endpoint:`https://127.0.0.1:${server.address().port}`,trace,
    maxData:()=>maxData,
    faultReceipts(enabled){receiptFault=enabled;},
    failStorage(id){blockedPart=id;},
    holdRenewal(id){blockedRenewal=id;},
    stagingFault(mode,seconds=2){staging=mode;stageRetrySeconds=seconds;},
    expiryObservation(id){blockedRelease=id;trackRenew=Boolean(id);},
    failTerminalStatus(id,count){statusFault={id,count};},
    loseReleaseAck(id){dropRelease=id;},
    failAck(){dropAck=true;},
    allowStatus(){holdStatus=false;},
    async stop(){server.closeAllConnections();await new Promise(resolve=>server.close(resolve));}};
}
