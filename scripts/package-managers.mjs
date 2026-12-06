// Use --preview before a tag exists. Normal generation reads the release tag's
// verified policy and SHA256SUMS, independent of the bucket checkout.
import fs from 'node:fs';
import path from 'node:path';
import {previewLicense, releaseLicenseForTag} from './release-license.mjs';

const arg = name => {
  const index = process.argv.indexOf('--'+name);
  if (index === -1) return undefined;
  const value = process.argv[index+1];
  if (!value || value.startsWith('--')) throw Error('Missing value for --'+name);
  return value;
};
const preview = process.argv.includes('--preview');
const releaseRepo = arg('release-repo') ?? process.cwd();
const expectedCommit = arg('expected-sha');
const sumsFile = arg('sums');
const suppliedVersion = arg('version') ?? JSON.parse(fs.readFileSync('package.json', 'utf8')).version;
const version = suppliedVersion.replace(/^v/, '');
const stableVersion = /^\d+\.\d+\.\d+$/;
if (!stableVersion.test(version)) throw Error('Package-manager manifests require a stable X.Y.Z version');
if (preview && (sumsFile || expectedCommit)) throw Error('Preview generates placeholders before a verified release');
if (!preview && !sumsFile) throw Error('Normal generation requires --sums and the release tag');

const metadata = preview ? previewLicense(releaseRepo) : releaseLicenseForTag(releaseRepo, version, expectedCommit);
if (metadata.version !== version) throw Error('Preview version differs from package.json');
const date = arg('date') ?? metadata.date ?? new Date().toISOString().slice(0, 10);
if (!/^\d{4}-\d{2}-\d{2}$/.test(date)) throw Error('Expected --date in YYYY-MM-DD format');
const origin = 'https://github.com/AranAragan/kvalah';
const tag = 'v'+version;
const license = metadata.license.name;
const licenseUrl = origin+'/blob/'+tag+'/LICENSE';
const notesUrl = origin+'/releases/tag/'+tag;
const assetUrl = origin+'/releases/download/'+tag+'/';
const setup = 'kvalah-'+version+'-win-x64-setup.exe';
const portable = 'kvalah-'+version+'-win-x64-portable.zip';

const hashes = new Map();
if (sumsFile) {
  for (const line of fs.readFileSync(sumsFile, 'utf8').split(/\r?\n/)) {
    const entry = /^([0-9a-f]{64})\s+\*?(\S+)$/i.exec(line.trim());
    if (!entry || ![setup, portable].includes(entry[2])) continue;
    if (hashes.has(entry[2]) || /^0{64}$/.test(entry[1])) throw Error('Invalid hash entry for '+entry[2]);
    hashes.set(entry[2], entry[1].toLowerCase());
  }
  if (!hashes.has(setup) || !hashes.has(portable)) throw Error('SHA256SUMS lacks '+setup+' or '+portable);
}
const zero = '0'.repeat(64);
const root = 'packaging/winget/manifests/a/AranAragan/Kvalah';
const compareVersions = (a, b) => a.split('.').map(Number).reduce((order, part, index) =>
  order || part-Number(b.split('.')[index]), 0);
const versions = fs.readdirSync(root).filter(name => stableVersion.test(name)).sort(compareVersions);
if (!versions.length) throw Error('No WinGet manifest template');
const target = path.join(root, version);
if (fs.existsSync(target)) {
  for (const name of fs.readdirSync(target)) {
    const body = fs.readFileSync(path.join(target, name), 'utf8');
    const declared = body.match(/^License: ([^\r\n]+)$/m);
    if (declared && declared[1].trim() !== license) {
      throw Error('Refusing to change the license of existing release '+version);
    }
  }
}
const template = path.join(root, versions.at(-1));
const manifests = fs.readdirSync(template).map(name => {
  const body = fs.readFileSync(path.join(template, name), 'utf8');
  return [name, body.replace(/\r\n/g, '\n')
    .replace(/^PackageVersion: .*$/m, 'PackageVersion: '+version)
    .replace(/^ReleaseDate: .*$/m, 'ReleaseDate: '+date)
    .replace(/(InstallerUrl: ).*$/m, (_, label) => label+assetUrl+setup)
    .replace(/(InstallerSha256: ).*$/m, (_, label) => label+(hashes.get(setup)?.toUpperCase() ?? "'"+zero+"'"))
    .replace(/(ReleaseNotesUrl: ).*$/m, (_, label) => label+notesUrl)
    .replace(/^LicenseUrl: [^\n]*\n?/m, '')
    .replace(/^License: .*$/m, 'License: '+license+'\nLicenseUrl: '+licenseUrl)];
});
const scoopPath = 'bucket/kvalah.json';
const scoop = JSON.parse(fs.readFileSync(scoopPath, 'utf8'));
scoop.version = version;
scoop.license = metadata.license.kind === 'mit' ? {identifier:'MIT',url:licenseUrl} : licenseUrl;
scoop.architecture['64bit'].url = assetUrl+portable;
scoop.architecture['64bit'].hash = hashes.get(portable) ?? zero;

fs.mkdirSync(target, {recursive:true});
for (const [name, body] of manifests) fs.writeFileSync(path.join(target, name), body);
fs.writeFileSync(scoopPath, JSON.stringify(scoop, null, 4)+'\n');
console.log(preview ? 'Preview for '+tag : tag+' '+metadata.commit, license, metadata.licenseSha256);
