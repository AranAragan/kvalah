import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import {randomUUID,createHash} from 'node:crypto';
import {spawnSync} from 'node:child_process';
import {fileURLToPath} from 'node:url';
import {DatabaseSync} from 'node:sqlite';

export const root=fileURLToPath(new URL('../',import.meta.url));
export const commit=spawnSync('git',['rev-parse','HEAD'],{cwd:root,encoding:'utf8',windowsHide:true}).stdout?.trim()||null;
export const version=JSON.parse(fs.readFileSync(new URL('../package.json',import.meta.url))).version;
export const hash=x=>createHash('sha256').update(x).digest('hex');
export const utc=()=>new Date().toISOString();
export const argv=Object.fromEntries(process.argv.slice(2).flatMap((item,i,a)=>
  item.startsWith('--')?[[item.slice(2),!a[i+1]||a[i+1].startsWith('--')?true:a[i+1]]]:[]));
export function list(value,fallback){return value==null?fallback:String(value).split(',').map(x=>Number(x));}
export const stats=values=>{
  const v=values.filter(Number.isFinite).sort((a,b)=>a-b);
  if(!v.length)return {n:0,mean:null,median:null,p95:null,min:null,max:null,range:null};
  const m=Math.floor(v.length/2);
  return {n:v.length,mean:v.reduce((a,b)=>a+b,0)/v.length,median:v.length%2?v[m]:(v[m-1]+v[m])/2,
    p95:v[Math.max(0,Math.ceil(v.length*0.95)-1)],min:v[0],max:v.at(-1),range:v.at(-1)-v[0]};
};

const csv=v=>v==null?'':typeof v==='number'||typeof v==='boolean'?String(v):
  '"'+(typeof v==='string'?v:JSON.stringify(v)).replaceAll('"','""')+'"';
export function writeCsv(file,rows){
  const fields=[...new Set(rows.flatMap(Object.keys))];
  fs.writeFileSync(file,fields.map(csv).join(',')+'\n'+rows.map(r=>fields.map(k=>csv(r[k])).join(',')).join('\n')+'\n');
}
export function runLog(name,meta={}){
  const basename=argv.out?path.resolve(String(argv.out)):path.join(root,'benchmarks','results',name);
  fs.mkdirSync(path.dirname(basename),{recursive:true});
  const rows=[],file=basename+'.jsonl',id=randomUUID();
  fs.writeFileSync(file,'',{flag:'wx'});
  return {file,rows,add(event){
    const row={run_id:id,at:utc(),commit,app_version:version,platform:process.platform,arch:process.arch,node:process.version,...meta,...event};
    const serialized=JSON.stringify(row);
    fs.appendFileSync(file,serialized+'\n');
    rows.push(JSON.parse(serialized));
  },finish(){writeCsv(basename+'.csv',rows);console.log(path.relative(root,file)+' ('+rows.length+' rows)');}};
}

const defaultData=()=>{
  if(process.platform==='win32')return path.join(process.env.APPDATA||os.homedir(),'kvalah','data');
  if(process.platform==='darwin')return path.join(os.homedir(),'Library','Application Support','kvalah','data');
  return path.join(process.env.XDG_CONFIG_HOME||path.join(os.homedir(),'.config'),'kvalah','data');
};
export function computeStatus(data=process.env.KVALAH_BENCH_APP_DATA||defaultData()){
  const stateFile=path.join(data,'compute-v2','state.json'),database=path.join(data,'compute-v2','coordinator','db','coordinator.sqlite');
  let state={};if(fs.existsSync(stateFile))state=JSON.parse(fs.readFileSync(stateFile,'utf8'));
  if(!fs.existsSync(database))return {coordinator:false,participation:state.participation??null,experiments:[],active_leases:null};
  const db=new DatabaseSync(database,{readOnly:true});
  try{
    db.exec('PRAGMA query_only=ON');
    const experiments=db.prepare('SELECT state, count(*) AS n FROM experiments GROUP BY state ORDER BY state').all();
    const active_leases=db.prepare("SELECT count(*) AS n FROM tasks WHERE state='leased' AND lease_expires_at>?").get(Date.now()).n;
    return {coordinator:true,participation:state.participation??null,experiments,active_leases};
  }finally{db.close();}
}
export function ensureCapacity(){
  const status=computeStatus();
  if(status.experiments.some(x=>x.state==='RUNNING')||status.active_leases)throw Error('Compute has an active experiment or lease');
  if(status.participation&&!status.coordinator&&!argv['worker-idle'])throw Error('Check the attached Compute coordinator before benchmarking this participant');
  if(os.freemem()<4*2**30)throw Error('Available RAM fell below 4 GiB');
  return status;
}
export function nvidia(){
  try{
    const r=spawnSync('nvidia-smi',['--query-gpu=name,driver_version,memory.total,memory.used,utilization.gpu','--format=csv,noheader,nounits'],
      {encoding:'utf8',windowsHide:true,timeout:2000});
    if(r.status!==0)return null;
    return r.stdout.trim().split(/\r?\n/).map(line=>{
      const [gpu,driver,total,used,util]=line.split(',').map(x=>x.trim());
      return {gpu,driver,vram_total_mib:Number(total),vram_used_mib:Number(used),gpu_util_pct:Number(util)};
    });
  }catch{return null;}
}
