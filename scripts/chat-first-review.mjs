import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import http from 'node:http';
import {once} from 'node:events';
import {pathToFileURL} from 'node:url';
import {desktop,launch,until} from './compute-desktop-review.mjs';

const [executable,directory,source,reference,chrome]=process.argv.slice(2);
if(!executable||!directory)throw Error('Usage: chat-first-review.mjs <Electron or app> <output directory> [source directory] [prototype HTML] [Chrome]');
const output=path.resolve(directory);
fs.mkdirSync(output,{recursive:true});

const responseText='Проверено. Unicode доходит до интерфейса.';
const mock=http.createServer((req,res)=>{
  res.setHeader('content-type','application/json');
  if(req.url==='/api/tags'){res.end(JSON.stringify({models:[{name:'qwen3.5:4b'},{name:'local-fixture'}]}));return;}
  if(req.url==='/api/chat'){
    req.resume();res.setHeader('content-type','application/x-ndjson');
    res.write(JSON.stringify({message:{content:'Проверено. '}})+'\n');
    const timer=setTimeout(()=>res.end(JSON.stringify({message:{content:responseText.slice('Проверено. '.length)},done:true,done_reason:'stop'})+'\n'),1400);
    res.on('close',()=>clearTimeout(timer));return;
  }
  res.end(JSON.stringify({models:[],capabilities:['completion']}));
});
mock.listen(0,'127.0.0.1');await once(mock,'listening');
let app;
const results=[];
try{
  app=await desktop(executable,source&&source!=='package'?[source]:[],{OLLAMA_URL:'http://127.0.0.1:'+mock.address().port});
  const {evaluate:ev,click,viewport,shot}=app;
  const screenshot=async(name)=>{await shot(path.join(output,name+'.png'));results.push(name);};
  await viewport(1280,840);
  await until(()=>ev(`document.querySelector('#model').value==='qwen3.5:4b'`),'model from the local API');
  assert.deepEqual(await ev(`{
    const shell=document.body.dataset.surface;
    const buttons=[...document.querySelectorAll('#sidebar .side-bottom button')].map(el=>el.textContent.trim());
    [shell,buttons,Boolean(document.querySelector('#model').closest('header')),document.querySelector('#chatMode').getAttribute('aria-pressed')];
  }`),['chat',['Исследования','Система'],true,'true']);
  await screenshot('01-chat');
  const prompt='Черновик. Сохрани русский текст.';
  await ev(`document.querySelector('#prompt').value=${JSON.stringify(prompt)};document.querySelector('#prompt').dispatchEvent(new Event('input',{bubbles:true}));`);
  await click('#openCompute');
  await until(()=>ev(`document.querySelector('#computeContent h1')?.textContent.includes('вклад')`),'contribution overview');
  await screenshot('02-research-compute');
  await click('[data-expand=compute-admin] > summary');
  for(const section of ['devices','jobs','network','runtime','diagnostics']){
    await click('[data-act=compute-admin][data-arg='+section+']');
    await ev(`document.querySelector('[data-expand=compute-admin]').scrollIntoView({block:'start'})`);
    await screenshot('02-compute-'+section);
  }
  await click('[data-mode=laboratory]');
  await click('[data-act=lab-nav][data-arg=overview]');
  await screenshot('03-research-lab');
  await click('[data-act=lab-nav][data-arg=data]');
  await screenshot('04-research-model-data');
  await click('[data-act=lab-nav][data-arg=datasets]');
  await screenshot('04-research-datasets');
  await click('#openSystem');
  await until(()=>ev(`Boolean(document.querySelector('#storageData .workspace-table tbody tr'))`),'storage API rendered',15000);
  const disk=await ev(`api('/api/system/storage')`);
  assert.ok(disk.volume.total_bytes>0&&disk.volume.used_bytes<=disk.volume.total_bytes);
  assert.equal(disk.scope,'managed_app_data_on_local_volume');
  await screenshot('05-system-storage');
  await click('.workspace-offline > summary');
  const importSnapshot=data=>ev(`{
    const file=new File([${JSON.stringify(JSON.stringify(data))}],'storage.json',{type:'application/json'});
    const transfer=new DataTransfer();transfer.items.add(file);
    const input=document.querySelector('#storageImport');input.files=transfer.files;input.dispatchEvent(new Event('change',{bubbles:true}));
  }`);
  await importSnapshot({...disk,measured_at:disk.measured_at-86400000});
  await until(()=>ev(`Boolean(document.querySelector('#storageOffline table'))`),'offline snapshot rendered');
  await ev(`document.querySelector('.workspace-offline').scrollIntoView({block:'start'})`);
  await screenshot('05-storage-offline');
  await importSnapshot({...disk,volume:{...disk.volume,used_bytes:disk.volume.total_bytes+1}});
  await until(()=>ev(`document.querySelector('#storageImportStatus').textContent.includes('не соответствует')&&!document.querySelector('#storageOffline table')`),'invalid offline snapshot rejected');
  assert.ok(await ev(`Boolean(document.querySelector('#storageData table'))`));
  await click('.workspace-offline > summary');
  for(const tab of ['settings','runtime','diagnostics']){
    await click('[data-system-tab='+tab+']');
    assert.ok(await ev(`!document.querySelector('[data-system-panel=${tab}]').hidden`));
    await screenshot(`06-system-${tab}`);
  }
  await click('[data-system-tab=settings]');await click('#openSettings');
  assert.ok(await ev(`document.querySelector('#settingsDialog').open`));
  await click('#settingsDialog .dialog-close');
  await click('#systemBack');
  assert.equal(await ev(`document.querySelector('#prompt').value`),prompt);
  await click('#agentToggle');
  assert.equal(await ev(`document.querySelector('#agentToggle').getAttribute('aria-pressed')`),'true');
  await click('#chatMode');
  await click('#send');
  await until(()=>ev(`document.querySelector('#messages').textContent.includes('Проверено.')`),'first streamed chunk');
  await click('#openSystem');
  await until(()=>ev(`document.querySelector('#messages').textContent.includes(${JSON.stringify(responseText)})`),'stream kept running under System');
  await click('#systemBack');
  await screenshot('07-ru-stream-preserved');
  await ev(`changeLanguage('en','user')`);
  assert.equal(await ev(`document.querySelector('#openCompute').innerText.trim()`),'Research');
  await click('#themeToggle');
  await screenshot('08-dark-en');
  await viewport(450,760);
  await ev(`if(!document.body.classList.contains('side-closed'))side()`);
  await until(()=>ev(`document.querySelector('#sidebar').getBoundingClientRect().right<=1`),'closed drawer is outside the viewport');
  assert.ok(await ev(`document.querySelector('#app').scrollWidth<=innerWidth`));
  await screenshot('09-chat-450');
  await click('#toggleSide');await click('#openSystem');await click('[data-system-tab=storage]');
  assert.ok(await ev(`document.querySelector('#systemView').scrollWidth<=innerWidth`));
  await screenshot('10-storage-450');
  await app.send('Input.dispatchKeyEvent',{type:'keyDown',key:'Escape',code:'Escape',windowsVirtualKeyCode:27});
  assert.equal(await ev('document.body.dataset.surface'),'chat');
  assert.deepEqual(app.errors,[]);
  fs.writeFileSync(path.join(output,'result.json'),JSON.stringify({status:'PASS',scope:'Electron desktop, isolated profile and local mocked Ollama stream',screenshots:results},null,2));
}finally{app?.quit();mock.closeAllConnections();mock.close();}

if(reference&&chrome){
  const browser=await launch(chrome,{args:['--headless=new','--disable-gpu','--user-data-dir='+fs.mkdtempSync(path.join(os.tmpdir(),'kvalah-v3-')),pathToFileURL(path.resolve(reference)).href]});
  try{
    await browser.viewport(1280,840);
    await until(()=>browser.evaluate(`typeof go==='function'&&document.querySelector('#page').textContent.length>0`),'reference HTML');
    for(const surface of ['chat','research','system']){
      await browser.evaluate(`go(${JSON.stringify(surface)})`);
      await browser.shot(path.join(output,`reference-v3-${surface}.png`));
    }
  }finally{browser.quit();}
}
