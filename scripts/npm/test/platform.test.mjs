import assert from 'node:assert/strict';
import test from 'node:test';
import { platform } from './helpers.mjs';

const { PLATFORMS, candidates, detectLibc, findBinary } = platform;

test('every platform has a unique package name and release asset', () => {
  assert.equal(PLATFORMS.length, 8);
  assert.equal(new Set(PLATFORMS.map((p) => p.name)).size, 8);
  assert.equal(new Set(PLATFORMS.map((p) => p.asset)).size, 8);
  assert.ok(PLATFORMS.every((p) => p.name === `@api7/adc.${p.key}`));
});

test('only linux packages carry a libc and only windows has an exe', () => {
  for (const p of PLATFORMS) {
    assert.equal(Boolean(p.libc), p.os === 'linux', p.key);
    assert.equal(p.binary, p.os === 'win32' ? 'adc.exe' : 'adc', p.key);
  }
});

test('candidates prefer the matching libc and keep the other as fallback', () => {
  assert.deepEqual(candidates('linux', 'x64', 'glibc').map((p) => p.key), ['linux-x64', 'linux-x64-musl']);
  assert.deepEqual(candidates('linux', 'arm64', 'musl').map((p) => p.key), ['linux-arm64-musl', 'linux-arm64']);
  assert.deepEqual(candidates('darwin', 'arm64', null).map((p) => p.key), ['darwin-arm64']);
  assert.deepEqual(candidates('win32', 'x64', null).map((p) => p.key), ['win32-x64']);
});

test('unsupported hosts have no candidates', () => {
  assert.deepEqual(candidates('freebsd', 'x64', null), []);
  assert.deepEqual(candidates('linux', 'riscv64', 'glibc'), []);
});

test('detectLibc reads the glibc runtime version from the process report', () => {
  const report = (header) => ({ getReport: () => ({ header }) });
  assert.equal(detectLibc('linux', report({ glibcVersionRuntime: '2.28' })), 'glibc');
  assert.equal(detectLibc('linux', report({})), 'musl');
  assert.equal(detectLibc('darwin', report({})), null);
  assert.equal(detectLibc('linux', undefined), 'glibc');
});

test('findBinary falls back to the next candidate and returns null when none is installed', () => {
  const host = { platform: 'linux', arch: 'x64', libc: 'glibc' };
  const notFound = () => Object.assign(new Error('not found'), { code: 'MODULE_NOT_FOUND' });
  const musl = (id) => {
    if (id.startsWith('@api7/adc.linux-x64-musl/')) return `/nm/${id}`;
    throw notFound();
  };
  assert.equal(findBinary(musl, host), '/nm/@api7/adc.linux-x64-musl/bin/adc');
  assert.equal(findBinary(() => { throw notFound(); }, host), null);
  assert.throws(() => findBinary(() => { throw new Error('boom'); }, host), /boom/);
});
