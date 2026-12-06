import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

const source = fileURLToPath(new URL('../', import.meta.url));
const app = process.argv[2];
assert.ok(app, 'Pass the resources/app directory extracted from a Desktop package');
const primary = '5e9bee8818854ca7a106d70436ba8db6c11a7b041966b27d911ac9f3d11d4550';
const priorMit = 'acf95db5a5498a0f9646df1708d1b79f6b696a6b25656aee36f304b302f1380a';
const files = {'LICENSE':primary,'offload/LICENSE':primary,
  'LICENSE-MIT':priorMit,'offload/LICENSE-MIT':priorMit};
for (const [file, expected] of Object.entries(files)) {
  const hash = base => createHash('sha256').update(fs.readFileSync(path.join(base, file))).digest('hex');
  assert.equal(hash(source), expected, 'Unexpected source license '+file);
  assert.equal(hash(app), expected, 'Unexpected packaged license '+file);
}
console.log(JSON.stringify({licenses:files, status:'PASS'}));
