import fs from 'node:fs/promises';
import path from 'node:path';
import {DatabaseSync} from 'node:sqlite';

const categories=['models','datasets','checkpoints','adapters','cas','cache','outbox','temporary','inflight','runtime','app','shared'];
const indexCategories=new Set(['datasets','checkpoints','adapters','cas']);
const maxExact=BigInt(Number.MAX_SAFE_INTEGER);
const digestPattern=/^[a-f0-9]{64}$/;
const exact=bytes=>typeof bytes==='bigint'&&bytes>=0n&&bytes<=maxExact?Number(bytes):null;
const within=(root,target)=>{const rel=path.relative(root,target);return rel!==''&&rel!=='..'&&!rel.startsWith('..'+path.sep)&&!path.isAbsolute(rel);};

async function artifactIndex(root){
  const hashes=new Map();
  let complete=true;
  const mark=(hash,category)=>{
    if(typeof hash==='string'&&digestPattern.test(hash))hashes.set(hash,category);
  };
  for(const operator of ['coordinator','fusion']){
    const name=operator==='coordinator'?'coordinator/db/coordinator.sqlite':'fusion/fusion.sqlite';
    const file=path.join(root,'compute-v2',name);
    let db;
    try{
      const target=await fs.realpath(file);
      if(!within(root,target)||path.relative(file,target)!==''){complete=false;continue;}
      db=new DatabaseSync(target,{readOnly:true});
      const checkpoints=db.prepare('SELECT DISTINCT hash FROM checkpoints LIMIT 16001').all();
      if(checkpoints.length>16000)complete=false;
      for(const row of checkpoints)mark(row.hash,operator==='fusion'?'checkpoints':'adapters');
      if(operator==='coordinator'){
        const datasets=db.prepare('SELECT manifest_hash,CASE WHEN length(manifest)<=4194304 THEN manifest ELSE NULL END AS manifest FROM datasets LIMIT 2001').iterate();
        let rows=0;
        for(const row of datasets){
          if(++rows>2000){complete=false;break;}
          mark(row.manifest_hash,'datasets');
          if(!row.manifest){complete=false;continue;}
          for(const split of Object.values(JSON.parse(row.manifest).shards??{}))for(const shard of split)mark(shard.sha256,'datasets');
        }
      }
    }catch(e){if(e.code!=='ENOENT')complete=false;}
    finally{db?.close();}
  }
  return {hashes,complete};
}

function categoryFor(relative,hashes){
  const [scope,section,place]=relative.split(path.sep);
  if(scope!=='compute-v2')return 'app';
  if(section==='models')return 'models';
  if(section==='wheels'||section==='runtimes')return 'runtime';
  if(section==='coordinator'&&place==='work'||section==='worker'&&place==='tasks'||section?.startsWith('export-'))return 'temporary';
  if(section==='coordinator'&&['uploads','transfers'].includes(place)||section==='fusion'&&place==='uploads')return 'inflight';
  if(section==='worker'&&place==='outbox')return 'outbox';
  if(section==='worker'&&['cache-v1','fusion-cache'].includes(place))return 'cache';
  if(section==='coordinator'&&place==='cas'||section==='fusion'&&['weights','artifacts'].includes(place)){
    return hashes.get(path.basename(relative))??'cas';
  }
  return 'app';
}

async function measureVolume(root){
  try{
    const {blocks,bsize,bfree,bavail}=await fs.statfs(root,{bigint:true});
    const total=exact(blocks*bsize),free=exact(bfree*bsize),available=exact(bavail*bsize);
    if(total>0&&free!=null&&free<=total&&available!=null&&available<=free)
      return {total_bytes:total,free_bytes:free,available_bytes:available,used_bytes:total-free};
  }catch{}
  return null;
}

export async function scanStorage(dataDir,{maxEntries=18000,maxMs=3500,now=Date.now,summarize}={}){
  const root=await fs.realpath(dataDir);
  const disk=await fs.stat(root,{bigint:true}),volume=await measureVolume(root);
  const index=await artifactIndex(root);
  const counts=new Map(categories.map(id=>[id,{id,files:0,logical:0n,physical:0n,unknown:false}]));
  const files=new Map(),dirs=[root];
  const entries=[];
  let visited=0,skipped=0,complete=true;
  const deadline=performance.now()+maxMs;
  scan:while(dirs.length){
    const dir=dirs.pop();
    try{
      if(path.relative(dir,await fs.realpath(dir))!==''){skipped++;continue;}
      for await(const entry of await fs.opendir(dir)){
        if(++visited>maxEntries||performance.now()>=deadline){complete=false;break scan;}
        const file=path.join(dir,entry.name);
        const stat=await fs.lstat(file,{bigint:true});
        if(stat.isSymbolicLink()||stat.dev!==disk.dev){skipped++;continue;}
        if(stat.isDirectory()){dirs.push(file);continue;}
        if(!stat.isFile())continue;
        const relative=path.relative(root,file);
        if(summarize){
          const [scope,section='',place='']=relative.split(path.sep);
          const known=stat.blocks!=null&&stat.blocks>=0n&&(stat.ino!==0n||stat.nlink<=1n);
          entries.push({compute:scope==='compute-v2',section:section.slice(0,256),place:place.slice(0,256),indexed:index.hashes.get(entry.name)??null,
            size:String(stat.size),allocation:known?String(stat.blocks*512n):null,link:known&&stat.nlink!==1n?stat.dev+':'+stat.ino:null});
          continue;
        }
        const group=counts.get(categoryFor(relative,index.hashes));
        group.files++;group.logical+=stat.size;
        if(stat.blocks==null||stat.blocks<0n||stat.ino===0n&&stat.nlink>1n){group.unknown=true;continue;}
        const bytes=stat.blocks*512n;
        if(stat.nlink===1n){group.physical+=bytes;continue;}
        const key=stat.dev+':'+stat.ino,known=files.get(key);
        if(!known){group.physical+=bytes;files.set(key,{bytes,group});continue;}
        if(known.group!==group&&known.group.id!=='shared'){
          const shared=counts.get('shared');
          known.group.physical-=known.bytes;
          shared.physical+=known.bytes;shared.files++;
          known.group=shared;
        }
      }
    }catch{complete=false;}
  }
  const metadata={schema:1,scope:'managed_app_data_on_local_volume',source:'filesystem',measured_at:now(),complete,skipped_links_or_mounts:skipped,
    classifications_complete:index.complete,volume};
  if(summarize)return {...metadata,...await summarize({entries,complete,index_complete:index.complete,used:volume?.used_bytes??null})};
  const usage=[...counts.values()];
  const groups=usage.map(c=>{
    const known=complete&&(index.complete||!indexCategories.has(c.id));
    return {id:c.id,files:known?c.files:null,logical_bytes:known?exact(c.logical):null,
      allocated_bytes:known&&!c.unknown?exact(c.physical):null};
  });
  const physical=complete&&usage.every(c=>!c.unknown)?exact(usage.reduce((sum,c)=>sum+c.physical,0n)):null;
  return {...metadata,groups,app_allocated_bytes:physical,
    unclassified_used_bytes:physical!=null&&volume?.used_bytes>=physical?volume.used_bytes-physical:null};
}

export function createStorageInventory(root,{ttl=10000,summarize}={}){
  let recent,pending;
  return async()=>{
    if(recent&&Date.now()-recent.measured_at<ttl)return recent;
    pending??=scanStorage(root,{summarize}).then(result=>recent=result).finally(()=>{pending=null;});
    return pending;
  };
}
