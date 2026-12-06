// Only the isolated Rust storage harness launches this preloader. The
// application and the Node oracle do not load it during normal startup.
import {readFileSync, realpathSync} from 'node:fs';
import {registerHooks} from 'node:module';
import path from 'node:path';
import sqlite from 'node:sqlite';

const physicalPath=file=>realpathSync.native(file);
const root=physicalPath(process.env.KVALAH_LAB_PROFILE);
const expected=JSON.parse(process.env.KVALAH_LAB_SELECTOR);
const marker=path.join(root,'kvalah-lab-storage.json');
const allowed=new Set([
  'coordinator/db/coordinator.sqlite','fusion/fusion.sqlite',
  'worker/fusion-step-outbox.sqlite','storage-peer/storage-traffic.sqlite'
].map(f=>path.join(root,f)));
const Native=sqlite.DatabaseSync;

function assertSelected() {
  const current=JSON.parse(readFileSync(marker,'utf8'));
  if (expected.backend!=='node'||JSON.stringify(current)!==JSON.stringify(expected)) {
    throw Error('the guarded Node generation is no longer selected');
  }
}

assertSelected();
export class DatabaseSync extends Native {
  constructor(file,options) {
    assertSelected();
    // Resolve the parent before granting write access, so junctions or links
    // cannot move a legacy database outside the managed laboratory directory.
    const full=path.join(physicalPath(path.dirname(file)),path.basename(file));
    if (!allowed.has(full)) throw Error('Node laboratory filename is outside the managed stores');
    super(full,options??{});
    if (!options?.readOnly) {
      const [major,minor,patch]=this.prepare('SELECT sqlite_version() AS version').get().version.split('.').map(Number);
      if (major*1e6+minor*1e3+patch<3051003) throw Error('legacy Node SQLite build predates WAL reset fix');
      this.exec('PRAGMA busy_timeout=250; PRAGMA locking_mode=EXCLUSIVE;');
      const journal=path.basename(full)==='fusion-step-outbox.sqlite'?'DELETE':'WAL';
      this.exec(`PRAGMA journal_mode=${journal}; PRAGMA synchronous=FULL;`);
      const {user_version}=this.prepare('PRAGMA user_version').get();
      this.exec(`BEGIN EXCLUSIVE; PRAGMA user_version=${user_version}; COMMIT;`);
    }
  }
}

// This built-in has static ESM exports. syncBuiltinESMExports does not
// update them on Node 24. Register only for this opted-in launch.
registerHooks({
  resolve(specifier,context,next){
    if(specifier==='node:sqlite'&&context.parentURL!==import.meta.url){
      return {url:import.meta.url,shortCircuit:true};
    }
    return next(specifier,context);
  },
});
