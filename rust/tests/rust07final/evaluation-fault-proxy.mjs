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
  let activeData=0,maxData=0;
  const response503=reply=>{
    reply.writeHead(503,{'Content-Type':'application/json','Retry-After':'2'});
    reply.end(JSON.stringify({error:{code:'UNAVAILABLE',message:'controlled test pause'}}));
  };
  const server=createServer({cert:certificate,key},async (incoming,reply)=>{
    try{
      const path=incoming.url.split('?')[0];
      const evaluation=path.startsWith('/v2/fusion/evaluation/');
      const receipt=evaluation&&path.endsWith('/receipt');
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
      if(holdStatus&&evaluation&&path.endsWith('/status')){
        response503(reply);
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
        checkServerIdentity:()=>undefined},response=>{
        if(receipt&&dropAck&&response.statusCode===200){
          dropAck=false;
          holdStatus=true;
          trace.push({event:'receipt_ack_dropped',at:Date.now()});
          response.resume();
          reply.destroy();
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
    failAck(){dropAck=true;},
    allowStatus(){holdStatus=false;},
    async stop(){server.closeAllConnections();await new Promise(resolve=>server.close(resolve));}};
}
