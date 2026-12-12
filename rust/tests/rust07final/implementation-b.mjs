import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {createHash, createPrivateKey, createPublicKey} from 'node:crypto';
import fs from 'node:fs/promises';
import path from 'node:path';
import {createCoordinator} from '../../../compute/coordinator/coordinator.mjs';
import {buildDataset, parseJSONL} from '../../../compute/datasets/engine.mjs';
import {V01, importLegacy} from '../../../compute/legacy.mjs';
import {fedavg} from '../../../compute/protocol/aggregate.mjs';
import {canonicalAdapter} from '../../../compute/protocol/canonical.mjs';
import {canonicalJSON} from '../../../compute/protocol/hash.mjs';
import {decode, encode} from '../../../compute/protocol/safetensors.mjs';
import {getProfile, frozenAHash} from '../../../compute/protocol/schema.mjs';
import {verifyJSON} from '../../../compute/protocol/sign.mjs';
import {verifyReport} from '../../../compute/report.mjs';
import {readZip, writeZip} from '../../../compute/zip.mjs';
import {FIXTURE, PY_ROOT} from '../../../test/compute-helpers.mjs';
import {tempDir} from '../../../test/helpers.mjs';
import {eventually, keys} from '../rust04/lab.mjs';
import {rustWorker, sensors, testIdentity, workerConfig} from '../rust05/worker-lab.mjs';
import {startNative} from '../rust07completion/http-client.mjs';

const [desktop, worker, evidencePath, python = process.env.KVALAH_COMPUTE_PYTHON] = process.argv.slice(2);
assert.ok(desktop && worker && evidencePath && python);
const fixtures = ['lab/import-dataset', 'lab/smoke-start', 'lab/experiment/evaluate-test',
  'lab/export-peft', 'lab/report', 'verify-report', 'legacy/import'];
const root = await tempDir('kvalah-implementation-b-');
const data = path.join(root, 'desktop');
const model = path.join(root, 'tiny-model');
const identity = keys();
const local = testIdentity();
const prefix = '/api/compute/v2/';
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const profile = getProfile('tiny-test-ffa-r4');
const env = {...process.env, CUDA_VISIBLE_DEVICES: '-1', PYTHONDONTWRITEBYTECODE: '1', PYTHONUTF8: '1',
  PYTHONIOENCODING: 'utf-8', PYTHONPATH: PY_ROOT, KVALAH_COMPUTE_TEST: '1'};
const evidence = {status: 'FAIL', scope: 'isolated Rust Desktop, three loopback Rust Workers, CPU/mock', platform: process.platform,
  executable_sha256: sha(await fs.readFile(desktop)), worker_sha256: sha(await fs.readFile(worker)), routes: {}};
const sample = () => ({...sensors(), idle_s: 1000});
let app, oracle, port;
const workers = [];
const post = async (name, input, {code, timeout=25000} = {}) => {
  const {status,body:result} = await app.api(prefix+name,input,{timeout});
  if (code) assert.equal(result.code, code, name + ' ' + JSON.stringify(result).slice(0, 500));
  else assert.equal(status, 200, name + ' ' + JSON.stringify(result).slice(0, 500));
  return result;
};
const pass = (name, value) => { evidence.routes[name] = value; console.log('PASS', name); };
function runPython(args, input) {
  const result = spawnSync(python, args, {input, env, encoding: 'utf8', windowsHide: true, timeout: 90000});
  assert.equal(result.status, 0, result.error?.message || result.stderr);
  return result.stdout;
}

function captureOwnership(){
  for(const line of app?.log()?.split('\n')??[]){
    if(!line.includes('ownership_observation'))continue;
    try{
      const row=JSON.parse(line);
      if(row.event==='ownership_observation')(evidence.ownership??=[]).push(row);
    }catch{ /* ignore partial lines */ }
  }
}
async function start() {
  app = await startNative(desktop, {data, env: {KVALAH_NATIVE_COMPUTE_FIXTURE:'1', CUDA_VISIBLE_DEVICES:'-1',KVALAH_OWNERSHIP_TRACE:'1'}});
}

function legacyArchive() {
  const p = getProfile('ministral3b-ffa-r8-v1');
  const initial = canonicalAdapter(p, 91);
  const updates = V01.nodes.map((id, index) => ({id, weight: V01.weights[id],
    tensors: Object.fromEntries(Object.entries(initial).filter(([name]) => name.endsWith('.B')).map(([name, tensor]) => {
      const data = new Float32Array(tensor.data.length);
      for (let i = 0; i < data.length; i++) data[i] = ((i % 19) - index * 3) / 32768;
      return [name, {...tensor, data}];
    }))}));
  const next = fedavg(initial, updates, p, {order: 'given'}).tensors;
  const entries = [['round-0.safetensors', encode(initial)], ['round-1.safetensors', encode(next)],
    ...updates.map(update => ['update-0-' + update.id + '.safetensors', encode(update.tensors)])];
  return writeZip(entries);
}

const splitNames = ['train','validation','test'];
try {
  for (const folder of [data, path.join(root, 'workspace')]) await fs.mkdir(folder);
  await fs.writeFile(path.join(data, 'compute-rust-fixture.json'), JSON.stringify({
    format:'kvalah-desktop-cpu-fixture/1', ...identity, worker:{device:local.device,signer:local.pkcs8,python:path.resolve(python),sensors:sample()}
  }));
  runPython([path.join(PY_ROOT, 'tests', 'tiny.py'), model, FIXTURE]);
  await start();
  await post('feature',{enabled:true});
  port = (await post('lab/start',{port:0})).lab.info.port;
  for (const name of fixtures) {
    const denied=await app.api(prefix+name,{}, {headers:{'X-Local-Token':'forbidden'}});
    assert.equal(denied.status,403,name);
  }
  const invitation = await post('lab/pairing',{alias:'Smoke local'});
  const paired = await post('link/pair',{pairing:invitation.pairing});
  await post('consent/accept',{project_id:identity.project,text_revision:paired.consent.text.text_revision});
  await post('lab/approve',{id:local.device});
  await post('link/refresh',{});
  await post('runtime',{python:path.resolve(python),backend:'mock'});
  const selection = await post('model',{model_dir:model,variant_id:'mock'});
  await post('preflight',{max_length:256});
  await post('participation',{enabled:true});
  const revision = selection.model.files_digest.slice(0,12);
  const datasetId = 'smoke-sft-v1@' + revision;
  await post('lab/import-dataset',{fixture:true,max_length:128},{code:'INVALID_SCHEMA'});
  const dataset = await post('lab/import-dataset',{fixture:true,max_length:256,dataset_id:'smoke-sft-v1',revision});
  assert.equal(dataset.id,datasetId);
  assert.equal(dataset.manifest.max_length,256);
  assert.equal(dataset.manifest_hash,sha(canonicalJSON(dataset.manifest)));
  const inputRows = parseJSONL(await fs.readFile(FIXTURE,'utf8')).rows;
  const compareTokenizer = async (rows, length) => JSON.parse(runPython(['-B','-c',
    'import json,sys; from kvalah_compute.tokenize_rows import run; print(json.dumps(run(sys.argv[1],json.load(sys.stdin),int(sys.argv[2]))))',
    model,String(length)],JSON.stringify(rows)));
  const nodeDataset = await buildDataset({rows:inputRows, datasetId:'smoke-sft-v1',
    revision, profileId:profile.id, maxLength:256,seed:1,tokenizer:compareTokenizer});
  assert.deepEqual(dataset.manifest.split_counts,nodeDataset.manifest.split_counts);
  assert.deepEqual(dataset.manifest.tokens_by_split,nodeDataset.manifest.tokens_by_split);
  assert.deepEqual(dataset.manifest.group_audit,nodeDataset.manifest.group_audit);
  assert.deepEqual(dataset.manifest.shards,nodeDataset.manifest.shards);
  const reference = new Map((await compareTokenizer(inputRows,256)).rows.map(row=>[row.id,row]));
  const cas = hash => path.join(data,'compute-rust-lab','coordinator','cas',hash.slice(0,2),hash);
  let assistant = 0;
  const groups = new Set(), train = new Set(), heldOut = new Set();
  for (const split of splitNames) {
    let tokens = 0;
    for (const shard of dataset.manifest.shards[split]) {
      const bytes = await fs.readFile(cas(shard.sha256));
      assert.equal(sha(bytes),shard.sha256);
      const rows = JSON.parse(bytes).rows;
      for (const row of rows) {
        const existing = [...groups].find(group => group.endsWith(row.group_digest));
        assert.ok(!existing || existing.startsWith(split + ':'));
        groups.add(split + ':' + row.group_digest);
        const raw = inputRows.find(value => value.id === row.id);
        assert.ok(raw);
        assert.deepEqual(row.input_ids,reference.get(row.id).input_ids);
        assert.deepEqual(row.target_mask,reference.get(row.id).target_mask);
        const user = row.input_ids.indexOf(5); // Tiny fixture: [/INST]
        assert.ok(user >= 0);
        assert.ok(row.target_mask.slice(0,user+1).every(flag => !flag));
        tokens += row.target_mask.filter(Boolean).length;
        if (raw.language === 'ru') assistant += tokens;
        (split === 'train' ? train : heldOut).add(row.id);
      }
    }
    assert.equal(tokens,dataset.manifest.tokens_by_split[split].supervised);
  }
  assert.ok(assistant > 0);
  assert.ok([...train].every(id => !heldOut.has(id)));
  const repeat = await post('lab/import-dataset',{fixture:true,dataset_id:'smoke-sft-v1',revision});
  assert.equal(repeat.manifest_hash,dataset.manifest_hash);
  pass('lab/import-dataset',{sha256:dataset.manifest_hash,rows:dataset.manifest.split_counts,supervised:dataset.manifest.tokens_by_split,
    disjoint:true,exact_node_shards:true,assistant_mask:true,ru:true,immutable_idempotent:true});
  const identities = [local];
  await post('lab/smoke-start',{request_id:'invalid-duplicates-1',device_ids:[local.device,local.device,local.device]},{code:'INVALID_SCHEMA'});
  for (const i of [2,3]) {
    const keys = testIdentity();
    identities.push(keys);
    const invitation = await post('lab/pairing',{alias:'Smoke Worker '+i});
    const specimen = await rustWorker(worker,path.join(root,'worker-'+i),{
      keys,config:workerConfig(python,'auto',PY_ROOT),pairing:invitation.pairing,sample,alias:'Smoke Worker '+i});
    workers.push(specimen);
    await post('lab/approve',{id:keys.device});
  }
  const device_ids = [identities[2].device, identities[0].device, identities[1].device];
  const request = {request_id:'implementation-smoke-0001',device_ids,accept_unverified:true};
  await eventually(async () => {
    await Promise.all(workers.map(worker => worker.sample()));
    const next = await post('lab/smoke-readiness',{ids:device_ids});
    evidence.last_readiness = next;
    return next.ready;
  },'three signed Worker admissions',45000);
  await post('lab/smoke-start',{...request,accept_unverified:false},{code:'MODEL_UNVERIFIED'});
  const run = await post('lab/smoke-start',request,{timeout:90000});
  assert.equal(run.eval.initial.status,'DONE');
  assert.equal(run.eval.initial.split,'validation');
  assert.equal(run.eval.initial.tokens,dataset.manifest.tokens_by_split.validation.supervised);
  assert.equal(run.eval.initial.optimizer_steps,0);
  assert.equal(run.state,'RUNNING');
  await post('lab/experiment/evaluate-test',{id:run.id},{code:'INVALID_TRANSITION'});
  await post('lab/smoke-start',{...request,device_ids:[...device_ids].reverse()},{code:'DUPLICATE_DIFFERENT'});
  const completed = await eventually(async () => {
    const snapshots=await Promise.all(workers.map(worker => worker.sample()));
    const latest = await post('lab/experiment/status',{id:run.id});
    evidence.last_experiment = latest;
    evidence.workers = snapshots.map(({phase,reason,accepted,committed,optimizer_steps})=>({phase,reason,accepted,committed,optimizer_steps}));
    return latest.status.state === 'COMPLETED' && latest;
  },'two 3-device Smoke rounds and final Validation',320000);
  const same = await post('lab/smoke-start',request);
  assert.equal(same.id,run.id);
  assert.equal(same.eval.final.status,'DONE');
  assert.equal(same.eval.final.tokens,run.eval.initial.tokens);
  assert.equal(same.eval.final.optimizer_steps,0);
  assert.equal(completed.rounds.length,2);
  assert.ok(completed.rounds.every(r=>r.state==='COMMITTED'));
  assert.equal(completed.status.cursor.epoch * train.size + completed.status.cursor.index,18);
  oracle = createCoordinator({dir:path.join(root,'node-oracle')});
  oracle.registerDataset(nodeDataset.manifest,nodeDataset.shards);
  const nodePlan = oracle.createExperiment({name:'Smoke',preset:'smoke',profile_id:profile.id,variants:['mock'],dataset_id:datasetId});
  assert.equal(run.eval.initial.checkpoint,nodePlan.initial_adapter_sha256);
  pass('lab/smoke-start',{initial:run.eval.initial.nll,final:same.eval.final.nll,rounds:2,workers:3,local_steps:3,
    cursor:completed.status.cursor,idempotent:true,exact_node_seed_and_schedule:true});

  const test = await post('lab/experiment/evaluate-test',{id:run.id},{timeout:60000});
  assert.equal(test.status,'DONE');
  assert.equal(test.split,'test');
  assert.equal(test.rows,dataset.manifest.split_counts.test);
  assert.equal(test.tokens,dataset.manifest.tokens_by_split.test.supervised);
  assert.equal(test.optimizer_steps,0);
  assert.equal(test.checkpoint,completed.rounds.at(-1).checkpoint_hash);
  const pub = createPublicKey(createPrivateKey({key:Buffer.from(identity.signer,'base64'),format:'der',type:'pkcs8'}))
    .export({format:'der',type:'spki'}).toString('base64');
  const {coordinator_signature, ...signed} = test;
  assert.ok(verifyJSON(pub,signed,coordinator_signature));
  assert.deepEqual(await post('lab/experiment/evaluate-test',{id:run.id}),test);
  assert.deepEqual((await post('lab/experiment/status',{id:run.id})).status.cursor,completed.status.cursor);
  pass('lab/experiment/evaluate-test',{rows:test.rows,tokens:test.tokens,sha256:test.checkpoint,nll:test.nll,
    distinct_split:true,signature:'Ed25519 PASS',cursor_unchanged:true,immutable:true});

  await post('lab/export-peft',{experiment_id:run.id,dir:'relative'},{code:'INVALID_SCHEMA'});
  const exported = await post('lab/export-peft',{experiment_id:run.id,dir:root},{timeout:45000});
  const maxBytes = 1 << 20;
  assert.ok(Number.isSafeInteger(exported.bytes) && exported.bytes > 0 && exported.bytes <= maxBytes);
  const adapter = await fs.readFile(path.join(exported.out_dir,'adapter_model.safetensors'));
  const checkpoint = decode(await fs.readFile(cas(test.checkpoint)),{maxBytes}).tensors;
  const peft = decode(adapter,{maxBytes}).tensors;
  assert.equal(sha(adapter),exported.sha256);
  assert.equal(Object.keys(peft).length,Object.keys(checkpoint).length);
  const tensorBytes = tensor => Buffer.from(tensor.data.buffer,tensor.data.byteOffset,tensor.data.byteLength);
  for (const [name,value] of Object.entries(checkpoint)) {
    const i = name.lastIndexOf('.');
    const mapped = peft[profile.peft.module_prefix+name.slice(0,i)+'.lora_'+name.slice(i+1)+'.weight'];
    assert.ok(mapped,'Missing exported PEFT tensor '+name);
    assert.deepEqual(mapped.shape,value.shape);
    // decode() returns typed array views, which can share a Node Buffer pool with unrelated tensors.
    assert.ok(tensorBytes(mapped).equals(tensorBytes(value)),'Different FP32 bytes for PEFT tensor '+name);
  }
  assert.equal(JSON.parse(await fs.readFile(path.join(exported.out_dir,'kvalah_compute.json'),'utf8')).checkpoint_sha256,test.checkpoint);
  pass('lab/export-peft',{tensor_count:Object.keys(peft).length,bytes:adapter.length,sha256:exported.sha256,bitwise:true});

  await post('lab/report',{experiment_id:run.id,dir:'relative'},{code:'INVALID_SCHEMA'});
  const report = await post('lab/report',{experiment_id:run.id,dir:root,include_weights:true});
  const archive = await fs.readFile(report.path);
  assert.equal(sha(archive),report.sha256);
  const entries = readZip(archive);
  const experiment = JSON.parse(entries.get('experiment.json'));
  assert.equal(experiment.frozen_a_hash,frozenAHash(checkpoint));
  assert.equal(experiment.initial_hash,nodePlan.initial_adapter_sha256);
  const reportRounds=JSON.parse(entries.get('rounds.json'));
  assert.ok(reportRounds.every(r=>r.accepted.length===3));
  assert.equal(nodePlan.supervised_tokens_total,reportRounds.flatMap(r=>r.accepted).reduce((n,update)=>n+update.weight,0));
  assert.ok(reportRounds.every(round => round.accepted.every(update => update.device.startsWith('device-'))));
  assert.deepEqual(JSON.parse(entries.get('dataset-manifest.json')),dataset.manifest);
  pass('lab/report',{sha256:report.sha256,members:entries.size,frozen_a:experiment.frozen_a_hash,masked_devices:true});
  const verification = await post('verify-report',{file:report.path});
  assert.equal(verification.ok,true,JSON.stringify(verification));
  assert.deepEqual(verification.checks,verifyReport(report.path).checks);
  const broken = path.join(root,'corrupted-report.zip');
  entries.set('events.json',Buffer.from('[]'));
  await fs.writeFile(broken,writeZip([...entries]));
  assert.equal((await post('verify-report',{file:broken})).ok,false);
  pass('verify-report',{lineage:true,checks:verification.checks,matches_node:true,modified_archive_rejected:true});

  const legacyPath = path.join(root,'legacy-fixture.zip');
  await fs.writeFile(legacyPath,legacyArchive());
  const legacy = await post('legacy/import',{file:legacyPath},{timeout:90000});
  const expected = importLegacy(legacyPath);
  for (const name of ['kind','checkpoints','frozen_A_hash','frozen_A_constant','aggregation','verified_all','legacy_unverified_identity']) {
    assert.deepEqual(legacy[name],expected[name],name);
  }
  assert.equal(legacy.verified_all,true);
  await post('legacy/import',{file:'relative.zip'},{code:'INVALID_SCHEMA'});
  await Promise.all(workers.map(worker => worker.stop()));
  workers.length = 0;
  captureOwnership();
  await app.stop();
  app = null;
  await start();
  const persisted = await post('state');
  assert.deepEqual(persisted.legacy,legacy);
  await post('lab/start',{port});
  assert.deepEqual(await post('lab/experiment/evaluate-test',{id:run.id}),test);
  pass('legacy/import',{legacy_sha256:sha(await fs.readFile(legacyPath)),source:'synthetic historical layout',node_parity:true,persisted:true});
  evidence.authorization = '7/7 forbidden without Local Token';
  evidence.status = 'PASS';
  delete evidence.last_readiness;
  delete evidence.last_experiment;
} catch (error) {
  evidence.error = String(error.stack || error);
  captureOwnership();
  throw error;
} finally {
  await fs.writeFile(evidencePath,JSON.stringify(evidence,null,2)+'\n');
  oracle?.close();
  await Promise.allSettled(workers.map(worker => worker.stop()));
  if (app) await app.stop();
  await fs.rm(root,{recursive:true,force:true,maxRetries:4,retryDelay:100});
}
