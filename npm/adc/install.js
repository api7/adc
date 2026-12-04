'use strict';

// Replaces the launcher in bin/adc with the native binary so that running adc does not
// start Node.js. Every failure is silent on purpose: the launcher keeps working and
// reports a missing binary itself. Windows keeps the launcher, because the shims that
// npm generates there point to the launcher file.
const fs = require('node:fs');
const path = require('node:path');
const { findBinary } = require('./lib/platform');

function install() {
  if (process.platform === 'win32') return;
  const native = findBinary();
  if (!native) return;

  const dest = path.join(__dirname, 'bin', 'adc');
  const temp = `${dest}.tmp`;
  fs.rmSync(temp, { force: true });
  let linked = false;
  try {
    // A hard link shares the file with the package store, so only link a binary that
    // is already executable and leave its mode alone.
    fs.accessSync(native, fs.constants.X_OK);
    fs.linkSync(native, temp);
    linked = true;
  } catch {
    // Linking failed, for example across file systems. Copy instead.
  }
  if (!linked) {
    fs.copyFileSync(native, temp);
    fs.chmodSync(temp, 0o755);
  }
  // Rename replaces the directory entry and never writes into the shared file.
  fs.renameSync(temp, dest);
}

try {
  install();
} catch (err) {
  console.warn(`@api7/adc: keeping the Node.js launcher, ${err.message}`);
}
