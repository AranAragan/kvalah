export const DEFAULT_RESPONSE_MINUTES = 10;
export const MAX_RESPONSE_MINUTES = 1440;

export function validResponseMinutes(value) {
  return Number.isInteger(value) && value >= 1 && value <= MAX_RESPONSE_MINUTES;
}

const realClock = {
  now: () => performance.now(),
  schedule: (fn, ms) => setTimeout(fn, ms),
  clear: timer => clearTimeout(timer),
};

export function modelError(code, message, cause) {
  const error = new Error(message, {cause});
  error.code = code;
  if (code === 'MODEL_TIMEOUT' || code === 'MODEL_CANCELLED') error.fatal = true;
  return error;
}

// The clock is owned by a single generation. Discovery, scheduling, tool work
// and human approvals execute outside this scope.
export function responseDeadline(minutes, caller, clock = realClock) {
  if (!validResponseMinutes(minutes)) throw RangeError('Invalid model response timeout');
  const end = clock.now() + minutes * 60000;
  const controller = new AbortController();
  const timeout = modelError('MODEL_TIMEOUT', 'Model response timed out after ' + minutes + ' min');
  timeout.minutes = minutes;
  const manual = () => modelError('MODEL_CANCELLED', 'Model generation cancelled', caller?.reason);
  const cancel = () => controller.abort(manual());
  caller?.addEventListener('abort', cancel, {once:true});
  if (caller?.aborted) cancel();
  const timer = clock.schedule(() => controller.abort(timeout), Math.max(0, end - clock.now()));
  timer?.unref?.();
  return {
    signal:controller.signal,
    remainingMs:() => Math.max(0, Math.ceil(end - clock.now())),
    check() {
      if (caller?.aborted) throw manual();
      if (clock.now() >= end) controller.abort(timeout);
      controller.signal.throwIfAborted();
    },
    close() {
      clock.clear(timer);
      caller?.removeEventListener('abort', cancel);
      controller.abort();
    },
  };
}

export function timedProvider(provider, {getMinutes = () => DEFAULT_RESPONSE_MINUTES, clock} = {}) {
  const generate = provider.chat.bind(provider);
  return {...provider, async *chat(input) {
    const minutes = input.responseTimeoutMinutes === undefined ? getMinutes() : input.responseTimeoutMinutes;
    const deadline = responseDeadline(minutes, input.signal, clock);
    try {
      deadline.check();
      for await (const event of generate({...input, signal:deadline.signal, remainingMs:deadline.remainingMs})) {
        deadline.check();
        yield event;
      }
      deadline.check();
    } catch (error) {
      deadline.check();
      throw error;
    } finally {
      deadline.close();
    }
  }};
}
