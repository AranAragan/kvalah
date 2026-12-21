// Check shipped JavaScript as well as the repository's build and test scripts.
import {spawnSync} from 'node:child_process';
import fs from 'node:fs';
import applicationFiles from '../packaging/electron/application-files.cjs';

const isJavaScript=file=>/\.(mjs|cjs|js)$/.test(file);
const includes=applicationFiles.filter(pattern=>!pattern.startsWith('!'));
const excludes=applicationFiles.filter(pattern=>pattern.startsWith('!')).map(pattern=>pattern.slice(1));
const shipped=new Set(fs.globSync(includes,{withFileTypes:false,exclude:excludes}).map(file=>file.replaceAll('\\','/'))
  .filter(file=>isJavaScript(file)&&fs.statSync(file).isFile()));
const needed=['rust/desktop/backend.mjs','rust/desktop/ownership.mjs','offload/compute/model-deadline.mjs'];
const expected=new Set([...needed,...includes.filter(file=>isJavaScript(file)&&!/[*?{}\[\]]/.test(file))]);
const missing=[...expected].filter(file=>!shipped.has(file));
if(missing.length){
  console.error('Packaged source is missing from syntax coverage: '+missing.join(', '));
  process.exit(1);
}
const toolFiles=fs.globSync(['electron-builder.cjs','test/*','scripts/*']).filter(isJavaScript);
const files=[...new Set([...shipped,...toolFiles])].sort();
let failed=0;
for(const file of files){
  const r=spawnSync(process.execPath,['--check',file],{encoding:'utf8'});
  if(r.status!==0){failed++;process.stderr.write(file+'\n'+(r.stderr||r.error?.message||r.signal)+'\n');}
}
console.log(`node --check: ${files.length-failed}/${files.length} ok`);
process.exit(failed?1:0);
