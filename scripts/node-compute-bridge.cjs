'use strict';

// One-time Windows DPAPI adapter for a closed, explicitly selected Compute v2
// profile. The Rust service owns both the migration and its signed authority.
const { app, dialog, safeStorage } = require('electron');
const { spawn } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const [source, approval] = process.argv.slice(2);
const digest = /^[a-f0-9]{64}$/;
const bin = path.resolve(__dirname, '..', '..', 'kvalah-desktop.exe');

function readJson(file, maximum) {
  const descriptor = fs.openSync(file, 'r');
  try {
    const stat = fs.fstatSync(descriptor);
    if (!stat.isFile() || stat.size > maximum) throw Error('Invalid profile file');
    const data = Buffer.alloc(maximum + 1);
    let used = 0;
    while (used < data.length) {
      const count = fs.readSync(descriptor, data, used, data.length - used, null);
      if (!count) break;
      used += count;
    }
    if (used > maximum) throw Error('Profile file exceeds its limit');
    return JSON.parse(data.subarray(0, used).toString('utf8'));
  } finally { fs.closeSync(descriptor); }
}

function call(args, frame) {
  return new Promise((resolve, reject) => {
    const child = spawn(bin, args, { windowsHide: true, stdio: ['pipe', 'pipe', 'ignore'] });
    const output = [];
    let size = 0;
    const timeout = setTimeout(() => child.kill(), 45000);
    child.once('error', () => { clearTimeout(timeout); reject(Error('Service unavailable')); });
    child.stdin.on('error', () => {});
    child.stdout.on('data', chunk => {
      size += chunk.length;
      if (size > 16384) { child.kill(); return; }
      output.push(chunk);
    });
    child.once('close', code => {
      clearTimeout(timeout);
      frame?.fill(0);
      if (code !== 0 || size > 16384) { reject(Error('Service refused migration')); return; }
      resolve(Buffer.concat(output).toString('utf8'));
    });
    if (frame) {
      const header = Buffer.alloc(4);
      header.writeUInt32BE(frame.length);
      child.stdin.write(header);
      child.stdin.end(frame, () => frame.fill(0));
    } else {
      child.stdin.end();
    }
  });
}

let scratch;
let setupError = false;
function finish(code) {
  if (scratch) {
    try { fs.rmSync(scratch, {recursive:true,force:true}); } catch {}
  }
  app.exit(code);
}
if (process.platform !== 'win32' || !source || !path.isAbsolute(source) || !digest.test(approval || '')) {
  app.exit(2);
} else {
  try {
    // Use the original Chromium DPAPI-wrapped AES key if present. Chromium
    // writes only to this private disposable directory. The old userData is
    // never opened by Chromium and no plaintext key is written to either disk.
    scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'kvalah-node-bridge-'));
    const localState = path.join(source, 'Local State');
    if (fs.existsSync(localState)) {
      const key = readJson(localState, 16 << 20)?.os_crypt?.encrypted_key;
      if (typeof key === 'string') {
        if (key.length > 4096 || !/^[A-Za-z0-9+/]+={0,2}$/.test(key)) throw Error('Invalid protected key');
        fs.writeFileSync(path.join(scratch, 'Local State'), JSON.stringify({os_crypt:{encrypted_key:key}}), {flag:'wx'});
      }
    }
    app.setName('kvalah');
    app.setPath('userData', scratch);
    app.setPath('sessionData', scratch);
    app.setPath('crashDumps', scratch);
    app.setAppUserModelId('kvalah.Desktop.NodeBridge');
  } catch {
    setupError = true;
  }
  app.whenReady().then(async () => {
    try {
      if (setupError) throw Error('Credential preparation unavailable');
      const plan = JSON.parse(await call(['--node-compute-profile-plan', source]));
      if (plan.format !== 'kvalah-node-compute-profile/1' || plan.plan !== approval
          || !['ready_for_bridge', 'staged'].includes(plan.phase)
          || typeof plan.device !== 'string' || typeof plan.project !== 'string'
          || typeof plan.endpoint !== 'string' || !digest.test(plan.pin || '')) {
        throw Error('Plan no longer applies');
      }
      const answer = await dialog.showMessageBox({
        type:'question',title:'Kvalah',defaultId:1,cancelId:1,
        buttons:['Перенести','Отмена'],
        message:'Перенести регистрацию Compute v2?',
        detail:[
          'Координатор ' + plan.endpoint,
          'Сохранятся регистрация, ограничения и учтённый расход. Для передачи данных потребуется отдельное согласие.',
        ].join('\n'),
      });
      if (answer.response !== 0) { finish(3); return; }
      if (!safeStorage.isEncryptionAvailable()) throw Error('DPAPI unavailable');
      const identity = readJson(path.join(source, 'data', 'compute-v2', 'identity', 'identity.json'), 8192);
      if (identity.version !== 1 || identity.device_id !== plan.device || identity.sealed !== true
          || typeof identity.public_key !== 'string' || typeof identity.private_key !== 'string') {
        throw Error('Protected identity differs from plan');
      }
      const frame = Buffer.from(JSON.stringify({
        device:identity.device_id,public_key:identity.public_key,
        pkcs8:safeStorage.decryptString(Buffer.from(identity.private_key, 'base64')),
      }));
      await call(['--import-node-compute-profile', source, approval], frame);
      finish(0);
    } catch {
      await dialog.showMessageBox({
        type:'warning',title:'Kvalah',buttons:['Закрыть'],defaultId:0,
        message:'Перенос регистрации остановлен.',
        detail:'Закройте старый Worker, завершите незакрытые доставки и снова выберите папку профиля. Проверьте согласованный адрес координатора и доступ к системному ключу.',
      });
      finish(2);
    }
  });
}
