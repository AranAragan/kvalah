'use strict';
const { app, BrowserWindow, ipcMain } = require('electron');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { Bridge, METHODS } = require('./bridge.cjs');

function openDiagnostics({ binary, python, pythonRoot, show = true }) {
  const html = path.join(__dirname, 'diagnostics.html');
  const page = pathToFileURL(html).href;
  const window = new BrowserWindow({title: 'Kvalah · Rust', width: 570, height: 510, show,
    webPreferences: { sandbox: true, contextIsolation: true, nodeIntegration: false,
      partition: 'rust-diagnostics', preload: path.join(__dirname, 'preload.cjs') }});
  const bridge = new Bridge({ binary, python, pythonRoot });
  const contents = window.webContents;
  contents.setWindowOpenHandler(() => ({ action: 'deny' }));
  contents.on('will-navigate', event => event.preventDefault());
  contents.session.setPermissionRequestHandler((_web, _permission, answer) => answer(false));
  let active = null;
  function check(event) {
    if (event.sender !== contents || event.senderFrame !== contents.mainFrame || event.senderFrame.url !== page) {
      throw Error('IPC_SCOPE');
    }
  }
  ipcMain.handle('rust02:read', async (event, op) => {
    check(event);
    if (!METHODS.has(op)) throw Error('IPC_SCOPE');
    if (!['probe','test_tokenize'].includes(op)) return bridge.request(op);
    if (active) throw Error('QUEUE_FULL');
    active = new AbortController();
    try { return await bridge.request(op, active.signal); }
    finally { active = null; }
  });
  ipcMain.handle('rust02:cancel', event => { check(event); active?.abort(); });
  let closing;
  function close() {
    if (closing) return closing;
    ipcMain.removeHandler('rust02:read');
    ipcMain.removeHandler('rust02:cancel');
    active?.abort();
    closing = bridge.close();
    return closing;
  }
  window.once('closed', close);
  const beforeQuit = () => { void close(); };
  app.once('before-quit', beforeQuit);
  return { window, bridge, loaded: window.loadFile(html), close };
}
module.exports = { openDiagnostics };

