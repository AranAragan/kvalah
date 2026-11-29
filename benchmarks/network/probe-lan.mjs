import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import net from 'node:net';
import dgram from 'node:dgram';
import {randomUUID} from 'node:crypto';
import {DatabaseSync} from 'node:sqlite';
import {spawn} from 'node:child_process';
import {performance} from 'node:perf_hooks';
import {argv,computeStatus,nvidia,runLog,stats} from '../common.mjs';
import {buildProbe,parseAnnouncement,isPrivateAddress,DISCOVERY_PORT} from '../../lan.mjs';

function exec(binary,args,ms,encoding='utf-8'){
  return new Promise(resolve=>{
    const child=spawn(binary,args,{windowsHide:true,stdio:['ignore','pipe','pipe']});
    let bytes=Buffer.alloc(0);
    const collect=x=>{bytes=Buffer.concat([bytes,x]).subarray(-16000);};
    child.stdout.on('data',collect);child.stderr.on('data',collect);
    child.once('error',err=>resolve({code:null,text:'',error:err.code}));
    const timeout=setTimeout(()=>child.kill(),ms);
    child.once('close',code=>{clearTimeout(timeout);resolve({code,text:new TextDecoder(encoding).decode(bytes)});});
  });
}
const osA=os.networkInterfaces();
const links=Object.entries(osA).flatMap(([name,addrs])=>addrs.filter(a=>!a.internal&&a.family==='IPv4').map(a=>({name,ip:a.address,cidr:a.cidr})));
const log=runLog('lan-probes',{area:'network',classification:'MEASURED'});
log.add({metric:'host_inventory',hostname:os.hostname(),cpu:os.cpus()[0]?.model?.trim(),logical_cores:os.cpus().length,
  os_release:os.release(),ram_total_bytes:os.totalmem(),ram_free_bytes:os.freemem(),gpus:nvidia(),links,
  compute:computeStatus()});
if(process.platform==='win32'){
  const report=await exec('powershell.exe',['-NoProfile','-Command','[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); Get-NetAdapter | Select-Object Name,Status,LinkSpeed | ConvertTo-Json -Compress'],8000);
  try{log.add({metric:'interface_negotiated_rates',interfaces:JSON.parse(report.text)});}catch{}
}

const data=argv['app-data']||process.env.KVALAH_BENCH_APP_DATA||(process.platform==='win32'?path.join(process.env.APPDATA,'kvalah','data'):
  path.join(os.homedir(),'Library','Application Support','kvalah','data'));
const dbFile=path.join(data,'compute-v2','coordinator','db','coordinator.sqlite');
if(fs.existsSync(dbFile)){
  const db=new DatabaseSync(dbFile,{readOnly:true});
  try{
    db.exec('PRAGMA query_only=ON');
    for(const d of db.prepare("SELECT alias,capabilities,status,last_heartbeat FROM devices WHERE state='active'").all()){
      const cap=JSON.parse(d.capabilities||'{}'),worker=JSON.parse(d.status||'{}');
      log.add({metric:'compute_worker_heartbeat',alias:d.alias,heartbeat_age_ms:d.last_heartbeat?Date.now()-d.last_heartbeat:null,
        backend:cap.backend,device:cap.device_name,total_memory_bytes:cap.memory_total_bytes,unified_memory:cap.unified_memory,worker_state:worker.state});
    }
  }finally{db.close();}
}
const targets=new Set(String(argv.targets||'').split(',').filter(Boolean));
if(argv.broadcast){
  const dest=String(argv.broadcast),known=String(argv['local-ip']||'');
  if(!net.isIPv4(dest)||!isPrivateAddress(dest)||!links.some(l=>l.ip===known))throw Error('Choose a specific configured LAN interface and its broadcast address');
  const sock=dgram.createSocket('udp4'),id=randomUUID(),peers=new Map();
  try{
    sock.on('message',(b,rinfo)=>{
      const result=parseAnnouncement(b,rinfo,id);
      if(result?.type==='announce'&&!links.some(l=>l.ip===result.address))peers.set(result.id,result);
    });
    await new Promise((r,j)=>{sock.once('error',j);sock.bind(0,known,r);});
    sock.setBroadcast(true);
    for(let i=0;i<3;i++){
      await new Promise((r,j)=>sock.send(buildProbe(id),DISCOVERY_PORT,dest,e=>e?j(e):r()));
      await new Promise(r=>setTimeout(r,550));
    }
    log.add({metric:'kvalah_discovery',local_ip:known,broadcast:dest,count:peers.size});
    for(const p of peers.values()){
      log.add({metric:'kvalah_discovery_peer',name:p.name,ip:p.address,port:p.port,modes:p.modes,platform:p.platform,links:p.links,version:p.version});
      if(/rog|macbook|\bmac\b/i.test(p.name))targets.add(p.address);
    }
  }catch(e){log.add({classification:'NOT TESTED',metric:'kvalah_discovery',error:e.code||e.message});}
  finally{sock.close();}
}
function tcp(host,port){
  return new Promise(resolve=>{
    const t=performance.now(),sock=net.connect({host,port});
    function done(row){sock.destroy();resolve(row);}
    sock.once('connect',()=>done({tcp_ms:performance.now()-t,ok:true}));
    sock.once('error',e=>done({tcp_ms:null,ok:false,error:e.code}));
    sock.setTimeout(1800,()=>done({tcp_ms:null,ok:false,error:'timeout'}));
  });
}
for(const address of targets){
  if(!net.isIPv4(address)||!isPrivateAddress(address))throw Error('Targets must be private IPv4 addresses');
  const windows=process.platform==='win32';
  const p=await exec(windows?'ping.exe':'ping',windows?['-n','12','-w','700',address]:['-c','12',address],22000,windows?(argv['ping-encoding']||'ibm866'):'utf-8');
  const rtts=[],replies=p.text.split(/\r?\n/).filter(x=>/ttl[=\s]/i.test(x));
  for(const line of replies){
    const n=line.match(/(?:time|время)[=\s]*(<)?(\d+(?:[.,]\d+)?)\s*(?:ms|мс)/i);
    if(n&&!n[1])rtts.push(Number(n[2].replace(',','.')));
  }
  const reported=p.text.match(/(?:\((\d+(?:[.,]\d+)?)%\s*(?:loss|потерь)\)|(\d+(?:[.,]\d+)?)%\s+packet loss)/i);
  const loss=reported?Number((reported[1]||reported[2]).replace(',','.')):null;
  log.add({metric:'icmp_echo',host:address,attempts:12,replies:replies.length,icmp_no_reply_pct:loss,
    rtt_ms:stats(rtts),jitter_mean_abs_delta_ms:stats(rtts.slice(1).map((v,i)=>Math.abs(v-rtts[i]))).mean,raw:p.text.trim(),exit_code:p.code});
  for(const port of [47317,22])for(let i=1;i<=3;i++)log.add({metric:'tcp_connect',host:address,port,repeat:i,...await tcp(address,port)});
}
log.finish();
