import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { runInNewContext } from 'node:vm';
import { test } from 'node:test';

const desktop=fs.readFileSync(new URL('../desktop.cjs',import.meta.url),'utf8');

function launcher(args,{executable,stat,language='en',native=false}={}){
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
    if(name==='node:fs')return {
      mkdirSync(){},
      readFileSync(file){
        if(path.win32.basename(file)==='language.json')return JSON.stringify({language,source:'user'});
        return fs.readFileSync(new URL('../public/i18n/'+path.win32.basename(file),import.meta.url),'utf8');
      },
      statSync:stat,
    };
    return {};
  };
  const binary=runInNewContext(desktop+(native?'\nnativeExecutable();':'\nshortcuts();'),{
    require,__dirname:'C:/Kvalah',
    process:{argv:['C:/Kvalah/kvalah.exe',...args],platform:'win32',env:{KVALAH_RUST_DESKTOP_BINARY:executable},execPath:'C:/Kvalah/kvalah.exe'},
  });
  return {appId,links,singleton,binary};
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

test('Native launcher distinguishes an unset path, a missing file and a denied runtime',()=>{
  const executable='C:/private-profile/fixture.exe';
  const fail=code=>()=>{throw Object.assign(Error(executable),{code});};
  assert.throws(()=>launcher([],{native:true}),{message:'Configure the Native Storage runtime with an absolute path.'});
  assert.throws(()=>launcher([],{native:true,executable,stat:fail('ENOENT')}),{message:'The Native Storage runtime file could not be found.'});
  assert.throws(()=>launcher([],{native:true,executable,stat:fail('ENOTDIR')}),{message:'The Native Storage runtime file could not be found.'});
  assert.throws(()=>launcher([],{native:true,executable,stat:fail('EACCES'),language:'ru'}),{message:'Нет доступа к исполняемому файлу Native Storage.'});
  assert.throws(()=>launcher([],{native:true,executable,stat:fail('EPERM')}),{message:'The Native Storage runtime file cannot be accessed.'});
  assert.equal(launcher([],{native:true,executable,stat:()=>({isFile:()=>true})}).binary,executable);
});
