import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const windows = process.platform === 'win32' && process.arch === 'x64';
const apple = process.platform === 'darwin' && process.arch === 'arm64';
if (!windows && !apple) throw Error('Native Storage packaging requires Windows x64 or Apple Silicon');
if (process.argv.slice(2).some(arg => arg !== '--dir')) throw Error('Expected --dir or no arguments');

const target = path.resolve(process.env.CARGO_TARGET_DIR ?? path.join(root, 'rust', 'target'));
const name = windows ? 'kvalah-desktop.exe' : 'kvalah-desktop';
const binary = path.join(target, 'release', name);
const cargo = process.env.KVALAH_CARGO ?? 'cargo';
const build = spawnSync(cargo, ['+1.89.0', 'build', '--manifest-path', 'rust/Cargo.toml',
  '--locked', '--release', '-p', 'kvalah-desktop'], {
  cwd: root, env: { ...process.env, CARGO_TARGET_DIR: target }, stdio: 'inherit', windowsHide: true,
});
if (build.error) throw build.error;
if (build.status !== 0) process.exit(build.status ?? 1);
if (!fs.statSync(binary).isFile()) throw Error('Native Storage binary is unavailable');

const output = path.join(root, 'release', 'rust-storage');
const pack = spawnSync(process.execPath, [
  fileURLToPath(import.meta.resolve('electron-builder/out/cli/cli.js')),
  '--config', 'electron-builder.cjs', windows ? '--win' : '--mac', windows ? '--x64' : '--arm64',
  '--publish', 'never', '--config.directories.output=' + output, ...process.argv.slice(2),
], {
  cwd: root,
  env: { ...process.env, KVALAH_NATIVE_STORAGE_BINARY: binary },
  stdio: 'inherit',
  windowsHide: true,
});
if (pack.error) throw pack.error;
if (pack.status !== 0) process.exit(pack.status ?? 1);
