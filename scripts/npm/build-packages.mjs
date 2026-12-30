#!/usr/bin/env node
// Builds the npm packages from the release archives. See README.md in this directory.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

const require = createRequire(import.meta.url);
const root = path.dirname(fileURLToPath(import.meta.url));
// Next to the binary in every release archive.
const THIRD_PARTY = 'THIRD_PARTY_LICENSES';
const LICENSE = path.join(root, '..', '..', 'LICENSE');
const { NAME, PLATFORMS } = require('./adc/lib/platform.js');

const SEMVER = /^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/;
const REPOSITORY = { type: 'git', url: 'git+https://github.com/api7/adc.git' };

function sha256(file) {
  return createHash('sha256').update(fs.readFileSync(file)).digest('hex');
}

// Lines of the form `<hash>  <file name>`, as written by sha256sum.
function readChecksums(file) {
  const sums = new Map();
  for (const line of fs.readFileSync(file, 'utf8').split('\n')) {
    const match = /^([0-9a-f]{64}) [ *](.+)$/.exec(line);
    if (match) sums.set(match[2], match[1]);
  }
  return sums;
}

function extractFiles(archive, platform, into) {
  fs.mkdirSync(into, { recursive: true });
  if (platform.archive === 'zip') {
    execFileSync('unzip', ['-o', '-q', archive, platform.binary, THIRD_PARTY, '-d', into]);
  } else {
    execFileSync('tar', ['-xzf', archive, '-C', into, platform.binary, THIRD_PARTY]);
  }
  for (const file of [platform.binary, THIRD_PARTY]) {
    if (!fs.existsSync(path.join(into, file))) throw new Error(`${archive} does not contain ${file}`);
  }
  return into;
}

function writeJson(file, value) {
  fs.writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`);
}

function writePlatformPackage(out, platform, version, extracted) {
  const dir = path.join(out, platform.key);
  fs.mkdirSync(dir, { recursive: true });
  writeJson(path.join(dir, 'package.json'), {
    name: platform.name,
    version,
    description: `The ${platform.key} binary of ${NAME}`,
    license: 'Apache-2.0',
    repository: REPOSITORY,
    homepage: 'https://github.com/api7/adc#readme',
    os: [platform.os],
    cpu: [platform.cpu],
    ...(platform.libc ? { libc: [platform.libc] } : {}),
    files: ['bin', THIRD_PARTY],
    publishConfig: { access: 'public' },
  });
  fs.writeFileSync(
    path.join(dir, 'README.md'),
    `# ${platform.name}\n\nThe ${platform.key} binary of [${NAME}](https://www.npmjs.com/package/${NAME}). Install ${NAME} instead of this package.\n`,
  );
  fs.copyFileSync(LICENSE, path.join(dir, 'LICENSE'));
  if (extracted) {
    fs.mkdirSync(path.join(dir, 'bin'), { recursive: true });
    const target = path.join(dir, 'bin', platform.binary);
    fs.copyFileSync(path.join(extracted, platform.binary), target);
    fs.chmodSync(target, 0o755);
    fs.copyFileSync(path.join(extracted, THIRD_PARTY), path.join(dir, THIRD_PARTY));
  }
  return dir;
}

function writeMainPackage(out, version) {
  const dir = path.join(out, 'adc');
  const source = path.join(root, 'adc');
  fs.mkdirSync(path.join(dir, 'bin'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'lib'), { recursive: true });
  fs.copyFileSync(path.join(source, 'bin', 'adc'), path.join(dir, 'bin', 'adc'));
  fs.chmodSync(path.join(dir, 'bin', 'adc'), 0o755);
  fs.copyFileSync(path.join(source, 'install.js'), path.join(dir, 'install.js'));
  fs.copyFileSync(path.join(source, 'lib', 'platform.js'), path.join(dir, 'lib', 'platform.js'));
  fs.copyFileSync(path.join(source, 'README.md'), path.join(dir, 'README.md'));
  fs.copyFileSync(LICENSE, path.join(dir, 'LICENSE'));
  const manifest = JSON.parse(fs.readFileSync(path.join(source, 'package.json'), 'utf8'));
  manifest.version = version;
  manifest.optionalDependencies = Object.fromEntries(PLATFORMS.map((p) => [p.name, version]));
  writeJson(path.join(dir, 'package.json'), manifest);
  return dir;
}

// Placeholder packages with no binary. They exist so that the packages can be created on
// the registry by hand, which trusted publishing needs before it can be configured.
function bootstrap(out) {
  const version = '0.0.0';
  const dirs = PLATFORMS.map((p) => writePlatformPackage(out, p, version, null));
  const main = path.join(out, 'adc');
  fs.mkdirSync(main, { recursive: true });
  writeJson(path.join(main, 'package.json'), {
    name: NAME,
    version,
    description: 'Placeholder, the first real release replaces it',
    license: 'Apache-2.0',
    repository: REPOSITORY,
    publishConfig: { access: 'public' },
  });
  fs.writeFileSync(path.join(main, 'README.md'), `# ${NAME}\n\nPlaceholder, the first real release replaces it.\n`);
  fs.copyFileSync(LICENSE, path.join(main, 'LICENSE'));
  return [...dirs, main];
}

function build({ version, assetVersion, assets, out, checksums }) {
  if (!SEMVER.test(version)) throw new Error(`"${version}" is not a semantic version`);
  const sums = checksums ? readChecksums(checksums) : null;
  const work = fs.mkdtempSync(path.join(os.tmpdir(), 'adc-npm-'));
  try {
    const dirs = PLATFORMS.map((platform) => {
      const name = `adc_${assetVersion}_${platform.asset}.${platform.archive}`;
      const archive = path.join(assets, name);
      if (!fs.existsSync(archive)) throw new Error(`Missing archive ${archive}`);
      if (sums) {
        if (sums.get(name) !== sha256(archive)) throw new Error(`Checksum mismatch for ${name}`);
      }
      const extracted = extractFiles(archive, platform, path.join(work, platform.key));
      return writePlatformPackage(out, platform, version, extracted);
    });
    // The main package goes last, it is the one users install.
    return [...dirs, writeMainPackage(out, version)];
  } finally {
    fs.rmSync(work, { recursive: true, force: true });
  }
}

export { build, bootstrap };

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const { values } = parseArgs({
    options: {
      version: { type: 'string' },
      'asset-version': { type: 'string' },
      assets: { type: 'string' },
      checksums: { type: 'string' },
      out: { type: 'string' },
      bootstrap: { type: 'boolean', default: false },
    },
  });
  if (!values.out) throw new Error('--out is required');
  const out = path.resolve(values.out);
  fs.rmSync(out, { recursive: true, force: true });
  fs.mkdirSync(out, { recursive: true });
  let dirs;
  if (values.bootstrap) {
    dirs = bootstrap(out);
  } else {
    if (!values.version || !values.assets) throw new Error('--version and --assets are required');
    dirs = build({
      version: values.version,
      assetVersion: values['asset-version'] || values.version,
      assets: path.resolve(values.assets),
      out,
      checksums: values.checksums ? path.resolve(values.checksums) : null,
    });
  }
  // One package directory per line, platform packages first and the main package last.
  console.log(dirs.join('\n'));
}
