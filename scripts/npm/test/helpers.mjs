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

// A zip with one stored entry, so the tests do not depend on the zip command.
function writeZip(file, name, content) {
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
  const localPart = Buffer.concat([local, nameBytes, data]);
  const centralPart = Buffer.concat([central, nameBytes]);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(1, 8);
  end.writeUInt16LE(1, 10);
  end.writeUInt32LE(centralPart.length, 12);
  end.writeUInt32LE(localPart.length, 16);
  fs.writeFileSync(file, Buffer.concat([localPart, centralPart, end]));
}

// Writes `adc_<version>_<asset>.<archive>` for every platform into a new directory.
export function fakeAssets(version, binary = FAKE_BINARY) {
  const dir = tempDir();
  for (const p of platform.PLATFORMS) {
    const archive = path.join(dir, `adc_${version}_${p.asset}.${p.archive}`);
    if (p.archive === 'zip') {
      writeZip(archive, p.binary, binary);
    } else {
      const src = tempDir();
      fs.writeFileSync(path.join(src, p.binary), binary, { mode: 0o755 });
      execFileSync('tar', ['-czf', archive, '-C', src, p.binary]);
      fs.rmSync(src, { recursive: true, force: true });
    }
  }
  return dir;
}
