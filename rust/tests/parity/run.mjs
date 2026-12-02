import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { accepted, compareSuite } from './compare.mjs';
import { ORACLE, TREE, BUILD, loadOracle, verifySource } from './oracle.mjs';

const casesPath = fileURLToPath(new URL('../fixtures/cases.json', import.meta.url));
const goldenPath = new URL('../fixtures/golden.json', import.meta.url);
const root = process.env.KVALAH_NODE_ORACLE_DIR || fileURLToPath(new URL('../../../', import.meta.url));
const raw = readFileSync(casesPath);
const cases = JSON.parse(raw);
const golden = JSON.parse(readFileSync(goldenPath));
const fixtures = createHash('sha256').update(raw).digest('hex');
if (golden.cases_sha256 !== fixtures || golden.oracle_commit !== ORACLE || golden.oracle_tree !== TREE || golden.oracle_build !== BUILD) {
  throw Error('Fixture integrity does not match the pinned golden manifest');
}
if (compareSuite(cases, golden.observations, golden.observations).some(r=>r.classification!=='EXACT_MATCH')) {
  throw Error('Golden manifest is incomplete');
}
const defaultCandidate = fileURLToPath(new URL(
  '../../target/release/kvalah-ctl' + (process.platform==='win32'?'.exe':''), import.meta.url));
function rust(binary) {
  const call = spawnSync(binary, ['candidate',casesPath], { encoding:'utf8', timeout:120000, maxBuffer:32<<20 });
  if (call.status!==0) throw Error('Candidate command failed: ' + (call.error?.message ?? call.stderr));
  return JSON.parse(call.stdout);
}
const [mode, operand, destination] = process.argv.slice(2);
let output;
switch (mode) {
  case 'integrity': output = { status:'PASS',cases:cases.length,fixture_sha256:fixtures,
    verified_source_files:verifySource(operand??root).files.length,oracle:ORACLE }; break;
  case 'oracle': output = (await loadOracle(operand??root)).observations(cases); break;
  case 'candidate': output = rust(operand??defaultCandidate); break;
  case 'offline':
  case 'replay': {
    const observations = mode === 'offline' ? JSON.parse(readFileSync(operand,'utf8')) : rust(operand??defaultCandidate);
    const oracle = mode === 'offline' ? golden.observations : (await loadOracle(root)).observations(cases);
    const oracleGate = compareSuite(cases,golden.observations,oracle).every(item=>item.classification==='EXACT_MATCH');
    const results = compareSuite(cases,oracle,observations);
    const counts = results.reduce((map,item)=>(map[item.classification]=(map[item.classification]??0)+1,map),{});
    output = {status:oracleGate&&results.every(item=>accepted.has(item.classification))?'PASS':'FAIL',
      mode,oracle_commit:ORACLE,oracle_tree:TREE,golden_fixture_sha256:fixtures,oracle_matches_golden:oracleGate,
      case_count:cases.length,counts,results};
    if (output.status==='FAIL') process.exitCode=1;
    break;
  }
  default: throw Error('Usage: node run.mjs integrity|oracle|candidate|replay|offline [root, binary or observations] [output]');
}
const serialized = JSON.stringify(output,null,2)+'\n';
if (destination) writeFileSync(destination,serialized);
console.log(Array.isArray(output)||!output.results ? serialized : JSON.stringify({...output,results:output.results.filter(item=>!accepted.has(item.classification))},null,2));
