import { createInterface } from 'node:readline';

export const HEARTBEAT_INTERVAL_MS = 3_000;
export const PHYSICAL_LAN = Object.freeze({
  sshResponseMs: 28_000,
  sshShutdownMs: 22_000,
  engineMs: 75_000,
  generationMs: 45_000,
  rebindMs: 30_000,
  coordinatorMs: 500_000,
  workerMs: 560_000,
});

export function labSession(input, { silenceMs = 18_000, lifetimeMs = 180_000 } = {}) {
  const controller = new AbortController();
  const lines = createInterface({ input });
  let silence;
  const lifetime = setTimeout(() => stop('session_expired'), lifetimeMs);

  function stop(reason) {
    if (controller.signal.aborted) return;
    controller.abort(new Error(reason));
    clearTimeout(silence);
    clearTimeout(lifetime);
    lines.close();
  }

  function renew() {
    clearTimeout(silence);
    silence = setTimeout(() => stop('heartbeat_expired'), silenceMs);
  }

  lines.on('line', line => {
    if (line === 'heartbeat' && !controller.signal.aborted) renew();
  });
  lines.once('close', () => stop('control_closed'));
  input.once('error', () => stop('control_failed'));
  renew();
  return { lines, signal: controller.signal, stop };
}
