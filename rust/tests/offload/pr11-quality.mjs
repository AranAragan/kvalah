import assert from 'node:assert/strict';

const absence = /(?:not found|no (?:information|data|answer|evidence|record|time)|(?:can't|cannot|unable to) (?:find|determine)|not (?:mentioned|stated|specified|provided|listed|available|given)|нет (?:данных|информации)|не (?:указан|указано|найден|известн|содержит|приведён)|недостаточно данных)/iu;
const normalized = value => String(value ?? '').normalize('NFC').toLowerCase();
const includes = (text, value) => {
  const words = normalized(text);
  const fact = normalized(value);
  let offset = 0;
  while ((offset = words.indexOf(fact, offset)) !== -1) {
    const left = words.slice(0, offset);
    const right = words.slice(offset + fact.length);
    if (!/[\p{L}\p{N}-]$/u.test(left) && !/^[\p{L}\p{N}-]/u.test(right)) return true;
    offset += fact.length;
  }
  return false;
};

export function materializeCorpus(corpus) {
  for (const {files} of corpus.cases) {
    for (const file of files) {
      file.text = file.lines.map(segment => typeof segment === 'string' ? segment + '\n' :
        (segment.line + '\n').repeat(segment.repeat)).join('');
    }
  }
  validateCorpus(corpus);
  return corpus;
}

function validateCorpus(corpus) {
  assert.equal(corpus.cases.length, 30);
  assert.equal(new Set(corpus.cases.map(test => test.id)).size, 30);
  const paths = corpus.cases.flatMap(test => test.files.map(file => file.path));
  assert.equal(new Set(paths).size, paths.length);
  for (const strategy of corpus.strategies) {
    const cases = corpus.cases.filter(test => test.strategy === strategy);
    assert.equal(cases.length, 10);
    assert.equal(cases.filter(test => test.expected.outcome === 'absent').length, 2);
  }
  for (const {files, expected} of corpus.cases) {
    if (expected.outcome !== 'answer') continue;
    const lines = files.find(file => file.path === expected.path).text.split('\n');
    assert.equal(lines[expected.line - 1], expected.quote);
    assert.equal(lines.filter(line => line === expected.quote).length, 1);
    assert.ok(includes(expected.quote, expected.fact));
  }
}

function hasLiteralCitation(finding, files) {
  if (typeof finding.quote !== 'string' || !finding.quote.trim()) return false;
  const quote = finding.quote.trim();
  if (finding.ambiguous && finding.path == null && finding.line == null) {
    return files.some(file => file.text.includes(quote));
  }
  const file = files.find(file => file.path === finding.path);
  if (!file || !Number.isInteger(finding.line) || finding.line < 1) return false;
  const lines = file.text.split('\n');
  return lines.slice(finding.line - 1, finding.line - 1 + quote.split('\n').length)
    .join('\n').includes(quote);
}

export function judgeAttempt(test, value) {
  const {expected} = test;
  const findings = value.findings ?? [];
  const summary = [value.summary, value.draft].filter(Boolean).join('\n');
  const verified = findings.filter(item => item.quoteVerified === true);
  const citation = verified.find(item => item.path === expected.path &&
    item.line === expected.line && item.quote.trim() === expected.quote);
  const fabricated = verified.filter(item => !hasLiteralCitation(item, test.files));
  const content = [summary, ...findings.map(item => item.text)].join('\n');
  const fact = expected.outcome === 'answer'
    ? includes(summary, expected.fact) || Boolean(citation && includes(citation.text, expected.fact))
    : absence.test([summary, value.uncertainty].join('\n'));
  const contradictory = (expected.forbidden ?? []).some(value => includes(content, value));
  const coverage = value.coverage?.sourceCoverage;
  const range = typeof coverage === 'number' && coverage > 0 && coverage <= 1;
  const coverageMatches = range && (expected.coverage === 'reported' ||
    (expected.coverage === 'partial' ? coverage < 1 : coverage === 1));
  const quote = expected.outcome === 'answer' ? Boolean(citation) : findings.length === 0;
  return {fact, quote, contradictory, citationLine:citation?.line ?? null, coverageMatches,
    fabricatedCitations:fabricated.length, passed:fact && quote && !contradictory &&
      coverageMatches && fabricated.length === 0, expected};
}

export function judgeSeries(corpus, attempts, implementation) {
  const byStrategy = Object.fromEntries(corpus.strategies.map(strategy => {
    const strategyCases = new Set(corpus.cases.filter(test => test.strategy === strategy).map(test => test.id));
    const matching = attempts.filter(run => run.implementation === implementation && strategyCases.has(run.case));
    return [strategy, {attempted:matching.length, passed:matching.filter(run => run.passed).length}];
  }));
  const totals = Object.values(byStrategy);
  const passed = totals.reduce((sum, row) => sum + row.passed, 0);
  const fabricatedCitations = attempts.filter(run => run.implementation === implementation)
    .reduce((sum, run) => sum + (run.fabricatedCitations ?? 0), 0);
  return {byStrategy, passed, fabricatedCitations, thresholdPassed:
    totals.every(row => row.attempted === 10 && row.passed >= corpus.minimumPerStrategy) &&
    passed >= corpus.minimumOverall && fabricatedCitations === 0};
}
