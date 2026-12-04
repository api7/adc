import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { build } from '../build-packages.mjs';
import { fakeAssets, platform, tempDir } from './helpers.mjs';

const host = platform.candidates(process.platform, process.arch, platform.detectLibc());
const skip = process.platform === 'win32' || host.length === 0;

// Lays out node_modules the way a package manager does, with the platform package of
// this host next to the main package.
function install({ withPlatform = true } = {}) {
  const out = tempDir();
  build({ version: '1.2.3', assetVersion: '1.2.3', assets: fakeAssets('1.2.3'), out, checksums: null });
  const modules = path.join(tempDir(), 'node_modules');
  fs.mkdirSync(path.join(modules, '@api7'), { recursive: true });
  fs.cpSync(path.join(out, 'adc'), path.join(modules, '@api7', 'adc'), { recursive: true });
  if (withPlatform) {
    fs.cpSync(path.join(out, host[0].key), path.join(modules, '@api7', `adc.${host[0].key}`), { recursive: true });
  }
  return path.join(modules, '@api7', 'adc');
}

const run = (pkg, ...args) => spawnSync(path.join(pkg, 'bin', 'adc'), args, { encoding: 'utf8', env: { ...process.env, ADC_EXIT: '3' } });

test('the launcher runs the native binary and passes arguments and exit code through', { skip }, () => {
  const pkg = install();
  const result = run(pkg, 'diff', '-f', 'a.yaml');
  assert.equal(result.stdout, 'adc diff -f a.yaml\n');
  assert.equal(result.status, 3);
});

test('install.js replaces the launcher with the native binary', { skip }, () => {
  const pkg = install();
  const launcher = fs.readFileSync(path.join(pkg, 'bin', 'adc'), 'utf8');
  assert.match(launcher, /spawnSync/);

  const result = spawnSync(process.execPath, ['install.js'], { cwd: pkg, encoding: 'utf8' });
  assert.equal(result.status, 0, result.stderr);

  const installed = fs.readFileSync(path.join(pkg, 'bin', 'adc'), 'utf8');
  assert.doesNotMatch(installed, /spawnSync/);
  assert.equal(run(pkg, 'version').stdout, 'adc version\n');
  const native = path.join(pkg, '..', `adc.${host[0].key}`, 'bin', 'adc');
  assert.equal(fs.readFileSync(native, 'utf8'), installed);
  assert.equal(fs.existsSync(path.join(pkg, 'bin', 'adc.tmp')), false);
});

test('install.js without a platform package leaves the launcher alone', { skip }, () => {
  const pkg = install({ withPlatform: false });
  const before = fs.readFileSync(path.join(pkg, 'bin', 'adc'), 'utf8');
  const result = spawnSync(process.execPath, ['install.js'], { cwd: pkg, encoding: 'utf8' });
  assert.equal(result.status, 0);
  assert.equal(fs.readFileSync(path.join(pkg, 'bin', 'adc'), 'utf8'), before);
});

test('the launcher explains how to fix a missing platform package', { skip }, () => {
  const pkg = install({ withPlatform: false });
  const result = run(pkg, 'version');
  assert.equal(result.status, 1);
  assert.match(result.stderr, new RegExp(`Expected the package @api7/adc\\.${host[0].key}`));
  assert.match(result.stderr, /--omit=optional/);
});
