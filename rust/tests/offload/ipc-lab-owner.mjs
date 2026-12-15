// No message, token, user data or enrollment is passable through the CLI.
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import os from 'node:os';
import {setTimeout as sleep} from 'node:timers/promises';
import {startNative} from '../rust07completion/http-client.mjs';

const [binary,seconds='180']=process.argv.slice(2);
assert.ok(binary && Number.isInteger(+seconds) && +seconds>0 && +seconds<=300);
const root=await fs.mkdtemp(path.join(await fs.realpath(os.tmpdir()),'kvalah-os-check-'));
const data=path.join(root,'data');
let app;
try {
  await fs.mkdir(path.join(root,'workspace'));
  await fs.mkdir(data);
  await fs.writeFile(path.join(data,'settings.json'),JSON.stringify({
    provider:'ollama',ollamaUrl:'http://127.0.0.1:1',model:'offload-synthetic-fixture',
  }));
  app=await startNative(path.resolve(binary),{data,env:{
    KVALAH_NATIVE_OFFLOAD:'1',KVALAH_NATIVE_OFFLOAD_IPC:'1',
  },onReady:({offloadIpc})=>console.log(offloadIpc.endpoint)});
  await sleep(+seconds*1000);
} finally {
  await app?.stop();
  await fs.rm(root,{recursive:true,force:true});
}
