import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {performance} from 'node:perf_hooks';
import {fileURLToPath} from 'node:url';
import {aggregateTensorFiles, verifyTensorFile} from '../../../compute/fusion/tensor-file.mjs';
import {canonicalJSON, sha256} from '../../../compute/protocol/hash.mjs';
import {encode} from '../../../compute/protocol/safetensors.mjs';

function checkedHash(file, expected) {
  const fd = fs.openSync(file, 'r');
  const block = Buffer.allocUnsafe(1024 * 1024);
  const digest = createHash('sha256');
  try {
    for (let length; (length = fs.readSync(fd, block, 0, block.length, null)) > 0;)
      digest.update(block.subarray(0, length));
    assert.equal(digest.digest('hex'), expected);
  } finally {
    fs.closeSync(fd);
  }
}

function nodeSample(job) {
  const {base, updates, output, schema, min_devices, max_norm, required_coverage} = job;
  let readBytes = 0, writtenBytes = 0;
  // Observe synchronous reads and writes in this single-use subprocess.
  const {readSync, writeSync} = fs;
  fs.readSync = (...args) => { const read = readSync(...args); readBytes += read; return read; };
  fs.writeSync = (...args) => { const written = writeSync(...args); writtenBytes += written; return written; };
  try {
    const start = performance.now(), before = process.cpuUsage();
    for (const file of [base, ...updates.map(u => u.file)]) checkedHash(file.path, file.sha256);
    const hashMs = performance.now() - start;
    const result = aggregateTensorFiles({base:base.path, updates:updates.map(u=>({...u,file:u.file.path})),
      output, schema, minDevices:min_devices, maxNorm:max_norm, requiredCoverage:required_coverage});
    assert.equal(result.frozen, job.frozen);
    const wallMs = performance.now() - start, cpu = process.cpuUsage(before);
    return {status:'PASS',sha256:result.sha256,tokens:result.tokens,
      process_metrics:{wall_ms:wallMs,cpu_us:cpu.user+cpu.system,peak_rss_bytes:process.resourceUsage().maxRSS*1024},
      file_metrics:{read_bytes:readBytes,write_bytes:writtenBytes,hash_input_ms:hashMs,
        validation_accumulation_serialization_ms:wallMs-hashMs}};
  } finally {
    fs.readSync = readSync;
    fs.writeSync = writeSync;
  }
}

function bench(rust, output) {
  assert.ok(rust && output);
  const temporary = fs.realpathSync.native(os.tmpdir());
  const root = fs.mkdtempSync(path.join(temporary, 'kvalah-rust06-b07-'));
  const a = 'layers.0.ffn.A', b = 'layers.0.ffn.B', c = 'layers.1.ffn.B';
  const shape = [4096,1024];
  const schema = [{name:a,shape:[2,2]}, {name:b,shape}, {name:c,shape}]
    .map(t => ({...t, dtype:'F32',trainable:t.name!==a}));
  function artifact(name, tensors) {
    const bytes = encode(Object.fromEntries(schema.filter(t => t.name in tensors).map(t => {
      const data = new Float32Array(t.shape.reduce((x,y) => x*y)).fill(tensors[t.name]);
      return [t.name,{shape:t.shape,data}];
    })));
    const file = path.join(root,name);
    fs.writeFileSync(file,bytes);
    return {path:file,sha256:sha256(bytes)};
  }
  try {
    const base = artifact('parent', {[a]:-.125,[b]:.125,[c]:.25});
    const raw = [{id:'3',tokens:425,weights:{[b]:.12501}},{id:'1',tokens:287,weights:{[c]:.24998}},
      {id:'2',tokens:463,weights:{[b]:.12498,[c]:.25001}}];
    const updates = raw.map(u => ({id:u.id,device:`fixture-${u.id}`,tokens:u.tokens,
      mask:Object.keys(u.weights),file:artifact('part-'+u.id,u.weights)}));
    const job = {op:'file',base,updates,schema,frozen:verifyTensorFile(base.path,schema).frozen,
      min_devices:3,max_norm:1024,required_coverage:[b,c]};
    const runs = [];
    for (let round = 0; round <= 5; round++) {
      const result = {round,warmup:round===0};
      for (const tool of round%2 ? ['node','rust'] : ['rust','node']) {
        const binary = tool==='node' ? process.execPath : path.resolve(rust);
        const args = tool==='node' ? [fileURLToPath(import.meta.url),'--sample-node'] : [];
        const target = path.join(root,`${round}-${tool}`);
        const start = performance.now();
        const observed = JSON.parse(execFileSync(binary,args,{input:canonicalJSON({...job,output:target})+'\n',
          encoding:'utf8',timeout:60_000,windowsHide:true}));
        observed.subprocess_ms = performance.now()-start;
        assert.equal(observed.status,'PASS',observed.message);
        assert.equal(observed.tokens??observed.reduction.total,1175);
        checkedHash(target,observed.sha256);
        fs.unlinkSync(target);
        result[tool] = observed;
      }
      assert.equal(result.node.sha256,result.rust.sha256);
      runs.push(result);
    }
    const result = {benchmark:'B07',status:'MEASURED',scope:'local synthetic masked file-backed FedAvg',
      commit:process.env.KVALAH_CANDIDATE_SHA??null,platform:process.platform,arch:process.arch,node:process.version,
      bytes:{parent:fs.statSync(base.path).size,updates:updates.map(u=>fs.statSync(u.file.path).size)},
      tokens:1175,runs,
      methodology:'Alternating order, independent subprocess for each observation. Wall and CPU exclude startup. Peak RSS includes interpreter and reducer. Byte counts are application file I/O, including checksum reads. OS page cache is shared. Timings of coupled phases are reported together.'};
    fs.writeFileSync(output,JSON.stringify(result,null,2)+'\n');
  } finally {
    if (path.dirname(fs.realpathSync.native(root))===temporary && path.basename(root).startsWith('kvalah-rust06-b07-'))
      fs.rmSync(root,{recursive:true});
  }
}

if (process.argv[2]==='--sample-node') {
  process.stdout.write(JSON.stringify(nodeSample(JSON.parse(fs.readFileSync(0,'utf8'))))+'\n');
} else {
  bench(...process.argv.slice(2));
}
