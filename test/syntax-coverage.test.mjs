import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {test} from 'node:test';

const launcher=new URL('../scripts/check-syntax.mjs',import.meta.url);
const fileList=new URL('../packaging/electron/application-files.cjs',import.meta.url);
const desktopModules=['rust/desktop/backend.mjs','rust/desktop/ownership.mjs'];

function fixture(t){
  const cwd=fs.mkdtempSync(path.join(os.tmpdir(),'kvalah-syntax-'));
  t.after(()=>fs.rmSync(cwd,{force:true,recursive:true}));
  for(const name of ['public','test','scripts','packaging/electron','compute/protocol','compute/coordinator',
    'compute/worker','compute/governor','compute/datasets','compute/fusion','offload/compute','rust/desktop']){
    fs.mkdirSync(path.join(cwd,name),{recursive:true});
  }
  fs.copyFileSync(launcher,path.join(cwd,'scripts','check-syntax.mjs'));
  if(fs.existsSync(fileList))fs.copyFileSync(fileList,path.join(cwd,'packaging','electron','application-files.cjs'));
  for(const name of [...desktopModules,'offload/compute/model-deadline.mjs']){
    fs.writeFileSync(path.join(cwd,name),'export const value=1;\n');
  }
  return {cwd,run:()=>spawnSync(process.execPath,['scripts/check-syntax.mjs'],{cwd,encoding:'utf8'})};
}

test('syntax check rejects a syntax error in either packaged Rust Desktop module',t=>{
  const {cwd,run}=fixture(t);
  assert.equal(run().status,0);
  for(const name of desktopModules){
    fs.writeFileSync(path.join(cwd,name),'export const =;\n');
    const result=run();
    assert.equal(result.status,1,result.stdout+result.stderr);
    assert.ok(result.stderr.replaceAll('\\','/').includes(name),result.stderr);
    fs.writeFileSync(path.join(cwd,name),'export const value=1;\n');
  }
});

test('syntax check detects a required module dropped from the package file list',t=>{
  const {cwd,run}=fixture(t);
  const file=path.join(cwd,'packaging','electron','application-files.cjs');
  fs.writeFileSync(file,"module.exports=['*.mjs','rust/desktop/backend.mjs'];\n");
  const result=run();
  assert.equal(result.status,1,result.stdout+result.stderr);
  assert.match(result.stderr,/Packaged source is missing.*rust\/desktop\/ownership\.mjs/);
});
