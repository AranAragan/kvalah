import {generation} from "./session-readiness.mjs";

const windows = ["before", "before-repeat", "under-load", "after"];
const inputActions = new Set(["edit", "panel", "scroll"]);
const finite = value => typeof value === "number" && Number.isFinite(value) && value >= 0;
const pid = value => Number.isSafeInteger(value) && value > 0;
const ordered = values => values.every((value, index) => finite(value) && (!index || values[index - 1] <= value));
const session = value => typeof value === "string" && value.length > 0;
const p95 = values => values.toSorted((left, right) => left - right)[Math.ceil(values.length * 0.95) - 1];

function fitsScoringInterval(event, span, clockError) {
  return event.ingress_ms - clockError >= span?.start_ms &&
    event.render_ms + clockError <= span?.end_ms;
}

export function scoringCoverage(events, spans, clockError) {
  if (!finite(clockError) || !Array.isArray(events) || !Array.isArray(spans)) {
    return null;
  }
  const eligible = events.filter(event => ordered([event?.ingress_ms, event?.render_ms]));
  return {
    scheduled: events.length,
    valid_intervals: eligible.length,
    contained: eligible.filter(event =>
      spans.some(span => fitsScoringInterval(event, span, clockError))).length,
  };
}

// Both clocks must come from the observed window and supervised workload. A
// software render callback does not attest compositor presentation.
export function assessUiEvidence(document) {
  const problems = [];
  const fail = (field, reason) => problems.push({field, reason});
  if (!pid(document?.window_pid) || !generation(document?.generation) || !session(document?.session)) {
    fail("window", "window PID, generation and session are required");
  }
  const work = document?.work;
  const spans = work?.kernel_intervals;
  const orderedSpans = Array.isArray(spans) && spans.length > 0 && spans.every((span,index) =>
    ordered([span?.start_ms,span?.end_ms]) && span.start_ms < span.end_ms &&
    (index===0 || spans[index-1].end_ms <= span.start_ms));
  if (!pid(work?.pid) || work.pid === document?.window_pid || work.generation !== document?.generation ||
    work.session !== document?.session || !orderedSpans) {
    fail("work", "signed scoring intervals for this session are required");
  }
  const observations = Array.isArray(document?.windows) ? document.windows : [];
  const metrics = {};
  let previousEnd = 0;
  for (const state of windows) {
    const matches = observations.filter(row => row?.state === state);
    const observation = matches[0];
    if (matches.length !== 1 || !finite(observation.start_ms) || observation.start_ms < previousEnd ||
      observation.duration_ms !== 10_000 || observation.step_ms !== 250 ||
      !finite(observation.clock_error_ms) || !Array.isArray(observation.events) ||
      observation.events.length < 32 || observation.events.length > 40 ||
      observation.scheduled_events !== observation.events.length) {
      fail(state, "one ordered 10 s window, 250 ms step, and at least 32 recorded events are required");
      continue;
    }
    previousEnd = observation.start_ms + observation.duration_ms;
    if (orderedSpans && ((state === "before" || state === "before-repeat")
      ? previousEnd + observation.clock_error_ms > spans[0].start_ms
      : state === "after" && observation.start_ms - observation.clock_error_ms < spans.at(-1).end_ms)) {
      fail(state, "baseline or recovery window overlaps measured scoring");
    }
    const actions = new Set();
    for (const [index, event] of observation.events.entries()) {
      const field = state + ".events[" + index + "]";
      if (event?.pid !== document.window_pid || event.generation !== document.generation ||
        event.session !== document.session || !inputActions.has(event.action) || event.lost !== false ||
        event.seq !== index || event.scheduled_ms !== observation.start_ms + index * observation.step_ms ||
        !ordered([event.scheduled_ms, event.ingress_ms, event.handler_ms, event.dom_ms, event.render_ms]) ||
        event.render_observation !== "presentation_feedback" || event.render_ms >= previousEnd) {
        fail(field, "input, Dioxus handler, DOM and compositor timing must belong to the same event");
        continue;
      }
      if (state === "under-load" && (!orderedSpans ||
        !spans.some(span => fitsScoringInterval(event, span, observation.clock_error_ms)))) {
        fail(field, "no measured overlap with CUDA scoring");
        continue;
      }
      actions.add(event.action);
    }
    if ([...inputActions].some(action => !actions.has(action))) fail(state, "edit, panel and scroll are required");
    if (problems.some(problem => problem.field.startsWith(state + ".") || problem.field === state)) continue;
    metrics[state] = {
      loop: p95(observation.events.map(event => event.ingress_ms - event.scheduled_ms)),
      render: p95(observation.events.map(event => event.render_ms - event.dom_ms)),
      dom: p95(observation.events.map(event => event.dom_ms - event.ingress_ms)),
    };
  }
  if (observations.length !== windows.length) fail("windows", "unexpected or duplicate window");

  const stop = document?.stop_probe;
  if (!pid(stop?.pid) || !generation(stop?.generation) || stop.generation === document?.generation ||
    !session(stop.session) || stop.session === document?.session || stop.action !== "stop" ||
    stop.dispatched !== true || stop.ack_generation !== stop.generation || stop.result_commits !== 0 ||
    stop.render_observation !== "presentation_feedback" ||
    !ordered([stop.ingress_ms, stop.handler_ms, stop.dom_ms, stop.render_ms]) ||
    !ordered([stop.handler_ms, stop.ack_ms, stop.terminal_ms, stop.quiescent_ms, stop.release_ms])) {
    fail("stop_probe", "independent window event and matching native Stop, terminal and release are required");
  }

  const base = metrics.before;
  const repeat = metrics["before-repeat"];
  const load = metrics["under-load"];
  if (base && repeat && load) {
    const limits = {loop: Math.max(5, 0.1 * base.loop),
      render: Math.max(16.7, Math.abs(base.render - repeat.render)),
      dom: Math.max(5, 0.1 * base.dom, Math.abs(base.dom - repeat.dom))};
    for (const metric of Object.keys(limits)) {
      if (load[metric] - base[metric] > limits[metric]) fail("p95." + metric, "frozen p95 limit exceeded");
    }
  }
  const loadWindow = observations.find(row => row?.state === "under-load");
  return {
    accepted: problems.length === 0,
    problems,
    p95_ms: metrics,
    under_load_coverage: scoringCoverage(loadWindow?.events, work?.kernel_intervals,
      loadWindow?.clock_error_ms),
  };
}
