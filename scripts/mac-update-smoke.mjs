// macOS CI smoke test of the self-update path on a real build (see mac-updater.cjs):
// checksum from latest-mac.yml → ditto/plutil/xattr/codesign → helper swaps an "installed" copy in a
// temporary Applications folder → relaunch with the real `open` → the new app writes its launch marker.
// Usage: node scripts/mac-update-smoke.mjs <release-dir> <absolute-rust-checker>
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {spawn,execFileSync} from 'node:child_process';
import {createRequire} from 'node:module';
import {once} from 'node:events';
import {fileURLToPath} from 'node:url';
const require=createRequire(import.meta.url);
const mac=require('../mac-updater.cjs');
const pkg=require('../package.json');

export function smokePaths(scratch){
  if(!path.isAbsolute(scratch))throw Error('Smoke workspace must be absolute');
  const profile=path.join(scratch,'profile');
  return {apps:path.join(scratch,'Applications'),profile,updates:path.join(profile,'updates')};
}

export function smokeLauncher(profile){
  if(!path.isAbsolute(profile))throw Error('Smoke profile must be absolute');
  return '#!/bin/bash\nexec /usr/bin/open -n -g -W --env '+mac.shellQuote('KVALAH_TEST_ROOT='+profile)+
    ' --env KVALAH_SMOKE_TEST=1 --env KVALAH_MAC_UPDATE_SMOKE=1 "$@"\n';
}

async function runSmoke(dir,checker){
  if(!checker||!path.isAbsolute(checker)||!fs.lstatSync(checker).isFile()){
    throw Error('An absolute path to the candidate Rust package checker is required');
  }
  const version=pkg.version,arch=process.arch;
  const yml=mac.parseLatestYml(fs.readFileSync(path.join(dir,'latest-mac.yml'),'utf8'));
  const zip=mac.pickMacZip(yml,arch);if(!zip)throw Error('latest-mac.yml has no zip for '+arch);
  const zipFile=path.join(dir,zip.url);
  const check=await mac.verifyDownload(zipFile,zip);if(!check.ok)throw Error('checksum: '+check.error);

  const scratch=fs.mkdtempSync(path.join(os.tmpdir(),'kvalah update '));
  const {apps,profile,updates}=smokePaths(scratch);
  try{
    fs.mkdirSync(apps);
    fs.mkdirSync(updates,{recursive:true,mode:0o700});
    const openCmd=path.join(scratch,'open-smoke.sh');
    fs.writeFileSync(openCmd,smokeLauncher(profile),{mode:0o700,flag:'wx'});
    execFileSync('/usr/bin/ditto',['-x','-k',zipFile,apps]);
    const app=path.join(apps,'kvalah.app');
    fs.writeFileSync(path.join(app,'Contents','old-marker'),'old',{flag:'wx'});
    const newApp=await mac.prepareBundle(zipFile,path.join(updates,'staging-'+version),version);

    const sleeper=spawn('/bin/sleep',['60']);
    const exited=once(sleeper,'exit');
    let timer;
    try{
      const script=path.join(updates,'install-smoke.sh');
      fs.writeFileSync(script,mac.helperScript({
        pid:sleeper.pid,app,newApp,version,updates,openCmd,launchTimeout:90,
      }),{mode:0o700,flag:'wx'});
      const helper=spawn('/bin/bash',[script],{stdio:'inherit',timeout:185_000});
      timer=setTimeout(()=>sleeper.kill(),1000);
      const [code]=await once(helper,'exit');
      execFileSync(checker,['--check-update-smoke',scratch,version,code===null?'signal':String(code)],
        {stdio:'inherit'});
    }finally{
      clearTimeout(timer);
      if(sleeper.exitCode===null&&sleeper.signalCode===null)sleeper.kill();
      await exited;
    }
    fs.rmSync(scratch,{recursive:true,force:true});
  }catch(error){
    console.error('Preserved isolated update evidence at '+scratch);
    throw error;
  }
}

if(process.argv[1]&&path.resolve(process.argv[1])===fileURLToPath(import.meta.url)){
  if(process.platform!=='darwin')throw Error('macOS update smoke requires a native macOS runner');
  await runSmoke(path.resolve(process.argv[2]||'release'),process.argv[3]);
}
