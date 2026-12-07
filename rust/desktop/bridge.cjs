'use strict';

const { spawn } = require('node:child_process');
const path = require('node:path');
const { TextDecoder } = require('node:util');

const MAX_FRAME = 65536;
const METHODS = new Set(['ping', 'health', 'build', 'state', 'diagnostics', 'probe', 'test_tokenize']);
const fault = code => Object.assign(Error(code), { code });

class FrameDecoder {
  constructor() {
    this.header = Buffer.alloc(4);
    this.used = 0;
    this.body = null;
    this.utf8 = new TextDecoder('utf-8', { fatal: true });
  }

  push(chunk, emit) {
    for (let offset = 0; offset < chunk.length;) {
      const target = this.body ?? this.header;
      const n = Math.min(target.length - this.used, chunk.length - offset);
      chunk.copy(target, this.used, offset, offset + n);
      offset += n;
      this.used += n;
      if (this.used !== target.length) continue;
      this.used = 0;
      if (this.body === null) {
        const length = this.header.readUInt32BE();
        if (length === 0 || length > MAX_FRAME) throw fault('IPC_FRAME');
        this.body = Buffer.alloc(length);
      } else {
        const data = this.body;
        this.body = null;
        emit(JSON.parse(this.utf8.decode(data)));
      }
    }
  }
}

function frame(object) {
  const body = Buffer.from(JSON.stringify(object), 'utf8');
  if (body.length > MAX_FRAME) throw fault('IPC_FRAME');
  const header = Buffer.alloc(4);
  header.writeUInt32BE(body.length);
  return Buffer.concat([header, body]);
}

function childEnvironment() {
  const env = {};
  for (const key of ['SystemRoot', 'WINDIR', 'PATH', 'TEMP', 'TMP', 'TMPDIR', 'LANG', 'LC_ALL', 'HOME', 'USERPROFILE',
    'LOCALAPPDATA', 'USERNAME', 'PROCESSOR_ARCHITECTURE', 'PROCESSOR_ARCHITEW6432']) {
    if (process.env[key] !== undefined) env[key] = process.env[key];
  }
  env.CUDA_VISIBLE_DEVICES = '';
  return env;
}

class Bridge {
  constructor({ binary, python, pythonRoot, timeout = 3000 }) {
    if (!path.isAbsolute(binary) || (python && (!path.isAbsolute(python) || !path.isAbsolute(pythonRoot)))) throw fault('IPC_CONFIG');
    this.timeout = timeout;
    this.last = null;
    this.sequence = 0;
    this.pending = new Map();
    this.expired = new Set();
    this.ready = false;
    this.closed = false;
    this.decoder = new FrameDecoder();
    this.child = spawn(binary, python ? [python, pythonRoot] : [], {
      shell: false, windowsHide: true, cwd: path.dirname(binary), env: childEnvironment(),
      stdio: ['pipe', 'pipe', 'ignore']
    });
    this.exited = new Promise(resolve => this.child.once('close', resolve));
    const fail = () => this.fail('IPC_DISCONNECTED');
    this.child.once('error', fail);
    this.child.once('close', fail);
    this.child.stdin.on('error', fail);
    this.child.stdout.on('error', fail);
    this.child.stdout.on('end', fail);
    this.child.stdout.on('data', data => {
      try { this.decoder.push(data, msg => this.receive(msg)); }
      catch { this.fail('IPC_PROTOCOL'); }
    });
    this.handshake = this.send({ op: 'hello', scope: 'desktop.read' }).response.then(reply => {
      if (reply.scope !== 'desktop.read' || reply.protocol !== 1) throw fault('IPC_PROTOCOL');
      this.ready = true;
    });
    this.handshake.catch(() => this.fail('IPC_NOT_READY'));
  }

  fail(code) {
    if (this.closed) return;
    this.closed = true;
    this.ready = false;
    for (const slot of this.pending.values()) {
      clearTimeout(slot.timer);
      slot.reject(fault(code));
    }
    this.pending.clear();
    this.child.stdin.destroy();
    // EOF gives the daemon time to reap the owned Sidecar process tree.
    this.reapTimer = setTimeout(() => this.child.kill(), 1800);
    this.reapTimer.unref();
    this.exited.then(() => clearTimeout(this.reapTimer));
  }

  receive(msg) {
    if (msg?.version !== 1 || !Number.isSafeInteger(msg.id) || typeof msg.ok !== 'boolean' ||
        Object.keys(msg).sort().join(',') !== (msg.ok ? 'id,ok,result,version' : 'code,id,ok,version') ||
        (msg.ok ? !msg.result || typeof msg.result !== 'object' : typeof msg.code !== 'string')) {
      throw fault('IPC_PROTOCOL');
    }
    const slot = this.pending.get(msg.id);
    if (!slot) {
      if (this.expired.delete(msg.id)) return;
      throw fault('IPC_CORRELATION');
    }
    this.pending.delete(msg.id);
    clearTimeout(slot.timer);
    if (msg.ok) slot.resolve(msg.result);
    else slot.reject(fault(msg.code));
  }

  send(command, timeout = this.timeout) {
    if (this.closed) throw fault('IPC_DISCONNECTED');
    const control = ['cancel', 'shutdown'].includes(command.op);
    if (this.pending.size >= (control ? 18 : 16) || this.child.stdin.writableLength > MAX_FRAME) throw fault('QUEUE_FULL');
    const id = ++this.sequence;
    const bytes = frame({ version: 1, id, command });
    const response = new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        this.expired.add(id);
        reject(fault('IPC_TIMEOUT'));
        if (this.expired.size > 16) return this.fail('IPC_TIMEOUT');
        if (command.op === 'probe' || command.op === 'test_tokenize') {
          try { this.send({ op: 'cancel', target: id }).response.catch(() => {}); } catch {}
        }
      }, timeout);
      this.pending.set(id, { resolve, reject, timer });
      this.child.stdin.write(bytes);
    });
    return { id, response };
  }

  snapshot(code) {
    return { ...this.last, daemon_alive: false, ipc_ready: false, python_ready: false,
      compute_admission: 'not_evaluated', busy: false, stale: this.last !== null, reason: code };
  }

  async request(op, signal) {
    if (!METHODS.has(op)) throw fault('IPC_SCOPE');
    if (signal?.aborted) throw fault('CANCELLED');
    try {
      await this.handshake;
      if (signal?.aborted) throw fault('CANCELLED');
      const slow = ['probe','test_tokenize'].includes(op);
      const { id, response } = this.send({ op }, slow ? 30000 : this.timeout);
      const abort = () => {
        try { this.send({ op: 'cancel', target: id }).response.catch(() => {}); } catch {}
      };
      signal?.addEventListener('abort', abort, { once: true });
      try {
        const result = await response;
        if (['health','state','diagnostics'].includes(op)) this.last = result;
        return result;
      } finally { signal?.removeEventListener('abort', abort); }
    } catch (err) {
      if (op === 'state' && (!this.ready || this.closed)) return this.snapshot(err.code);
      throw err;
    }
  }

  async close() {
    if (!this.closed) {
      try { await this.send({ op: 'shutdown' }, 500).response; } catch {}
      this.fail('IPC_DISCONNECTED');
    }
    await this.exited;
  }
}

module.exports = { Bridge, FrameDecoder, frame, METHODS };

