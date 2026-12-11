import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { runInNewContext } from 'node:vm';
import { test } from 'node:test';

const desktop=fs.readFileSync(new URL('../desktop.cjs',import.meta.url),'utf8');

function launcher(args){
  const profiles=new Map([
    ['userData','C:/Users/Test/AppData/Roaming/kvalah'],
    ['appData','C:/Users/Test/AppData/Roaming'],
    ['desktop','C:/Users/Test/Desktop'],
  ]);
  const links=[];
  let singleton;
  let appId;
  const app={
    commandLine:{getSwitchValue:()=>'',appendSwitch(){}},
    setName(){},
    getPath:name=>profiles.get(name),
    setPath:(name,value)=>profiles.set(name,value),
    setAppUserModelId:value=>{appId=value;},
    requestSingleInstanceLock:()=>{singleton=profiles.get('userData');return false;},
    on(){},
    quit(){},
  };
  const require=name=>{
    if(name==='electron')return {app,shell:{writeShortcutLink:(file,operation,options)=>{
      assert.equal(operation,'create');
      links.push({file,...options});return true;
    }}};
    if(name==='node:path')return path.win32;
    if(name==='node:fs')return {mkdirSync(){},readFileSync(){throw Error('empty profile');}};
    return {};
  };
  runInNewContext(desktop+'\nshortcuts();',{
    require,__dirname:'C:/Kvalah',
    process:{argv:['C:/Kvalah/kvalah.exe',...args],platform:'win32',env:{},execPath:'C:/Kvalah/kvalah.exe'},
  });
  return {appId,links,singleton};
}

test('Storage has its own singleton and Windows shortcuts restore the chosen mode',()=>{
  const normal=launcher([]);
  const preview=launcher(['--rust-storage']);
  assert.equal(preview.singleton,path.win32.join(normal.singleton,'rust-storage-shell'));
  assert.equal(normal.appId,'kvalah.Desktop');
  assert.equal(preview.appId,'kvalah.Desktop.RustStorage');
  assert.equal(normal.links.length,2);
  assert.equal(preview.links.length,2);
  for(const link of normal.links){
    assert.equal(path.win32.basename(link.file),'kvalah.lnk');
    assert.equal(link.args,'');
  }
  for(const link of preview.links){
    assert.equal(path.win32.basename(link.file),'kvalah Rust Storage.lnk');
    assert.equal(link.args,'--rust-storage');
    assert.equal(link.appUserModelId,preview.appId);
  }
});
