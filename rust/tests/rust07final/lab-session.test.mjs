import assert from 'node:assert/strict';
import { once } from 'node:events';
import { PassThrough } from 'node:stream';
import test from 'node:test';
import { labSession, PHYSICAL_LAN } from './lab-session.mjs';

test('physical control outlives its coordinator without changing the rebind deadline', () => {
  assert.equal(PHYSICAL_LAN.rebindMs, 30_000);
  assert.ok(PHYSICAL_LAN.workerMs > PHYSICAL_LAN.coordinatorMs + PHYSICAL_LAN.sshShutdownMs);
  assert.ok(PHYSICAL_LAN.coordinatorMs > 2 * PHYSICAL_LAN.engineMs + 4 * PHYSICAL_LAN.generationMs);
});

test('silence cancels owned work while the transport remains open', { timeout: 2_000 }, async () => {
  const input = new PassThrough();
  const control = labSession(input, { silenceMs: 40, lifetimeMs: 1_500 });
  await once(control.signal, 'abort');
  assert.equal(control.signal.reason.message, 'heartbeat_expired');
  assert.equal(input.destroyed, false);
  input.destroy();
});

test('disconnect cancels immediately and publishes its reason only once', { timeout: 2_000 }, async () => {
  const input = new PassThrough();
  const control = labSession(input, { silenceMs: 1_000 });
  const stopped = once(control.signal, 'abort');
  input.end();
  await stopped;
  control.stop('duplicate');
  assert.equal(control.signal.reason.message, 'control_closed');
});

test('heartbeats cannot extend the absolute session lifetime', { timeout: 2_000 }, async () => {
  const input = new PassThrough();
  const control = labSession(input, { silenceMs: 1_000, lifetimeMs: 100 });
  const pulse = setInterval(() => input.write('heartbeat\n'), 10);
  try {
    await once(control.signal, 'abort');
    assert.equal(control.signal.reason.message, 'session_expired');
  } finally {
    clearInterval(pulse);
    input.destroy();
  }
});
