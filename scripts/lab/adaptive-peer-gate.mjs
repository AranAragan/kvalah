import {spawn} from 'node:child_process';
import {mkdir, readFile, realpath, stat, statfs, writeFile, appendFile} from 'node:fs/promises';
import {createInterface} from 'node:readline';
import {dirname, join, resolve} from 'node:path';

// The two modes start ordinary, bounded local processes. Their lifetime and
// resume state belong to the lab workspace, independent of SSH.
const [role, executable, configPath, workPath, logPath, time = '120', cut] = process.argv.slice(2);
if (!['serve', 'receive'].includes(role) || !executable || !configPath || !workPath || !logPath
    || !/^[1-9]\d{0,2}$/.test(time) || Number(time) > 720
    || (cut !== undefined && !/^\d{1,4}$/.test(cut))) {
  throw Error('Expected role, binary, config, workspace, log, deadline and optional part to interrupt');
}
const work = await realpath(workPath);
const binary = await realpath(executable);
const log = resolve(logPath);
const serve = role === 'serve';
const config = await readFile(configPath);
if (config.length > 4 << 20) throw Error('Configuration exceeds laboratory bound');
const fields = JSON.parse(config);
const bytes = serve ? fields.replica.checkpoint.manifest.artifact.bytes : fields.layout.bytes;
if (![32, 512, 2048].includes(bytes / (1 << 20))) throw Error('Unexpected synthetic fixture size');
if (serve && (fields.replica.source_file !== 'source.bin' || (await stat(join(work, 'source.bin'))).size !== bytes)) {
  throw Error('Replica source and manifest disagree');
}
const volume = await statfs(work);
if (volume.bavail * volume.bsize < bytes + (128 << 20)) throw Error('Insufficient local disk budget');
const profile = join(work, serve ? 'replica-profile' : 'receive-staging');
let active = false;
try {
  const path = await realpath(profile);
  if (dirname(path) !== work) throw Error('Profile must stay inside the laboratory workspace');
  active = true;
} catch (error) {
  if (error.code !== 'ENOENT') throw error;
}
if (!serve && !active) await mkdir(profile);
const mode = serve ? active ? 'open' : 'new' : 'receive-peer';
await writeFile(log, '', {flag: 'wx'});
const processChild = spawn(binary, [mode, profile], {cwd: work, windowsHide: true, stdio: ['pipe', 'pipe', 'pipe']});
processChild.stdin.on('error', error => { if (error.code !== 'EPIPE') process.stderr.write(String(error)); });
const exited = new Promise((yes, no) => {
  processChild.once('error', no);
  processChild.once('close', (code, signal) => yes({code, signal}));
});
const errorLog = (async () => {
  for await (const block of processChild.stderr) await appendFile(log, block);
})();
const lines = (async () => {
  for await (const line of createInterface({input: processChild.stdout, crlfDelay: Infinity})) {
    await appendFile(log, line + '\n');
    console.log(line);
    if (cut !== undefined && JSON.parse(line).requesting === Number(cut)) processChild.kill();
  }
})();
processChild.stdin.write(config.toString('utf8').trimEnd() + '\n');
function shutdown() {
  if (serve) processChild.stdin.write('{"op":"shutdown"}\n');
  killTimer ??= setTimeout(() => processChild.kill(), 5000);
}
const control = serve ? createInterface({input: process.stdin}) : null;
control?.on('line', line => { if (line === 'shutdown') shutdown(); });
const timer = setTimeout(shutdown, Number(time) * 1000);
let killTimer;
try {
  const result = await exited;
  await Promise.all([lines, errorLog]);
  process.exitCode = result.code ?? (result.signal ? 2 : 1);
} finally {
  clearTimeout(timer);
  clearTimeout(killTimer);
  control?.close();
  processChild.stdin.end();
}
