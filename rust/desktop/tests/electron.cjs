'use strict';
// Runs actual BrowserWindow/preload in a throwaway profile. No physical coordinator.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const { app, BrowserWindow } = require('electron');
const { pathToFileURL } = require('node:url');
const { setTimeout: sleep } = require('node:timers/promises');
const [binary, python, output] = process.argv.slice(2);
if (!binary || !python || !output) throw Error('expected daemon, python and output paths');
const profile = fs.mkdtempSync(path.join(os.tmpdir(),'kvalah-ui-test-'));
app.setPath('userData',profile);
app.disableHardwareAcceleration();
app.whenReady().then(async () => {
  const { openDiagnostics } = require('../diagnostics.cjs');
  const view = openDiagnostics({binary:path.resolve(binary),python:path.resolve(python),pythonRoot:path.join(__dirname,'slow'),show:false});
  try {
    await view.loaded;
    const evalUi = js => view.window.webContents.executeJavaScript(js);
    const ping = await evalUi('window.rustDiagnostics.ping()');
    assert.equal(ping.pong,true);
    const result = await evalUi(`window.pendingProbe = window.rustDiagnostics.probe().then(()=>'', e=>String(e.message)); true`);
    assert.equal(result,true);
    let state;
    for (let retry=0;retry<20;retry++) {
      state = await evalUi('window.rustDiagnostics.state()');
      if (state.busy) break;
      await sleep(20);
    }
    assert.equal(state.busy,true);
    const t = performance.now();
    const snapshot = await evalUi('window.rustDiagnostics.state()');
    const elapsed = performance.now()-t;
    assert.equal(snapshot.busy,true); assert.ok(elapsed<2000);
    await evalUi('window.rustDiagnostics.cancel()');
    assert.match(await evalUi('window.pendingProbe'),/CANCELLED/);
    const foreign = new BrowserWindow({show:false,webPreferences:{sandbox:true,contextIsolation:true,nodeIntegration:false,preload:path.join(__dirname,'..','preload.cjs')}});
    try {
      await foreign.loadURL(pathToFileURL(path.join(__dirname,'..','diagnostics.html')).href);
      await assert.rejects(foreign.webContents.executeJavaScript('window.rustDiagnostics.ping()'),/IPC_SCOPE/);
    } finally {foreign.destroy();}
    await view.close();
    const stale = await view.bridge.request('state');
    assert.equal(stale.stale,true);
    fs.writeFileSync(output,JSON.stringify({status:'PASS',electron:process.versions.electron,
      native_arch:process.arch,renderer_ping:ping.pong,state_during_probe_ms:elapsed,stale:stale.stale,
      foreign_window_denied:true,shutdown:true})+'\n');
    view.window.destroy();
    app.exit(0);
  } catch(e) {await view.close();throw e;}
}).catch(e=>{console.error(e);app.exit(1);});

