import fs from 'node:fs';
import path from 'node:path';
import {makeCorpus,scenarios} from '../../offload/bench/scenarios.mjs';
import {hash} from '../common.mjs';

export function suite(directory,seed=2026){
  const corpus=makeCorpus(seed),cases=scenarios(corpus);
  function add(category,rows){
    for(const [i,test] of rows.entries()){
      const [instruction,context,includes,kind='summarize',forbids=[]]=test;
      const id=category+'-'+(i+1),file='bench-cases/'+id+'.txt';
      corpus.files[file]=context+'\n';
      cases.push({id,category,prompt:instruction,baseline:{read:[file]},hybrid:{tool:'auto',args:{goal:instruction,paths:[file],kind}},
        assert:{includes,forbids}});
    }
  }
  add('text-edit',[
    ['Correct the typo and write only the corrected line.','The build is suceeded.',['succeeded'],'summarize',['suceeded']],
    ['Change the heading to sentence case.','NETWORK QUALITY REPORT',['Network quality report']],
    ['Исправь только опечатку, ответь готовой строкой.','Ошибка при загруске модели.',['загрузке'], 'summarize',['загруске']],
    ['Replace the product name consistently.','Start Forge. Forge opens a console. New product name: Mint.',['Start Mint','Mint opens'],'summarize',['Forge']],
  ]);
  add('json-analysis',[
    ['Return the slowest ID and time.','[{"id":"eu","ms":11},{"id":"us","ms":94}]',['us','94']],
    ['Give the sum over successful rows.','[{"ok":true,"n":3},{"ok":false,"n":99},{"ok":true,"n":7}]',['10']],
    ['Identify the field that is null.','{"duration_ms":0,"p95":null,"ok":false}',['p95']],
    ['List the IDs that occur twice.','["a19","b83","a19","c12","b83","d70"]',['a19','b83'],'summarize',['c12','d70']],
  ]);
  add('simple-bug',[
    ['Give one corrected JS expression that keeps a configured zero.','const limit = cfg.limit || 5;',['??']],
    ['Fix the off-by-one in this loop and return only the line.','for (let k = 0; k <= rows.length; k++) {',['k < rows.length']],
    ['Fix integer sorting, give the code.','const rates = [10,2,30].sort();',['=>','-']],
    ['Correct the comparison to include the exact deadline.','const accepted = now < deadline;',['<=']],
  ]);
  add('complex-bug',[
    ['Explain the read/write race and name the two required protections.','Two writes to the same cache key use readFile then writeFile. They can both read different states and expose a partially written file.',['atomic','lock']],
    ['Explain how to preserve accounting across an interrupted commit.','Process writes blob first, inserts database row second, restarts after its response drops, then retries.',['idempot','hash']],
    ['Describe the two state keys needed to ignore a stale reply after reconnect.','Requests carry device_id and session_id. A callback from the old socket arrives after a reconnect. A lease also has an independent lease_id.',['session_id','lease_id']],
    ['Explain the likely error and a fix for a negative elapsed time.','Start from Date.now(), then the wall clock is corrected before the stop timestamp.',['monotonic']],
  ]);
  add('integration-tests',[
    ['Draft an integration test with the failure and recovery assertions.','Proxy drops the successful commit reply, coordinator marks update committed, worker restarts from disk.',['commit','restart','once'],'tests'],
    ['Describe a two-way test that verifies the guard on test data.','A leased training worker requests assignments, then requests a Test shard. Training succeeds. The Test request must fail.',['train','403'],'tests'],
    ['Write a transport test outline for measuring reconnect behavior.','Drop the existing socket, then serve requests from a replacement socket. Assert same request identity.',['reconnect','request'],'tests'],
    ['Draft a test of a clean request followed by a cancellation during streaming.','Start a local stream, abort once the first token arrives, then send another request.',['abort','stream'],'tests'],
  ]);
  add('refactor',[
    ['Refactor access to the optional nested field to one JavaScript expression.','x && x.settings && x.settings.enabled',['?.']],
    ['Extract the conversion as one plainly named function and call it for a sample.','Convert milliseconds to seconds in two identical functions.',['function','1000']],
    ['Show a shared formatter for two functions, preserve the default 0.','Returns values as percentages and uses a fallback only for missing input.',['??','100']],
    ['Replace the first-match loop with the idiomatic Array method.','Iterate and return an element if item.id === id.',['.find']],
  ]);
  add('multi-file',[
    ['List the two files that must be changed to rename the health route and keep client compatibility.','server.mjs: get("/health", health); client.mjs: fetch("/health"); docs.md uses the UI.',['server.mjs','client.mjs']],
    ['Identify the source and test files needed to update a parser return shape.','src/parser.mjs returns count, test/parser.test.mjs checks count; fixtures are unchanged.',['src/parser.mjs','test/parser.test.mjs']],
    ['Name the source and lock files to bump this npm app version.','Top-level npm app. Bump the version from 1.0.0 to 1.1.0 while keeping dependencies.',['package.json','package-lock.json']],
    ['Identify the files that own TLS establishment and RPC tunnels from this map.','tls.mjs creates certs. tunnel.mjs forwards traffic. aggregate.mjs averages adapters.',['tls.mjs','tunnel.mjs']],
  ]);
  add('multi-step',[
    ['Give the retry algorithm with idempotency, backoff, and a stopping condition.','Retry a temporary network failure for a request with an existing idempotency key. Up to three attempts.', ['idempot','backoff','three']],
    ['Give a plan in order for measuring an API call.','Record monotonic start, observe first output token, collect final usage, record finish.',['usage','first']],
    ['State how to recover an interrupted model download.','Hash mismatch on last chunk. Published expected SHA-256 is available. Existing local good revision is in use.',['checksum','partial']],
    ['Give the three checks before handing off a patch.','Review diff, run configured tests, verify the final application.',['diff','test']],
  ]);
  add('architecture',[
    ['Which metric separates queue wait from backend inference and why?','A request is queued, assigned to a worker, and finally sends the first output.',['queue','first']],
    ['Name both independent work placement and tensor placement in this design.','Independent jobs route to separate replicas. A larger model shares its layers over RPC.',['replica','layer']],
    ['Choose two explicit formats for exchanging run metadata and metrics.','Results must be machine-readable as row-oriented files and work in spreadsheets.',['JSONL','CSV']],
    ['Describe two changes that let clients tell actual usage from predictions.','A backend sends estimated input counts on each request, plus actual usage in the final record.',['estimate','actual']],
  ]);
  for(const [filename,content] of Object.entries(corpus.files)){
    const dest=path.join(directory,filename);
    fs.mkdirSync(path.dirname(dest),{recursive:true});fs.writeFileSync(dest,content,{flag:'wx'});
  }
  const snapshot=hash(JSON.stringify(Object.entries(corpus.files).sort(([a],[b])=>a.localeCompare(b,'en'))));
  return {cases,files:corpus.files,snapshot};
}
export function grade(test,output){
  const norm=s=>s.normalize('NFKC').toLowerCase().replaceAll(/\s+/g,' ').trim();
  const text=norm(output);
  const assertions=[
    ...test.assert.includes.map(s=>({term:s,passed:text.includes(norm(s)),kind:'include'})),
    ...(test.assert.forbids||[]).map(s=>({term:s,passed:!text.includes(norm(s)),kind:'exclude'})),
  ];
  return {quality:assertions.filter(x=>x.passed).length/assertions.length,accepted:assertions.every(x=>x.passed),assertions};
}
