import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { bootstrap, build } from '../build-packages.mjs';
import { fakeAssets, platform, tempDir } from './helpers.mjs';

const { PLATFORMS } = platform;
const read = (...parts) => JSON.parse(fs.readFileSync(path.join(...parts), 'utf8'));

test('build writes one package per platform and a main package pinned to them', () => {
  const assets = fakeAssets('1.2.3');
  const out = tempDir();
  const dirs = build({ version: '1.2.3', assetVersion: '1.2.3', assets, out, checksums: null });
  assert.equal(dirs.length, 9);
  assert.equal(path.basename(dirs.at(-1)), 'adc');

  const main = read(out, 'adc', 'package.json');
  assert.equal(main.name, '@api7/adc');
  assert.equal(main.version, '1.2.3');
  assert.deepEqual(Object.keys(main.optionalDependencies), PLATFORMS.map((p) => p.name));
  assert.ok(Object.values(main.optionalDependencies).every((v) => v === '1.2.3'));

  for (const p of PLATFORMS) {
    const pkg = read(out, p.key, 'package.json');
    assert.equal(pkg.name, p.name);
    assert.equal(pkg.version, '1.2.3');
    assert.deepEqual(pkg.os, [p.os]);
    assert.deepEqual(pkg.cpu, [p.cpu]);
    assert.deepEqual(pkg.libc, p.libc ? [p.libc] : undefined);
    const binary = path.join(out, p.key, 'bin', p.binary);
    assert.match(fs.readFileSync(binary, 'utf8'), /^#!\/bin\/sh/);
    assert.equal(fs.statSync(binary).mode & 0o111, 0o111, `${p.key} is executable`);
    assert.ok(pkg.files.includes('THIRD_PARTY_LICENSES'));
    assert.equal(fs.readFileSync(path.join(out, p.key, 'THIRD_PARTY_LICENSES'), 'utf8'), 'licenses');
  }
});

test('the npm version can differ from the version in the archive names', () => {
  const assets = fakeAssets('pr-7');
  const out = tempDir();
  build({ version: '0.0.0-pr.7', assetVersion: 'pr-7', assets, out, checksums: null });
  assert.equal(read(out, 'adc', 'package.json').version, '0.0.0-pr.7');
});

test('build rejects a version that is not semver', () => {
  assert.throws(() => build({ version: 'pr-7', assetVersion: 'pr-7', assets: tempDir(), out: tempDir(), checksums: null }), /not a semantic version/);
});

test('build fails on a missing archive', () => {
  const assets = fakeAssets('1.2.3');
  fs.rmSync(path.join(assets, 'adc_1.2.3_linux_musl_arm64.tar.gz'));
  assert.throws(() => build({ version: '1.2.3', assetVersion: '1.2.3', assets, out: tempDir(), checksums: null }), /Missing archive/);
});

test('build verifies checksums', () => {
  const assets = fakeAssets('1.2.3');
  const lines = fs.readdirSync(assets).map((name) => `${createHash('sha256').update(fs.readFileSync(path.join(assets, name))).digest('hex')}  ${name}`);
  const sums = path.join(assets, 'SHA256SUMS');
  fs.writeFileSync(sums, `${lines.join('\n')}\n`);
  build({ version: '1.2.3', assetVersion: '1.2.3', assets, out: tempDir(), checksums: sums });

  fs.writeFileSync(path.join(assets, 'adc_1.2.3_darwin_arm64.tar.gz'), 'tampered');
  assert.throws(() => build({ version: '1.2.3', assetVersion: '1.2.3', assets, out: tempDir(), checksums: sums }), /Checksum mismatch for adc_1.2.3_darwin_arm64.tar.gz/);
});

test('build fails when the archive has no binary', () => {
  const assets = fakeAssets('1.2.3');
  const src = tempDir();
  fs.writeFileSync(path.join(src, 'other'), 'x');
  const archive = path.join(assets, 'adc_1.2.3_linux_amd64.tar.gz');
  fs.rmSync(archive);
  execFileSync('tar', ['-czf', archive, '-C', src, 'other']);
  assert.throws(() => build({ version: '1.2.3', assetVersion: '1.2.3', assets, out: tempDir(), checksums: null }));
});

test('bootstrap writes placeholders without a binary', () => {
  const out = tempDir();
  const dirs = bootstrap(out);
  assert.equal(dirs.length, 9);
  for (const dir of dirs) {
    assert.equal(read(dir, 'package.json').version, '0.0.0');
    assert.equal(fs.existsSync(path.join(dir, 'bin')), false);
  }
});
