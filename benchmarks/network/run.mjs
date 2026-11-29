import http from 'node:http';
import net from 'node:net';
import tls from 'node:tls';
import {timingSafeEqual} from 'node:crypto';
import {performance} from 'node:perf_hooks';
import {argv,list,runLog,stats} from '../common.mjs';
import {makeCertificate} from '../../compute/coordinator/tls.mjs';
import {isPrivateAddress} from '../../lan.mjs';

const maxBytes=64*2**20, maxTime=15000;
const secret=process.env.KVALAH_BENCH_TOKEN;
const bind=String(argv.bind||'127.0.0.1');
const local=bind==='127.0.0.1';
const authorized=header=>{
  if(local&&!secret)return true;
  const a=Buffer.from(header||''),b=Buffer.from('Bearer '+secret);
  return a.length===b.length&&timingSafeEqual(a,b);
};
const payload=Buffer.alloc(64*1024,0x53);
function echo(req,res){
  if(!authorized(req.headers.authorization)){res.writeHead(401).end();return;}
  if(req.method==='GET'&&req.url==='/ping'){res.end('pong');return;}
  if(req.method==='POST'&&req.url==='/upload'){
    let bytes=0;
    req.on('data',x=>{bytes+=x.length;if(bytes>maxBytes)req.destroy();});
    req.on('end',()=>res.end(String(bytes)));
    return;
  }
  const N=Number(req.url?.match(/^\/download\/(\d+)$/)?.[1]);
  if(req.method!=='GET'||!Number.isInteger(N)||N<1||N>maxBytes){res.writeHead(400).end();return;}
  res.setHeader('Content-Length',N);
  let sent=0;
  function send(){
    while(sent<N&&!res.destroyed){
      const chunk=payload.subarray(0,Math.min(payload.length,N-sent));
      sent+=chunk.length;
      if(!res.write(chunk)){res.once('drain',send);return;}
    }
    res.end();
  }
  send();
}
async function listen(server,host,port){
  server.requestTimeout=maxTime;
  await new Promise((r,j)=>{server.once('error',j);server.listen(port,host,r);});
  return server.address().port;
}
const close=server=>new Promise(r=>{server.close(r);server.closeAllConnections?.();});
function connect(host,port,certificate){
  return new Promise((resolve,reject)=>{
    const created=performance.now(),socket=certificate?tls.connect({host,port,ca:certificate,servername:'localhost'}):net.connect({host,port});
    let tcp;
    socket.setTimeout(2500,()=>socket.destroy(Error('TCP timeout')));
    socket.once('error',reject);
    socket.once('connect',()=>{
      tcp=performance.now()-created;
      if(!certificate){socket.destroy();resolve({tcp_connect_ms:tcp});}
    });
    if(certificate)socket.once('secureConnect',()=>{
      const elapsed=performance.now()-created;
      socket.destroy();resolve({tcp_connect_ms:tcp,tls_handshake_ms:elapsed-tcp,total_ms:elapsed});
    });
  });
}
function probe(url,method,bytes,agent){
  return new Promise((resolve,reject)=>{
    const t=performance.now();
    const req=http.request(url,{method,agent,headers:{...(secret?{Authorization:'Bearer '+secret}:{}),...(bytes?{'Content-Length':bytes.length}:{})}},
      res=>{
        const first=performance.now()-t;
        let count=0,reply='';
        res.on('error',reject);
        res.on('data',x=>{count+=x.length;if(method==='POST')reply+=x.toString();});
        res.on('end',()=>{
          if(res.statusCode!==200||bytes&&Number(reply)!==bytes.length){reject(Error('Echo HTTP '+res.statusCode+' or size mismatch'));return;}
          resolve({bytes:bytes?.length??count,elapsed_ms:performance.now()-t,headers_ms:first,reused_socket:req.reusedSocket});
        });
      });
    const deadline=setTimeout(()=>req.destroy(Error('HTTP timeout')),maxTime);
    req.once('close',()=>clearTimeout(deadline));
    req.on('error',reject);
    req.end(bytes);
  });
}

if(argv.serve&&(!isPrivateAddress(bind)||!local&&(!secret||secret.length<16)))throw Error('Non-loopback bench requires a private address and KVALAH_BENCH_TOKEN of at least 16 characters');
let standalone;
if(argv.serve){
  const srv=http.createServer(echo);
  const port=await listen(srv,bind,Number(argv.port||47419));
  console.log('Benchmark echo on '+bind+':'+port);
}else{
  const agent=new http.Agent({keepAlive:true,maxSockets:1});
  const log=runLog('network-loopback',{area:'network'});
  try{
    let endpoint;
    if(argv.target)endpoint=new URL(String(argv.target));
    else{
      if(!local)throw Error('Local self-test binds only to loopback');
      standalone=http.createServer(echo);
      endpoint=new URL('http://127.0.0.1:'+await listen(standalone,bind,0));
    }
    if(endpoint.protocol!=='http:'||!isPrivateAddress(endpoint.hostname)||endpoint.username||endpoint.password)
      throw Error('Expected a private IPv4 HTTP benchmark endpoint');
    if(endpoint.hostname!=='127.0.0.1'&&!secret)throw Error('Provide the token for the lab echo server');
    const conditions={classification:'MEASURED',link:argv.link|| (standalone?'loopback':'unspecified'),host:endpoint.hostname};
    const warm=[],failures=[];
    for(let i=0;i<24;i++){
      try{
        const tcp=await connect(endpoint.hostname,Number(endpoint.port||80));
        const app=await probe(new URL('/ping',endpoint),'GET',null,agent);
        if(app.reused_socket)warm.push(app.elapsed_ms);
        log.add({...conditions,metric:'echo',repeat:i+1,...tcp,...app,ok:true});
      }catch(error){failures.push(1);log.add({...conditions,metric:'echo',repeat:i+1,ok:false,error:error.code||error.message});if(failures.length===3&&!warm.length)break;}
    }
    const jitter=warm.slice(1).map((x,i)=>Math.abs(x-warm[i]));
    log.add({...conditions,metric:'echo_summary',http_failures:failures.length,app_rtt_ms:stats(warm),mean_abs_rtt_delta_ms:stats(jitter).mean,
      packet_loss_pct:null,tcp_retransmissions:null});
    if(warm.length){
      for(const size of list(argv.mib,[1,4,16])){
        if(!Number.isInteger(size)||size<1||size>64)throw Error('Transfer size must be 1–64 MiB');
        const data=Buffer.alloc(size*2**20,0x53);
        for(let repetition=1;repetition<=3;repetition++){
          for(const direction of ['download','upload']){
            const reading=direction==='download';
            const p=await probe(new URL(reading?'/download/'+data.length:'/upload',endpoint),reading?'GET':'POST',reading?null:data,agent);
            if(p.bytes!==data.length)throw Error('Downloaded size did not match');
            log.add({...conditions,metric:direction,repeat:repetition,...p,mbps:p.bytes*8/(p.elapsed_ms*1000)});
          }
        }
      }
    }
    if(standalone){
      const cert=makeCertificate(),tlsServer=tls.createServer({cert:cert.cert,key:cert.key},s=>s.end());
      const port=await listen(tlsServer,bind,0);
      try{for(let i=0;i<15;i++)log.add({...conditions,metric:'fresh_tls',repeat:i+1,...await connect(bind,port,cert.cert)});}
      finally{await close(tlsServer);}
    }
  }finally{agent.destroy();if(standalone)await close(standalone);log.finish();}
}
