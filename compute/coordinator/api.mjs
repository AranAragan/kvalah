// HTTPS /v2 API of the coordinator (spec §9.2). Every device request is signed with the device Ed25519 key
// (method, path, body digest, timestamp, nonce); there is no shared bearer token. Admin operations are not
// reachable over the network. Bounded bodies, header/request timeouts, a concurrency cap and per-device
// rate limits protect the process; errors never include stack traces.
import https from 'node:https';
import {randomBytes} from 'node:crypto';
import {ComputeError,errorBody,fail} from '../protocol/errors.mjs';
import {sha256} from '../protocol/hash.mjs';
import {requestPayload,verifyBytes} from '../protocol/sign.mjs';
import {MAX_UPDATE_BYTES} from './coordinator.mjs';
import {EVALUATION_FEATURE} from '../fusion/evaluation-protocol.mjs';
export const MAX_JSON=64*1024,SKEW_MS=120*1000;
export function createApi(coord,{cert,key,now=Date.now,maxConcurrent=32,ratePerSec=20,log=()=>{},renewLog=()=>{},connectionLog=()=>{},fusion=null,fusionWork=null,fusionEvaluation=null,profileBoundaryOther=null}){
  let inflight=0,payloads=0;const buckets=new Map();
  function rate(id){
    const t=now(),b=buckets.get(id)||{tokens:ratePerSec*2,at:t};
    b.tokens=Math.min(ratePerSec*2,b.tokens+(t-b.at)/1000*ratePerSec);b.at=t;
    if(b.tokens<1){buckets.set(id,b);const e=new ComputeError('RATE_LIMITED','slow down');e.retryAfter=1;throw e;}
    b.tokens-=1;buckets.set(id,b);
  }
  function readBody(req,limit){
    return new Promise((resolve,reject)=>{
      const declared=Number(req.headers['content-length']||0);
      if(req.headers['transfer-encoding'])return reject(new ComputeError('INVALID_SCHEMA','chunked bodies are not accepted; send Content-Length'));
      if(declared>limit)return reject(new ComputeError('TOO_LARGE','body exceeds '+limit+' bytes'));
      const chunks=[];let n=0;
      req.on('data',c=>{n+=c.length;if(n>limit){reject(new ComputeError('TOO_LARGE','body exceeds limit'));req.destroy();}else chunks.push(c);});
      req.on('end',()=>resolve(Buffer.concat(chunks)));req.on('error',reject);
      req.on('close',()=>{if(!req.complete)reject(new ComputeError('UNAVAILABLE','request body interrupted'));});
    });
  }
  function authenticate(req,route,body){
    const id=String(req.headers['x-kc-device']||''),ts=Number(req.headers['x-kc-ts']),n=String(req.headers['x-kc-nonce']||''),sig=String(req.headers['x-kc-sig']||'');
    if(!id||!sig)fail('UNAUTHORIZED','signed request required');
    if(!Number.isFinite(ts)||Math.abs(now()-ts)>SKEW_MS)fail('CLOCK_SKEW','request timestamp outside the allowed window; sync with /v2/health/live server_time');
    const d=coord.authDevice(id,{allowPending:true});
    if(!verifyBytes(d.public_key,requestPayload({method:req.method,path:route,bodySha:sha256(body),ts,nonce:n,deviceId:id}),sig))fail('BAD_SIGNATURE','request signature invalid');
    coord.useNonce(n,id,SKEW_MS*2+1000);
    rate(id);
    return id;
  }
  const json=(res,code,obj,headers={})=>{const b=Buffer.from(JSON.stringify(obj));res.writeHead(code,{'content-type':'application/json','content-length':b.length,'cache-control':'no-store',...headers});res.end(b);};
  async function handle(req,res){
    const renewal=req.method==='POST'&&/^\/v2\/fusion\/(work|evaluation)\/([\da-f-]{36})\/renew(?:\?|$)/.exec(req.url);
    const connection=req.method==='POST'&&/^\/v2\/devices\/(session|heartbeat)$/.exec(req.url);
    const requestId=renewal&&String(req.headers['x-kc-request-id']??'');
    const cid=requestId&&/^[\da-f-]{36}$/.test(requestId)?requestId:randomBytes(6).toString('hex');
    const started=performance.now();
    let device=null;
    const outcome=(status,code,stage)=>{
      if(renewal)renewLog({assignment_id:renewal[2],kind:renewal[1],device_id:device,correlation_id:cid,at:now(),
        status,code,stage,duration_ms:Math.round(performance.now()-started),source:'coordinator'});
      if(connection&&(status!==200||connection[1]==='session'))connectionLog({operation:connection[1],device_id:device,
        correlation_id:cid,at:now(),status,code,stage,duration_ms:Math.round(performance.now()-started)});
    };
    if(inflight>=maxConcurrent){outcome(503,'UNAVAILABLE','limit');return json(res,503,errorBody(new ComputeError('UNAVAILABLE','busy'),cid),{'retry-after':'2'});}
    let reservedPayload=false;
    inflight++;
    try{
      const url=new URL(req.url,'https://coordinator'),route=url.pathname+url.search,p=url.pathname;
      if(!p.startsWith('/v2/'))fail('NOT_FOUND','not found');
      if(req.method==='GET'&&p==='/v2/health/live')return json(res,200,{ok:true,server_time:now(),protocol_version:'2.0',features:['chunked-update-v1',
        ...(fusionWork?['fusion-work-v2']:[]),...(fusionWork?.calibration?['fusion-unified-memory-v1']:[]),
        ...(fusionEvaluation?[EVALUATION_FEATURE]:[])]});
      if(req.method==='GET'&&p==='/v2/health/ready')return json(res,200,{ready:true});
      const isContent=req.method==='PUT'&&/^\/v2\/updates\/[\w-]+\/content$/.test(p);
      const part=req.method==='PUT'&&p.match(/^\/v2\/updates\/([\w-]+)\/parts\/(\d+)$/);
      const fusionPart=fusionWork&&req.method==='PUT'&&p.match(/^\/v2\/fusion\/work\/([\w-]{36})\/upload\/parts\/(\d+)$/);
      const fusionBegin=fusionWork&&req.method==='POST'&&/^\/v2\/fusion\/work\/[\w-]{36}\/upload\/begin$/.test(p);
      if(isContent||part||fusionPart){
        if(payloads>=Math.max(1,Math.floor(maxConcurrent/2)))return json(res,503,errorBody(new ComputeError('UNAVAILABLE','payload queue busy'),cid),{'retry-after':'2'});
        payloads++;
        reservedPayload=true;
      }
      const body=await readBody(req,(part||fusionPart)?4*1024*1024:isContent?MAX_UPDATE_BYTES:fusionBegin?256*1024:MAX_JSON);
      const parse=()=>{if(!body.length)return {};try{const v=JSON.parse(body.toString('utf8'));if(!v||typeof v!=='object'||Array.isArray(v))throw 0;return v;}catch{fail('INVALID_SCHEMA','body must be a JSON object');}};
      if(req.method==='POST'&&p==='/v2/pair/start')return json(res,200,coord.pairStart());
      if(req.method==='POST'&&p==='/v2/pair/complete')return json(res,200,coord.pairComplete(parse()));
      const dev=authenticate(req,route,body);device=dev;
      if(req.method==='POST'&&p==='/v2/devices/profile-boundary'){
        if(!profileBoundaryOther&&(fusion||fusionWork||fusionEvaluation))fail('UNAVAILABLE','authority has an unresolved work domain');
        return json(res,200,coord.profileBoundary(dev,parse(),profileBoundaryOther?.(dev)??[]));
      }
      let m;
      if(fusionEvaluation&&p.startsWith('/v2/fusion/evaluation/')){
        if(req.method==='POST'&&p==='/v2/fusion/evaluation/claim')return json(res,200,fusionEvaluation.claim(dev,parse()));
        if(req.method==='POST'&&(m=p.match(/^\/v2\/fusion\/evaluation\/([\w-]{36})\/(renew|release|receipt)$/))){
          const result=fusionEvaluation[m[2]](dev,m[1],parse());
          if(m[2]==='renew'){outcome(200,null,'response');result.correlation_id=cid;}
          return json(res,200,result);
        }
        if(req.method==='GET'&&(m=p.match(/^\/v2\/fusion\/evaluation\/([\w-]{36})\/status$/)))
          return json(res,200,fusionEvaluation.status(dev,m[1],url.searchParams.get('session_id')));
        if(req.method==='GET'&&(m=p.match(/^\/v2\/fusion\/evaluation\/([\w-]{36})\/parts\/([0-9a-f]{64})$/))){
          const bytes=fusionEvaluation.part(dev,m[1],m[2],url.searchParams.get('session_id'));
          res.writeHead(200,{'content-type':'application/octet-stream','content-length':bytes.length,'cache-control':'no-store'});
          return res.end(bytes);
        }
        fail('NOT_FOUND','evaluation route not found');
      }
      if(fusionWork&&p.startsWith('/v2/fusion/work/')){
        const device=coord.authDevice(dev);
        if(fusionWork.calibration&&req.method==='POST'&&p==='/v2/fusion/work/calibration'){
          const input=parse();
          if(!device.session_id)fail('SESSION_REQUIRED','start a session before sending a calibration');
          if(device.session_id!==input.session_id)fail('SESSION_SUPERSEDED','calibration requires the current Worker session');
          return json(res,200,fusionWork.calibration(dev,input.record,input.envelope));
        }
        if(req.method==='POST'&&p==='/v2/fusion/work/claim')return json(res,200,fusionWork.claim(dev,parse()));
        if(req.method==='GET'&&(m=p.match(/^\/v2\/fusion\/work\/([\w-]{36})\/status$/)))return json(res,200,fusionWork.status(dev,m[1]));
        if(req.method==='POST'&&(m=p.match(/^\/v2\/fusion\/work\/([\w-]{36})\/renew$/))){
          const result=fusionWork.renew(dev,m[1],parse());
          outcome(200,null,'response');return json(res,200,{...result,correlation_id:cid});
        }
        if(req.method==='POST'&&(m=p.match(/^\/v2\/fusion\/work\/([\w-]{36})\/release$/)))return json(res,200,fusionWork.release(dev,m[1],parse()));
        if(req.method==='GET'&&(m=p.match(/^\/v2\/fusion\/work\/([\w-]{36})\/parts\/([0-9a-f]{64})$/))){
          const bytes=fusionWork.chunk(dev,m[1],m[2]);
          res.writeHead(200,{'content-type':'application/octet-stream','content-length':bytes.length,'cache-control':'no-store'});
          return res.end(bytes);
        }
        if(fusionPart)return json(res,200,fusionWork.put(dev,fusionPart[1],Number(fusionPart[2]),url.searchParams.get('sha256'),body));
        if(req.method==='POST'&&(m=p.match(/^\/v2\/fusion\/work\/([\w-]{36})\/upload\/(begin|complete)$/)))
          return json(res,200,await fusionWork[m[2]](dev,m[1],parse()));
      }
      if(fusion&&req.method==='GET'&&p==='/v2/fusion/assignment'){
        coord.authDevice(dev);
        return json(res,200,fusion.manifest(dev));
      }
      if(fusion&&req.method==='GET'&&(m=p.match(/^\/v2\/fusion\/parts\/([0-9a-f]{8}(?:-[0-9a-f]+){4})\/([0-9a-f]{64})$/))){
        coord.authDevice(dev);
        const bytes=fusion.chunk(dev,m[1],m[2]);
        res.writeHead(200,{'content-type':'application/octet-stream','content-length':bytes.length,'cache-control':'no-store'});
        return res.end(bytes);
      }
      if(fusion&&req.method==='PUT'&&(m=p.match(/^\/v2\/fusion\/results\/([0-9a-f]{8}(?:-[0-9a-f]+){4})$/))){
        coord.authDevice(dev);
        return json(res,200,fusion.result(dev,m[1],url.searchParams.get('sha256'),Number(url.searchParams.get('tokens')),body));
      }
      if(req.method==='POST'&&p==='/v2/devices/session'){
        const result=coord.startSession(dev);
        outcome(200,null,'response');return json(res,200,result);
      }
      if(req.method==='GET'&&p==='/v2/devices/state')return json(res,200,{state:coord.authDevice(dev,{allowPending:true}).state});
      if(req.method==='POST'&&p==='/v2/devices/heartbeat')return json(res,200,coord.heartbeat(dev,parse(),Number(req.headers['x-kc-ts'])));
      if(req.method==='POST'&&p==='/v2/tasks/claim'){
        if(fusionEvaluation?.active(dev))return json(res,200,{task:null,reason:'evaluation_in_progress',retry_after_s:5});
        const r=coord.claim(dev,parse());return r.task?json(res,200,r):json(res,200,r,{'retry-after':String(r.retry_after_s||5)});
      }
      if(req.method==='POST'&&(m=p.match(/^\/v2\/tasks\/([\w-]+)\/(renew|progress|abandon)$/)))return json(res,200,coord[m[2]](dev,m[1],parse()));
      if(req.method==='GET'&&(m=p.match(/^\/v2\/artifacts\/([0-9a-f]{64})$/))){const b=coord.artifactFor(dev,m[1]);res.writeHead(200,{'content-type':'application/octet-stream','content-length':b.length,'x-kc-sha256':m[1]});return res.end(b);}
      if(req.method==='POST'&&p==='/v2/updates')return json(res,200,coord.declareUpdate(dev,parse()));
      if(req.method==='POST'&&(m=p.match(/^\/v2\/updates\/([\w-]+)\/transfer\/(begin|complete)$/)))return json(res,200,coord.transfer[m[2]](dev,m[1],parse()));
      if(part)return json(res,200,coord.transfer.put(dev,part[1],Number(part[2]),url.searchParams.get('sha256'),body,url.searchParams.get('session_id')));
      if(isContent){m=p.match(/^\/v2\/updates\/([\w-]+)\/content$/);return json(res,200,coord.putContent(dev,m[1],body,url.searchParams.get('session_id')));}
      if(req.method==='POST'&&(m=p.match(/^\/v2\/updates\/([\w-]+)\/commit$/)))return json(res,200,coord.commitUpdate(dev,m[1],parse()));
      if(req.method==='GET'&&(m=p.match(/^\/v2\/updates\/([\w-]+)\/status$/)))return json(res,200,coord.updateStatus(dev,m[1]));
      fail('NOT_FOUND','not found');
    }catch(e){
      const err=e instanceof ComputeError?e:new ComputeError('INTERNAL','internal error');
      outcome(err.status,err.code,err.code==='RATE_LIMITED'?'limit':device?'response':'request');
      if(!(e instanceof ComputeError))log('internal error '+cid+': '+(e?.stack||e));
      if(!res.headersSent)json(res,err.status===204?200:err.status,errorBody(err,cid),err.retryAfter?{'retry-after':String(err.retryAfter)}:{});else res.destroy();
    }finally{inflight--;if(reservedPayload)payloads--;}
  }
  const server=https.createServer({cert,key,minVersion:'TLSv1.2'},handle);
  server.on('tlsClientError',error=>connectionLog({operation:'tls',at:now(),status:null,device_id:null,
    code:typeof error.code==='string'&&/^[A-Z0-9_]{1,80}$/.test(error.code)?error.code:'TLS_ERROR'}));
  server.headersTimeout=10000;server.requestTimeout=60000;server.keepAliveTimeout=5000;server.maxHeadersCount=40;
  server.setTimeout(65000);
  return server;
}
