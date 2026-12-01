'use strict';
// Experimental entry: electron rust/desktop/launcher.cjs --rust-diagnostics
const path = require('node:path');
const { app } = require('electron');
require('../../desktop.cjs');
if (process.argv.includes('--rust-diagnostics')) {
  app.whenReady().then(() => {
    const { openDiagnostics } = require('./diagnostics.cjs');
    const binary = path.join(__dirname,'..','target','release',process.platform === 'win32' ? 'kvalah-daemon.exe' : 'kvalah-daemon');
    openDiagnostics({binary, python:process.env.KVALAH_DIAGNOSTIC_PYTHON || undefined,
      pythonRoot:path.join(__dirname,'..','..','compute','python')});
  });
}

