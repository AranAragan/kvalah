import { isDeepStrictEqual as equal } from 'node:util';

function numericShape(a, b, tolerances, path = '') {
  if (equal(a, b)) return true;
  if (typeof a === 'number' && typeof b === 'number' && Object.hasOwn(tolerances, path)) {
    const tolerance = tolerances[path];
    return Number.isFinite(a) && Number.isFinite(b) && Number.isFinite(tolerance) &&
           tolerance >= 0 && Math.abs(a - b) <= tolerance;
  }
  if (!a || !b || typeof a !== 'object' || typeof b !== 'object' || Array.isArray(a) !== Array.isArray(b)) return false;
  const keys = Object.keys(a);
  return keys.length === Object.keys(b).length && keys.every(key => {
    const encoded = key.replaceAll('~', '~0').replaceAll('/', '~1');
    return Object.hasOwn(b, key) && numericShape(a[key], b[key], tolerances, path + '/' + encoded);
  });
}

function lanes(events, key) {
  if (!Array.isArray(events)) return null;
  const grouped = new Map();
  for (const event of events) {
    const id = event?.[key];
    if (typeof id !== 'string' || !id.length) return null;
    const lane = grouped.get(id) ?? [];
    lane.push(event);
    grouped.set(id, lane);
  }
  return grouped;
}

export function compareCase(fixture, expected, actual) {
  if (!expected) return 'BLOCKED';
  if (!actual) return 'NOT_RUN';
  if (equal(expected, actual)) return 'EXACT_MATCH';
  if (fixture.signed) return 'SECURITY_DIVERGENCE';
  if (fixture.expected_difference?.reason && equal(actual, fixture.expected_difference.candidate)) {
    return 'EXPECTED_DIFFERENCE';
  }
  if (!expected.ok || !actual.ok) return 'UNEXPECTED_DIFFERENCE';
  if (fixture.compare === 'numeric' && numericShape(expected.value, actual.value, fixture.numeric_paths ?? {})) {
    return 'NUMERIC_MATCH';
  }
  if (fixture.compare === 'semantic_events') {
    const a = lanes(expected.value, fixture.event_lane), b = lanes(actual.value, fixture.event_lane);
    if (a && b && equal(a,b)) return 'EXPECTED_DIFFERENCE';
  }
  return 'UNEXPECTED_DIFFERENCE';
}

export const accepted = new Set(['EXACT_MATCH','NUMERIC_MATCH','EXPECTED_DIFFERENCE']);

export function compareSuite(cases, expected, actual) {
  const indexed = input => {
    const map = new Map();
    for (const { id, outcome } of input) {
      if (map.has(id)) throw Error('Duplicate observation ' + id);
      map.set(id, outcome);
    }
    return map;
  };
  const oracle = indexed(expected), candidate = indexed(actual);
  const ids = new Set(cases.map(c => c.id));
  if (ids.size !== cases.length || [...oracle.keys(), ...candidate.keys()].some(id => !ids.has(id))) {
    throw Error('Fixture coverage does not match observation IDs');
  }
  return cases.map(c => {
    const a = oracle.get(c.id), b = candidate.get(c.id);
    const classification = compareCase(c, a, b);
    return { id:c.id, operation:c.op, comparator:c.compare, classification,
      ...(classification === 'EXPECTED_DIFFERENCE' ? { reason:c.expected_difference?.reason ?? 'independent lane interleaving' } : {}),
      ...(classification === 'EXACT_MATCH' ? {} : { expected:a ?? null, actual:b ?? null }) };
  });
}
