import {readFileSync} from 'node:fs';
import assert from 'node:assert/strict';
import test from 'node:test';
import {electronReleaseVersion} from '../scripts/release-channel.mjs';

test('Electron release channel keeps historical tags and named Compute and Fusion prereleases', () => {
  for (const tag of [
    'v0.7.0', 'v0.9.1', 'v0.9.1-beta.1',
    'v0.10.0-compute.3.dev.1', 'v0.10.0-fusion.1.dev.6',
    'v0.10.0-fusion.1.dev.8-hotfix.1',
  ]) assert.equal(electronReleaseVersion(tag), tag.slice(1));
});

test('Native and unassigned tags cannot enter the Electron release channel', () => {
  for (const tag of [
    'v0.10.0', 'v0.10.0-rc', 'v0.10.0-rc.24', 'v0.10.1', 'v1.0.0',
    'v0.10.0-preview.1', 'v0.10.0-fusion', 'refs/heads/main', 'v0.10.0-fusion.1/escape',
  ]) assert.throws(() => electronReleaseVersion(tag), /outside the Electron release channel/);
});

test('Release workflow protects branch and dispatch paths before building or publishing', () => {
  const release = readFileSync(new URL('../.github/workflows/release.yml', import.meta.url), 'utf8');
  const on = release.slice(release.indexOf('\non:'), release.indexOf('\npermissions:'));
  assert.match(on, /push:\s+tags:.*'!v0\.10\.0'.*'!v0\.10\.0-rc\.\*'/);
  assert.doesNotMatch(on, /^\s*(?:branches|pull_request|pull_request_target):/m);
  const verify = release.slice(release.indexOf('\n  verify:'), release.indexOf('\n  linux:'));
  assert.ok(verify.includes("github.event_name != 'workflow_dispatch' || github.ref == 'refs/heads/main'"));
  assert.match(verify, /ref: \$\{\{ github\.workflow_sha \}\}\s+path: \.release-tools/);
  assert.ok(verify.indexOf('electronReleaseVersion(process.env.TAG)') !== -1);
  assert.ok(verify.indexOf('electronReleaseVersion(process.env.TAG)') < verify.indexOf('npm ci'));
  const publish = release.slice(release.indexOf('\n  publish:'), release.indexOf('\n  package-managers:'));
  assert.match(publish, /needs: \[verify,/);
  assert.match(publish, /gh release create .*--verify-tag/);
  assert.doesNotMatch(publish, /--clobber/);

  const macPackage = readFileSync(new URL('../.github/workflows/macos-package.yml', import.meta.url), 'utf8');
  assert.match(macPackage, /github\.ref_type == 'branch' && \(github\.ref_name == 'codex\/fusion-dev8-macos' \|\| github\.ref_name == 'codex\/fusion-dev8-hotfix-01'\)/);
  assert.doesNotMatch(macPackage, /gh release|contents: write/);
});
