import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdtempSync, readFileSync, readlinkSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

export const ORACLE = '6bf57cad12c1d6c706d7967d25963472eb0afad6';
export const TREE = 'ce65870b3d735241bd2ef9b6e5e643fa17ec0221';
export const BUILD = '0.10.0-fusion.1.dev.8-hotfix.1';
export const SIDECAR = '0.4.0';

export function verifySource(root) {
  const git = (...args) => execFileSync('git', ['-C', root, ...args], { encoding: 'utf8', maxBuffer: 16 << 20 });
  if (git('rev-parse', ORACLE + '^{tree}').trim() !== TREE) throw Error('Pinned oracle tree mismatch');
  const entries = git('ls-tree', '-r', '-z', ORACLE).split('\0').filter(Boolean);
  const records = entries.map(entry => {
    const tab = entry.indexOf('\t');
    const [mode, kind, oid] = entry.slice(0, tab).split(' ');
    const file = entry.slice(tab + 1);
    if (kind !== 'blob') throw Error('Unsupported oracle entry kind at ' + file);
    const bytes = mode === '120000' ? Buffer.from(readlinkSync(join(root, file))) : readFileSync(join(root, file));
    const gitOid = createHash('sha1').update('blob ' + bytes.length + '\0').update(bytes).digest('hex');
    if (gitOid !== oid) throw Error('Oracle file bytes differ at ' + file);
    return { path: file, git_blob: oid, sha256: createHash('sha256').update(bytes).digest('hex') };
  });
  const app = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8'));
  if (app.kvalahBuild !== BUILD || !readFileSync(join(root, 'compute/python/kvalah_compute/__init__.py'), 'utf8').includes('__version__ = "' + SIDECAR + '"')) {
    throw Error('Oracle build or Sidecar mismatch');
  }
  return { commit: ORACLE, tree: TREE, app_build: BUILD, python_sidecar: SIDECAR, files: records };
}

export async function loadOracle(directory, enableOffload = true) {
  const root = resolve(directory);
  const verification = verifySource(root);
  const importSource = name => import(pathToFileURL(join(root, name)).href);
  const [hash, sign, tensors, schema, fileTensors, evidence, stream, diagnostics, errors, offload] = await Promise.all([
    importSource('compute/protocol/hash.mjs'), importSource('compute/protocol/sign.mjs'),
    importSource('compute/protocol/safetensors.mjs'), importSource('compute/protocol/schema.mjs'),
    importSource('compute/fusion/tensor-file.mjs'), importSource('compute/fusion/runtime-evidence.mjs'),
    importSource('compute/fusion/stream.mjs'), importSource('compute/fusion/renew-diagnostics.mjs'),
    importSource('compute/protocol/errors.mjs'),
    enableOffload ? importSource('offload/compute/ipc-schema.mjs') : null,
  ]);
  const { canonicalJSON, sha256, hashJSON } = hash;
  const decoder = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });
  const input = value => Buffer.from(value, 'base64');
  const json = value => {
    try { return JSON.parse(decoder.decode(input(value))); }
    catch { errors.fail('INVALID_SCHEMA', 'invalid fixture UTF-8 JSON'); }
  };
  const encoded = bytes => ({ bytes_b64: bytes.toString('base64'), sha256: sha256(bytes) });
  const target = raw => {
    try { const url = new URL(raw, 'https://coordinator'); return url.pathname + url.search; }
    catch { errors.fail('INVALID_SCHEMA', 'invalid Coordinator request target'); }
  };
  const withFile = callback => {
    const folder = mkdtempSync(join(tmpdir(), 'kvalah-oracle-'));
    try { return callback(join(folder, 'adapter.safetensors')); }
    finally { rmSync(folder, { recursive: true, force: true }); }
  };

  function observe(c) {
    switch (c.op) {
      case 'canonical': return encoded(Buffer.from(canonicalJSON(json(c.data_b64))));
      case 'canonical_hash': return hashJSON(json(c.data_b64));
      case 'sha256': return sha256(input(c.data_b64));
      case 'target': return target(c.target);
      case 'kc2': return encoded(sign.requestPayload({
        method: c.method, path: target(c.target), bodySha: sha256(input(c.body_b64)),
        ts: c.timestamp, nonce: c.nonce, deviceId: c.device_id,
      }));
      case 'ed25519': {
        const valid = c.canonical ? sign.verifyJSON(c.key, json(c.data_b64), c.signature)
          : sign.verifyBytes(c.key, input(c.data_b64), c.signature);
        if (!valid) errors.fail('BAD_SIGNATURE', 'Ed25519 fixture rejected');
        return true;
      }
      case 'errors': return errors.CODES;
      case 'tensor_write': {
        const data = Object.fromEntries(c.tensors.map(t => {
          const source = t.zero_words === undefined ? input(t.data_b64) : Buffer.alloc(4 * t.zero_words);
          return [t.name, { shape: t.shape, data: new Float32Array(source.buffer, source.byteOffset, source.length / 4) }];
        }));
        const output = bytes => c.digest_only ? { sha256:sha256(bytes), bytes:bytes.length } : encoded(bytes);
        if (c.layout === 'legacy') return output(tensors.encode(data, c.metadata === null ? null : Object.fromEntries(c.metadata)));
        return withFile(file => {
          fileTensors.createTensorFile(file, c.tensors.map(t => ({ name: t.name, dtype: 'F32', shape: t.shape, trainable: !t.name.endsWith('.A') })),
            (name, block, offset) => block.set(data[name].data.subarray(offset, offset + block.length)));
          return output(readFileSync(file));
        });
      }
      case 'tensor_header': return tensors.parseHeader(input(c.data_b64));
      case 'tensor_verify': {
        const bytes = input(c.data_b64);
        if (c.layout === 'fusion') return withFile(file => {
          writeFileSync(file, bytes);
          return fileTensors.verifyTensorFile(file, c.schema);
        });
        const decoded = tensors.decode(bytes);
        for (const tensor of Object.values(decoded.tensors)) {
          if (tensor.data.some(n => !Number.isFinite(n))) errors.fail('NONFINITE', 'invalid FP32 fixture');
        }
        return { sha256: sha256(bytes), frozen: schema.frozenAHash(decoded.tensors) };
      }
      case 'dto': {
        const value = json(c.data_b64);
        if (c.schema === 'artifact') return stream.checkStreamLayout(value);
        if (c.schema === 'runtime_evidence') {
          const runtime = evidence.runtimeEvidence(value);
          if (!runtime) errors.fail('INVALID_SCHEMA', 'incompatible runtime evidence');
          return runtime;
        }
        if (c.schema === 'offload') {
          if (!offload) throw Error('Offload oracle requested without zod');
          const schema = value.type === 'hello' ? offload.Hello :
            ['call', 'cancel'].includes(value.type) ? offload.ClientMessage : offload.ServiceMessage;
          const parsed = schema.safeParse(value);
          if (!parsed.success) errors.fail('INVALID_SCHEMA', 'invalid Offload fixture');
          return parsed.data;
        }
        // The remaining recorded DTOs assert the unmodified wire shape, not a server transition.
        return value;
      }
      case 'renew': return diagnostics.renewCategory(json(c.data_b64));
      default: throw Error('Unknown oracle operation: ' + c.op);
    }
  }
  function observations(cases) {
    return cases.map(c => {
      try { return { id: c.id, outcome: { ok: true, value: observe(c) } }; }
      catch (error) {
        if (!(error instanceof errors.ComputeError)) throw error;
        return { id: c.id, outcome: { ok: false, code: error.code, status: error.status } };
      }
    });
  }
  return { verification, observations, hash, sign, tensors, schema };
}
