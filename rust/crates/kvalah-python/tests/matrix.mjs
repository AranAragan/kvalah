import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, cpSync, rmSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { startSidecar } from '../../../../compute/worker/sidecar.mjs';
import { checkedRuntimeProbe } from '../../../../compute/fusion/runtime-evidence.mjs';

const self=fileURLToPath(import.meta.url);
const root=fileURLToPath(new URL('../../../../',import.meta.url));
const fixtures=path.join(root,'rust/apps/kvalah-daemon/fixtures');
const realPackage=path.join(root,'compute/python');

async function nodeSample(python,pkg,scratch,kind,count){
  let sc;
  const extraEnv={KVALAH_COMPUTE_TEST:'1',CUDA_VISIBLE_DEVICES:'',PYTHONPATH:pkg};
  if(kind==='mock')extraEnv.PYTHONSAFEPATH='1';
  const start=performance.now();
  sc=startSidecar({python,threads:1,extraEnv,onEvent:m=>{
    if(m.type==='permit_request' && m.step===0)sc.send({cmd:'permit',id:m.id});
  }});
  const spawn_ms=performance.now()-start;
  try {
    const probe=await sc.call('probe',{backend:'mock'}).promise;
    const ready_ms=performance.now()-start;
    let evidence=null, tokenized=null;
    if(kind==='real'){
      evidence=checkedRuntimeProbe(probe,{python,backend:'mock',appVersion:'rust02-fixture'});
      assert(evidence);
      const out=path.join(scratch,'node-output.json');
      await sc.call('tokenize',{model_dir:scratch,rows_path:path.join(scratch,'rows.json'),out_path:out,max_length:64}).promise;
      tokenized=JSON.parse(readFileSync(out));
      delete probe.executable; delete probe.prefix;
    }
    for(let i=0;i<10;i++) await sc.call('release_model').promise;
    const cpu=process.cpuUsage(), begin=performance.now(), release_ms=[];
    for(let i=0;i<count;i++){
      const at=performance.now();
      const result=await sc.call('release_model').promise;
      release_ms.push(performance.now()-at);
      assert.deepEqual(result,{resident:false});
    }
    const elapsed_s=(performance.now()-begin)/1000, used=process.cpuUsage(cpu);
    const parent_peak_rss_bytes=process.resourceUsage().maxRSS*1024;
    const end=performance.now(); await sc.stop(2000);
    return {spawn_ms,ready_ms,shutdown_ms:performance.now()-end,elapsed_s,
      parent_cpu_us:used.user+used.system,parent_peak_rss_bytes,release_ms,evidence,probe,tokenized};
  } finally {await sc.stop(500);}
}

const mock=String.raw`
import json,sys
for line in sys.stdin:
    m=json.loads(line)
    if m["cmd"]=="shutdown": break
    if m["cmd"]=="probe": data={"backend":"mock-fixture","unicode":"Привет, 世界"}
    elif m["cmd"]=="release_model": data={"resident":False}
    else: raise ValueError("unexpected command")
    print(json.dumps({"type":"result","id":m["id"],"data":data},ensure_ascii=False),flush=True)
`;
function invoke(exe,args,stdin){
  const child=spawnSync(exe,args,{input:stdin,encoding:'utf8',timeout:160_000,maxBuffer:8<<20,windowsHide:true});
  if(child.error)throw child.error;
  if(child.status!==0)throw Error('test process exited '+child.status+' '+(child.stderr||'').slice(-1000));
  return JSON.parse(child.stdout);
}
function percentile(a,q){return a.slice().sort((x,y)=>x-y)[Math.ceil(q*a.length)-1];}
function summarize(records){
  const observed=records.flatMap(r=>r.release_ms);
  return {processes:records.length,observations:observed.length,p50_ms:percentile(observed,.50),p95_ms:percentile(observed,.95),p99_ms:percentile(observed,.99),
    median_ops_s:percentile(records.map(r=>r.release_ms.length/r.elapsed_s),.50)};
}
function identityMatrix(bin,python){
  const example={backend_ok:true,fusion_protocol:1,executable:python,prefix:path.dirname(python),package_sha256:'1'.repeat(64),precision:'fp32',platform:process.platform,sidecar:'0.4.0',python:'3.12'};
  const cases=[['normal',{}],['package-bytes',{package_sha256:'2'.repeat(64)}],['interpreter',{executable:python+'x'}],['backend-unavailable',{backend_ok:false}],
    ['unknown-sidecar',{sidecar:'0.3'}],['unicode-prefix',{prefix:path.join(path.dirname(python),'Путь')}],['package-version',{transformers:'5.2'}],['unknown-mlx',{mlx:'?'}],
    ['trailing-separator',{prefix:path.dirname(python)+path.sep}],['fold-or-keep-case',{executable:python.toUpperCase()}]];
  return cases.map(([name,change])=>{
    const probe={...example,...change};
    const node=checkedRuntimeProbe(probe,{python,backend:'mock',appVersion:'rust02-fixture'});
    const rust=invoke(bin,['identity',python,'mock','rust02-fixture'],JSON.stringify({probe}));
    assert.deepEqual(rust,node,name);
    return {name,equal:true,accepted:rust!==null,fingerprint:rust?.fingerprint??null};
  });
}

async function main(){
  if(process.argv[2]==='--node-sample'){
    console.log(JSON.stringify(await nodeSample(...process.argv.slice(3,7),Number(process.argv[7])))); return;
  }
  const [, , binary, pythonArg, ...rest]=process.argv;
  if(!binary || !pythonArg)throw Error('expected example binary, absolute Python, optional output path and --bench');
  const python=path.resolve(pythonArg),bin=path.resolve(binary),out=rest.find(x=>x!=='--bench'),bench=rest.includes('--bench');
  const work=mkdtempSync(path.join(tmpdir(),'kvalah-rust02-'));
  try{
    const pkg=path.join(work,'mock'), module=path.join(pkg,'kvalah_compute');
    mkdirSync(module,{recursive:true});writeFileSync(path.join(module,'__init__.py'),'');writeFileSync(path.join(module,'sidecar.py'),mock);
    const records=[];
    for(const kind of ['mock','real']){
      const pairs=bench?(kind==='mock'?5:20):1;
      const count=bench?(kind==='mock'?1000:5):3;
      for(let pair=0;pair<pairs;pair++){
        const scratch=path.join(work,'Данные-'+kind+'-'+pair);cpSync(fixtures,scratch,{recursive:true});
        const pkgRoot=kind==='real'?realPackage:pkg;
        const pairObs={};
        for(const engine of pair%2?['rust','node']:['node','rust']){
          const args=[python,pkgRoot,scratch,kind,String(count)];
          try {
            pairObs[engine]=engine==='node'?invoke(process.execPath,[self,'--node-sample',...args]):invoke(bin,args);
          } catch (cause) {
            throw new Error(`supervisor matrix failed engine=${engine} kind=${kind} pair=${pair+1}/${pairs} release_calls=${count+10}`, {cause});
          }
        }
        for(const key of ['probe','evidence','tokenized'])assert.deepEqual(pairObs.rust[key],pairObs.node[key],kind+': '+key);
        if(kind==='real'){
          assert.equal(pairObs.rust.probe.sidecar,'0.4.0');
          assert.equal(pairObs.rust.tokenized.rows.length,1);
          assert(pairObs.rust.tokenized.rows[0].target_mask.some(Boolean));
        }
        records.push({kind,pair,...pairObs});
      }
    }
    const summary={};
    for(const kind of ['mock','real'])for(const e of ['node','rust'])
      summary[kind+'_'+e]=summarize(records.filter(x=>x.kind===kind).map(x=>x[e]));
    const result={status:'PASS',matrix:['Node/mock','Rust/mock','Node/0.4.0','Rust/0.4.0'],summary,
      identity_cases:identityMatrix(bin,python),
      benchmark:bench?'B06 paired CPU supervisor and synthetic tokenizer; parent-only CPU/RSS':'functional matrix, timings descriptive only',
      cases:records};
    if(out)writeFileSync(out,JSON.stringify(result)+'\n');else console.log(JSON.stringify(result));
    if(out)console.log(JSON.stringify({status:result.status,matrix:result.matrix,summary,identity_cases:result.identity_cases.length}));
  } finally {rmSync(work,{recursive:true,force:true});}
}
await main();

