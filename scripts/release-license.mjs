import {execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

const policies = new Map([
  ['acf95db5a5498a0f9646df1708d1b79f6b696a6b25656aee36f304b302f1380a',
    {kind:'mit', name:'MIT', npm:'MIT'}],
  ['5e9bee8818854ca7a106d70436ba8db6c11a7b041966b27d911ac9f3d11d4550',
    {kind:'source-available', name:'Kvalah Source Available License 1.0', npm:'SEE LICENSE IN LICENSE'}],
]);

function fromFiles(packageFile, licenseFile) {
  const pkg = JSON.parse(packageFile);
  const digest = createHash('sha256').update(licenseFile.replace(/\r\n/g, '\n')).digest('hex');
  const license = policies.get(digest);
  if (!license || license.npm !== pkg.license) {
    throw Error('Release LICENSE does not match its package.json license declaration or a verified policy');
  }
  return {version:pkg.version, license, licenseSha256:digest};
}

function git(repo, args) {
  return execFileSync('git', ['-C', repo, ...args], {encoding:'utf8', stdio:['ignore','pipe','pipe']});
}

export function releaseLicenseAt(repo, commit) {
  if (!/^[0-9a-f]{40}$/.test(commit)) throw Error('Expected the full release commit SHA');
  const metadata = fromFiles(git(repo, ['show', commit+':package.json']), git(repo, ['show', commit+':LICENSE']));
  return {...metadata, commit, date:git(repo, ['show', '-s', '--format=%cs', commit]).trim()};
}

export function releaseLicenseForTag(repo, version, expectedCommit) {
  let commit;
  try {
    commit = git(repo, ['rev-parse', '--verify', '--end-of-options', 'refs/tags/v'+version+'^{commit}']).trim();
  } catch {
    throw Error('Release tag v'+version+' is unavailable; use --preview before creating a tag');
  }
  if (expectedCommit !== undefined && commit !== expectedCommit) {
    throw Error('Release tag v'+version+' differs from the verified build commit');
  }
  const metadata = releaseLicenseAt(repo, commit);
  if (metadata.version !== version) throw Error('The release tag version differs from its package.json');
  return metadata;
}

export function previewLicense(repo) {
  const read = file => fs.readFileSync(path.join(repo, file), 'utf8');
  return fromFiles(read('package.json'), read('LICENSE'));
}
