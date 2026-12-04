'use strict';
const { contextBridge, ipcRenderer } = require('electron');
const read = name => () => ipcRenderer.invoke('rust02:read', name);
contextBridge.exposeInMainWorld('rustDiagnostics', {
  state: read('state'), ping: read('ping'), health: read('health'), build: read('build'),
  diagnostics: read('diagnostics'), probe: read('probe'), tokenize: read('test_tokenize'),
  cancel: () => ipcRenderer.invoke('rust02:cancel')
});

