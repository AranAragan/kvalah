import assert from 'node:assert/strict';
import {once} from 'node:events';
import net from 'node:net';
import {createInterface} from 'node:readline';
import {setTimeout as sleep} from 'node:timers/promises';

export function traceLine(line) {
  try {
    const event = JSON.parse(line);
    return ['offload_authority', 'preparation_admission'].includes(event.event) ? [event] : [];
  } catch {
    return [];
  }
}

export async function waitForProductAdmission(app, authorization, attempts, budgetMs = 360_000) {
  const {endpoint, deviceToken} = authorization.offloadIpc;
  const socket = net.createConnection(endpoint);
  const lines = createInterface({input:socket, crlfDelay:Infinity});
  const frames = lines[Symbol.asyncIterator]();
  const write = frame => socket.write(JSON.stringify(frame) + '\n');
  const receive = async () => {
    let timer;
    try {
      const value = await Promise.race([frames.next(), new Promise((_, reject) => {
        timer = setTimeout(() => reject(Error('Admission reply deadline expired')), 4500);
      })]);
      if (value.done) throw Error('Admission peer closed');
      return JSON.parse(value.value);
    } finally {
      clearTimeout(timer);
    }
  };
  try {
    await once(socket, 'connect');
    write({type:'hello', protocol:1, scope:'device', token:deviceToken});
    assert.equal((await receive()).type, 'welcome');
    const deadline = performance.now() + budgetMs;
    let id = 0;
    do {
      write({type:'call', id:++id, method:'lease', args:{ttlMs:2000}, timeoutMs:3500});
      const response = await receive();
      assert.equal(response.id, id);
      const log = app.log().split('\n').flatMap(traceLine);
      const memory = log.filter(event => event.event === 'preparation_admission').at(-1)?.memory;
      const reason = response.ok ? null : log.filter(event => event.event === 'offload_authority').at(-1)?.reason;
      attempts.push({elapsedMs:Math.round(budgetMs + performance.now() - deadline),
        allowed:response.ok, code:response.error?.code ?? null, reason:reason ?? null, memory});
      if (response.ok) {
        write({type:'call', id:++id, method:'release', args:{lease:response.result.lease}, timeoutMs:3500});
        const ended = await receive();
        assert.equal(ended.id, id);
        assert.equal(ended.result?.end, 'released');
        return true;
      }
      if (reason !== 'UserActive' || performance.now() + 15_000 > deadline) break;
      await sleep(15_000);
    } while (performance.now() < deadline);
    return false;
  } finally {
    lines.close();
    socket.destroy();
  }
}
