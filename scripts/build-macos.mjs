import {spawnSync} from 'node:child_process';
import {createRequire} from 'node:module';
import {readFileSync} from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

if(process.platform!=='darwin'){
  console.error('Build macOS packages on macOS. Keep the ZIP and DMG intact when transferring them through Windows.');
  process.exit(1);
}

const root=path.dirname(path.dirname(fileURLToPath(import.meta.url)));
process.chdir(root);
const require=createRequire(import.meta.url);
const pkg=require('../package.json');
const args=process.argv.slice(2);
const distribution=args.includes('--distribution');
const supported=['arm64','x64'];
const architectures=args.filter(arg=>arg!=='--distribution');
if(!architectures.length)architectures.push(...supported);
if(architectures.some(arch=>!supported.includes(arch))||new Set(architectures).size!==architectures.length)
  throw new Error('Usage: npm run dist:mac -- [arm64] [x64] [--distribution]');

const signingVariables=['CSC_LINK','CSC_KEY_PASSWORD','CSC_NAME','APPLE_ID','APPLE_APP_SPECIFIC_PASSWORD','APPLE_TEAM_ID'];
if(distribution){
  const certificate=process.env.CSC_LINK||process.env.CSC_NAME;
  const notarization=['APPLE_ID','APPLE_APP_SPECIFIC_PASSWORD','APPLE_TEAM_ID'].every(key=>process.env[key]);
  if(!certificate||!notarization)throw new Error('macOS distribution requires a Developer ID Application certificate and Apple notarization credentials');
  if(architectures.includes('arm64')&&process.arch!=='arm64')throw new Error('Run the macOS ARM64 distribution build on an ARM64 runner for the required ZIP launch check');
}else{
  process.env.CSC_IDENTITY_AUTO_DISCOVERY='false';
  process.env.CSC_FOR_PULL_REQUEST='true'; // Only the ad hoc identity is used in this mode.
  for(const key of signingVariables)delete process.env[key];
}

const {Platform,Arch,build}=require('electron-builder');
await build({
  targets:Platform.MAC.createTarget(['dmg','zip'],...architectures.map(arch=>Arch[arch])),
  publish:'never',
  config:distribution?{forceCodeSigning:true}:undefined,
});

const verifyEnv={...process.env};
for(const key of signingVariables)delete verifyEnv[key];
const {parseLatestYml,pickMacZip,verifyDownload}=require('../mac-updater.cjs');
const update=parseLatestYml(readFileSync('release/latest-mac.yml','utf8'));
if(update.version!==pkg.version)throw new Error('The Mac update feed has the wrong application version');
for(const arch of architectures){
  const zip=pickMacZip(update,arch);
  if(!zip||zip.url!==`kvalah-${pkg.version}-mac-${arch}.zip`)throw new Error(`The Mac update feed has no ZIP for ${arch}`);
  const checksum=await verifyDownload(path.join('release',zip.url),zip);
  if(!checksum.ok)throw new Error(`The Mac update feed does not match ${zip.url}: ${checksum.error}`);
  const flags=[distribution?'--distribution':'--development'];
  if(arch===process.arch)flags.push('--launch');
  const result=spawnSync('/bin/bash',['scripts/verify-mac-packages.sh','release',pkg.version,arch,...flags],{env:verifyEnv,stdio:'inherit'});
  if(result.error)throw result.error;
  if(result.status!==0)process.exit(result.status??1);
}
