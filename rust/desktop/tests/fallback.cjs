'use strict';
// Native integration using the real launcher with its default settings and an empty profile.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { app } = require('electron');
const output = process.argv[2];
if (!output) throw Error('expected output path');
const profile = fs.mkdtempSync(path.join(os.tmpdir(),'kvalah-fallback-test-'));
process.env.KVALAH_TEST_ROOT = profile;
process.env.KVALAH_SMOKE_TEST = 'fallback';
app.disableHardwareAcceleration();
let finished = false;
const timer = setTimeout(() => { console.error('desktop did not become usable'); app.exit(1); }, 45000);
app.on('browser-window-created', (_event, window) => {
  window.webContents.once('did-finish-load', async () => {
    if (finished) return;
    try {
      const state = await window.webContents.executeJavaScript(`(async()=>({
        desktop: !!window.kvalahDesktop,
        rust_opt_in: typeof window.rustDiagnostics !== 'undefined',
        composer: !!document.querySelector('#prompt'),
        language: (await window.kvalahDesktop.getLanguage()).language
      }))()`);
      assert.equal(state.desktop,true); assert.equal(state.composer,true);
      assert.equal(state.rust_opt_in,false); assert.equal(typeof state.language,'string');
      fs.writeFileSync(output,JSON.stringify({status:'PASS',...state,electron:process.versions.electron})+'\n');
      finished = true;
      clearTimeout(timer);
      app.quit();
    } catch(err) {console.error(err);app.exit(1);}
  });
});
require('../launcher.cjs');

