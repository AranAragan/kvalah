// LaunchServices runs this isolated laboratory application in the login session.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import path from 'node:path';

const root = fs.realpathSync(process.argv[2]);
const expectedBundle = path.join(root, 'Kvalah Storage Lab.app', 'Contents', 'MacOS', 'worker-launcher');
assert.equal(fs.realpathSync(process.execPath), expectedBundle);
const output = fs.openSync(path.join(root, 'worker.jsonl'), 'wx', 0o600);
const errors = fs.openSync(path.join(root, 'worker.stderr.txt'), 'wx', 0o600);
try {
  const worker = spawn(process.execPath,
    [path.join(root, 'storage-delivery-worker.mjs'), root, path.join(root, 'startup.json')],
    { cwd: root, stdio: ['ignore', output, errors] });
  process.on('SIGTERM', () => fs.closeSync(fs.openSync(path.join(root, 'stop.flag'), 'a', 0o600)));
  fs.writeFileSync(path.join(root, 'launcher.pid'), String(process.pid) + '\n', { flag: 'wx', mode: 0o600 });
  const [status] = await once(worker, 'exit');
  process.exitCode = status ?? 1;
} finally {
  fs.closeSync(output);
  fs.closeSync(errors);
}
