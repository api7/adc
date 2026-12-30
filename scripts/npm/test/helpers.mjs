import { execFileSync } from 'node:child_process';
import { crc32 } from 'node:zlib';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
export const platform = require('../adc/lib/platform.js');

export const FAKE_BINARY = '#!/bin/sh\necho "adc $@"\nexit "${ADC_EXIT:-0}"\n';

export function tempDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'adc-npm-test-'));
}

// A zip with stored entries, so the tests do not depend on the zip command.
function writeZip(file, files) {
  const locals = [];
  const centrals = [];
  let offset = 0;
  for (const [name, content] of Object.entries(files)) {
    const data = Buffer.from(content);
    const nameBytes = Buffer.from(name);
    const crc = crc32(data);
    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(20, 4);
    local.writeUInt16LE(0x21, 12);
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(data.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(nameBytes.length, 26);
    const central = Buffer.alloc(46);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(20, 4);
    central.writeUInt16LE(20, 6);
    central.writeUInt16LE(0x21, 14);
    central.writeUInt32LE(crc, 16);
    central.writeUInt32LE(data.length, 20);
    central.writeUInt32LE(data.length, 24);
    central.writeUInt16LE(nameBytes.length, 28);
    central.writeUInt32LE(offset, 42);
    locals.push(local, nameBytes, data);
    centrals.push(central, nameBytes);
    offset += local.length + nameBytes.length + data.length;
  }
  const centralPart = Buffer.concat(centrals);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(Object.keys(files).length, 8);
  end.writeUInt16LE(Object.keys(files).length, 10);
  end.writeUInt32LE(centralPart.length, 12);
  end.writeUInt32LE(offset, 16);
  fs.writeFileSync(file, Buffer.concat([...locals, centralPart, end]));
}

// Writes `adc_<version>_<asset>.<archive>` for every platform into a new directory.
export function fakeAssets(version, binary = FAKE_BINARY) {
  const dir = tempDir();
  for (const p of platform.PLATFORMS) {
    const archive = path.join(dir, `adc_${version}_${p.asset}.${p.archive}`);
    const files = { [p.binary]: binary, LICENSE: 'license', THIRD_PARTY_LICENSES: 'licenses' };
    if (p.archive === 'zip') {
      writeZip(archive, files);
    } else {
      const src = tempDir();
      for (const [name, content] of Object.entries(files)) {
        fs.writeFileSync(path.join(src, name), content, { mode: name === p.binary ? 0o755 : 0o644 });
      }
      execFileSync('tar', ['-czf', archive, '-C', src, ...Object.keys(files)]);
      fs.rmSync(src, { recursive: true, force: true });
    }
  }
  return dir;
}
