import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import {rememberResult,repeatBlocked} from '../../../agent-state.mjs';
import {tempDir} from '../../../test/helpers.mjs';
import {openNativeDesktop} from '../../desktop/backend.mjs';

const [exe,output]=process.argv.slice(2);
const binary=await fs.realpath(exe);
const lab=await tempDir('kvalah-journal-');
const workspace=path.join(lab,'workspace');
const profile=path.join(lab,'data');
await fs.mkdir(workspace);
await fs.mkdir(profile);
await fs.writeFile(path.join(profile,'.kvalah-desktop-lab'),'kvalah-desktop-lab/1');
const native=await openNativeDesktop(profile,{KVALAH_TEST_ROOT:lab,KVALAH_RUST_DESKTOP_BINARY:binary});
const modes=[undefined,native];
const states=modes.map(()=>({taskMemory:[{key:'old',futureField:'сохранить'}]}));
const call=(name,args)=>({function:{name,arguments:args}});
const previous=call('read_file',{path:'Файл.txt'});
let records=0;
async function record(tool,result){
  for(const [i,backend] of modes.entries())await rememberResult(states[i],tool,workspace,result,backend);
  const normalized=states.map(s=>({...s,taskMemory:s.taskMemory.map(({time,...entry})=>entry)}));
  assert.deepEqual(normalized[1],normalized[0]);
  records++;
}
async function blocked(expected){
  for(const [i,backend] of modes.entries())assert.equal(await repeatBlocked(states[i],previous,workspace,backend),expected);
}

try{
  await record(previous,{error:'missing'});
  await blocked(false);
  assert.equal(states[1].taskMemory[0].futureField,'сохранить');
  await record(previous,{error:'missing'});
  await blocked(true);
  await record(call('write_file',{path:'draft.txt'}),{unchanged:true});
  await blocked(true);
  await record(call('write_file',{path:'draft.txt'}),{saved:'draft.txt'});
  await blocked(false);
  await record(call('run_shell',{command:'git --version'}),{exitCode:0,output:'fixture version'});
  assert.equal(states[1].environmentFacts['git --version'].available,true);
  for(let i=0;i<35;i++)await record(call('read_file',{path:'fixture-'+i}),{content:'ok'});
  assert.equal(states[1].taskMemory.length,32);
  await fs.writeFile(output,JSON.stringify({status:'PASS',records,retained:32,
    epoch_after_change:states[1].taskEpoch,legacy_field:true,two_failures_blocked:true,
    unchanged_edit_preserved_epoch:true,successful_edit_reset_block:true,environment_facts:true},null,2)+'\n');
  console.log('PASS task journal, failure threshold, edits, version facts and retention');
}finally{
  await native.close();
  await fs.rm(lab,{recursive:true,force:true,maxRetries:3});
}
