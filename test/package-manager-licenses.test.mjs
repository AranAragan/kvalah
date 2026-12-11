import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {execFileSync} from 'node:child_process';
import {fileURLToPath} from 'node:url';

const ROOT = fileURLToPath(new URL('../', import.meta.url));
const MANIFESTS = 'packaging/winget/manifests/a/AranAragan/Kvalah';
const INSTALLER = 'AranAragan.Kvalah.installer.yaml';
const LICENSE_NAME = 'Kvalah Source Available License 1.0';
const SOURCE_TAG = '0.10.0';
const MIT_TAG = '0.7.0';
const SETUP_HASH = 'ab'.repeat(32);
const PORTABLE_HASH = 'cd'.repeat(32);

function git(dir, ...args) {
  return execFileSync('git', ['-c','core.autocrlf=false','-C',dir,...args], {
    stdio:['ignore','pipe','pipe'],encoding:'utf8',
  }).trim();
}

function fixture(t) {
  const temp = fs.realpathSync.native(os.tmpdir());
  const dir = fs.mkdtempSync(path.join(temp, 'kvalah-license-'));
  t.after(()=>{
    const real = fs.realpathSync.native(dir);
    assert.equal(path.dirname(real),temp);
    assert.ok(path.basename(real).startsWith('kvalah-license-'));
    fs.rmSync(real,{recursive:true});
  });
  const bucket = path.join(dir,'bucket-checkout');
  const source = path.join(dir,'release-checkout');
  fs.mkdirSync(path.join(bucket,'bucket'),{recursive:true});
  fs.mkdirSync(source);
  fs.copyFileSync(path.join(ROOT,'bucket/kvalah.json'),path.join(bucket,'bucket/kvalah.json'));
  fs.cpSync(path.join(ROOT,MANIFESTS,'0.9.1'),path.join(bucket,MANIFESTS,'0.9.1'),{recursive:true});
  git(source,'init','-q','-b','main');
  git(source,'config','user.email','test@local.invalid');
  git(source,'config','user.name','License regression');
  function release(version, license, filename) {
    fs.writeFileSync(path.join(source,'package.json'),JSON.stringify({version,license}));
    fs.copyFileSync(path.join(ROOT,filename),path.join(source,'LICENSE'));
    git(source,'add','LICENSE','package.json');
    git(source,'commit','-qm','Synthetic '+version);
    git(source,'tag','v'+version);
    return git(source,'rev-parse','HEAD');
  }
  const mit = release(MIT_TAG,'MIT','LICENSE-MIT');
  const modern = release(SOURCE_TAG,'SEE LICENSE IN LICENSE','LICENSE');
  return {bucket,source,mit,modern,release};
}

function run(fixture, version, args = [], {preview = false} = {}) {
  const {bucket,source} = fixture;
  const options = ['--release-repo',source,'--version',version,'--date','2026-12-05',...args];
  if (preview) options.push('--preview');
  else {
    fs.writeFileSync(path.join(bucket,'sums.txt'),
      SETUP_HASH+'  kvalah-'+version+'-win-x64-setup.exe\r\n'+
      PORTABLE_HASH+'  kvalah-'+version+'-win-x64-portable.zip\r\n');
    options.push('--sums','sums.txt');
  }
  return execFileSync(process.execPath,[path.join(ROOT,'scripts/package-managers.mjs'),...options],
    {cwd:bucket,encoding:'utf8',stdio:['ignore','pipe','pipe']});
}

function manifestFiles(bucket, version) {
  const dir = path.join(bucket,MANIFESTS,version);
  return Object.fromEntries(fs.readdirSync(dir).map(name=>[name,fs.readFileSync(path.join(dir,name),'utf8')]));
}

function verifiedManifest({bucket}, version, license) {
  const manifests = manifestFiles(bucket,version);
  const licenseUrl = 'https://github.com/AranAragan/kvalah/blob/v'+version+'/LICENSE';
  for (const locale of ['en-US','ru-RU']) {
    const content = manifests['AranAragan.Kvalah.locale.'+locale+'.yaml'];
    assert.equal(content.match(/^License: (.+)$/m)?.[1],license);
    assert.equal(content.match(/^LicenseUrl: (.+)$/m)?.[1],licenseUrl);
    assert.equal(content.match(/^LicenseUrl:/gm)?.length,1);
    assert.equal(content.match(/^PackageVersion: (.+)$/m)?.[1],version);
  }
  assert.match(manifests[INSTALLER], new RegExp('\\b'+SETUP_HASH.toUpperCase()+'\\b'));
  assert.ok(manifests[INSTALLER].includes('/v'+version+'/kvalah-'+version+'-win-x64-setup.exe'));
  const scoop = JSON.parse(fs.readFileSync(path.join(bucket,'bucket/kvalah.json'),'utf8'));
  assert.deepEqual(scoop.license,license==='MIT'?{identifier:'MIT',url:licenseUrl}:licenseUrl);
  assert.equal(scoop.version,version);
  assert.equal(scoop.architecture['64bit'].hash,PORTABLE_HASH);
  assert.ok(scoop.architecture['64bit'].url.endsWith('/v'+version+'/kvalah-'+version+'-win-x64-portable.zip'));
  return {manifests,scoop};
}

test('source-available tag replaces the MIT template and regenerates identically', t=>{
  const f = fixture(t);
  const original = manifestFiles(f.bucket,'0.9.1');
  assert.match(run(f,SOURCE_TAG,['--expected-sha',f.modern]), new RegExp(f.modern));
  const first = verifiedManifest(f,SOURCE_TAG,LICENSE_NAME);
  run(f,SOURCE_TAG,['--expected-sha',f.modern]);
  assert.deepEqual(verifiedManifest(f,SOURCE_TAG,LICENSE_NAME),first);
  assert.deepEqual(manifestFiles(f.bucket,'0.9.1'),original);
});

test('MIT tag stays MIT with a source-available HEAD and missing old WinGet folder', t=>{
  const f = fixture(t);
  assert.equal(git(f.source,'rev-parse','HEAD'),f.modern);
  assert.notEqual(f.modern,f.mit);
  assert.equal(fs.existsSync(path.join(f.bucket,MANIFESTS,MIT_TAG)),false);
  assert.match(run(f,MIT_TAG,['--expected-sha',f.mit]),new RegExp(f.mit));
  verifiedManifest(f,MIT_TAG,'MIT');
});

test('unknown tag, changed verified SHA and mismatched policy fail before generating manifests', t=>{
  const f = fixture(t);
  f.release('0.8.1','MIT','LICENSE');
  const original = manifestFiles(f.bucket,'0.9.1');
  const scoop = fs.readFileSync(path.join(f.bucket,'bucket/kvalah.json'));
  assert.throws(()=>run(f,'0.8.0'),/tag v0\.8\.0 is unavailable/);
  assert.throws(()=>run(f,MIT_TAG,['--expected-sha',f.modern]),/differs from the verified build commit/);
  assert.throws(()=>run(f,'0.8.1'),/Release LICENSE does not match/);
  assert.deepEqual(manifestFiles(f.bucket,'0.9.1'),original);
  assert.deepEqual(fs.readFileSync(path.join(f.bucket,'bucket/kvalah.json')),scoop);
  assert.equal(fs.existsSync(path.join(f.bucket,MANIFESTS,MIT_TAG)),false);
});

test('preview before tag creation accepts CRLF and writes explicit placeholder hashes', t=>{
  const f = fixture(t);
  const version = '0.11.0';
  fs.writeFileSync(path.join(f.source,'package.json'),JSON.stringify({version,license:'SEE LICENSE IN LICENSE'}));
  const license = fs.readFileSync(path.join(ROOT,'LICENSE'),'utf8').replace(/\r?\n/g,'\r\n');
  fs.writeFileSync(path.join(f.source,'LICENSE'),license);
  assert.match(run(f,version,[],{preview:true}),/Preview for v0\.11\.0/);
  assert.ok(manifestFiles(f.bucket,version)[INSTALLER].includes('0'.repeat(64)));
});
