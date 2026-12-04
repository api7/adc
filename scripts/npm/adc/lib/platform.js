'use strict';

const NAME = '@api7/adc';

// One entry per platform package. `asset` is the platform part of the release archive
// name `adc_<version>_<asset>.<archive>`.
const PLATFORMS = [
  { key: 'linux-x64', os: 'linux', cpu: 'x64', libc: 'glibc', asset: 'linux_amd64', archive: 'tar.gz' },
  { key: 'linux-arm64', os: 'linux', cpu: 'arm64', libc: 'glibc', asset: 'linux_arm64', archive: 'tar.gz' },
  { key: 'linux-x64-musl', os: 'linux', cpu: 'x64', libc: 'musl', asset: 'linux_musl_amd64', archive: 'tar.gz' },
  { key: 'linux-arm64-musl', os: 'linux', cpu: 'arm64', libc: 'musl', asset: 'linux_musl_arm64', archive: 'tar.gz' },
  { key: 'darwin-x64', os: 'darwin', cpu: 'x64', asset: 'darwin_amd64', archive: 'tar.gz' },
  { key: 'darwin-arm64', os: 'darwin', cpu: 'arm64', asset: 'darwin_arm64', archive: 'tar.gz' },
  { key: 'win32-x64', os: 'win32', cpu: 'x64', asset: 'windows_amd64', archive: 'zip' },
  { key: 'win32-arm64', os: 'win32', cpu: 'arm64', asset: 'windows_arm64', archive: 'zip' },
].map((p) => ({
  ...p,
  name: `${NAME}.${p.key}`,
  binary: p.os === 'win32' ? 'adc.exe' : 'adc',
}));

// A glibc process reports its runtime version, anything else on Linux is musl.
function detectLibc(platform = process.platform, report = process.report) {
  if (platform !== 'linux') return null;
  if (!report || typeof report.getReport !== 'function') return 'glibc';
  const excludeNetwork = report.excludeNetwork;
  report.excludeNetwork = true;
  try {
    return report.getReport().header.glibcVersionRuntime ? 'glibc' : 'musl';
  } finally {
    report.excludeNetwork = excludeNetwork;
  }
}

// Platform packages that can run on a host, best match first. The musl build is static,
// so on Linux it is also a valid fallback for glibc hosts and the other way around.
function candidates(platform, arch, libc) {
  const matches = PLATFORMS.filter((p) => p.os === platform && p.cpu === arch);
  if (platform !== 'linux') return matches;
  return [...matches.filter((p) => p.libc === libc), ...matches.filter((p) => p.libc !== libc)];
}

function hostDescription(platform = process.platform, arch = process.arch, libc = detectLibc(platform)) {
  return libc ? `${platform}-${arch} (${libc})` : `${platform}-${arch}`;
}

// Absolute path of the native binary installed for this host, or null.
function findBinary(resolve = require.resolve, host = {}) {
  const platform = host.platform || process.platform;
  const arch = host.arch || process.arch;
  const libc = host.libc !== undefined ? host.libc : detectLibc(platform);
  for (const p of candidates(platform, arch, libc)) {
    try {
      return resolve(`${p.name}/bin/${p.binary}`);
    } catch (err) {
      if (err.code !== 'MODULE_NOT_FOUND') throw err;
    }
  }
  return null;
}

module.exports = { NAME, PLATFORMS, detectLibc, candidates, hostDescription, findBinary };
