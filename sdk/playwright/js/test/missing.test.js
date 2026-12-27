'use strict';
// What `launch` and `prepare` say when fcvm cannot be run. Needs no VM and no packages.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { after, before, beforeEach, test } = require('node:test');
const { describe, renew, restore } = require('../vm');

const GUARD = { timeout: 60000 };
let dir, wanted, written;
const stderr = process.stderr.write;

before(() => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), 'fcvm-missing-'));
  process.env.XDG_CACHE_HOME = dir;
  wanted = describe({ version: '1.66.1', browser: 'chromium', options: {} });
  fs.mkdirSync(path.dirname(wanted.file), { recursive: true });
  fs.mkdirSync(path.join(dir, 'a-directory'));
  fs.writeFileSync(path.join(dir, 'not-executable'), '#!/bin/sh\n', { mode: 0o644 });
});
after(() => fs.rmSync(dir, { recursive: true, force: true }));
beforeEach(() => {
  // A snapshot exists, so a launch has one to restore, or to take for stale.
  fs.writeFileSync(wanted.file, JSON.stringify({ tag: wanted.tag, token: 'made-before' }));
  written = '';
});

// The message of the failure, with nothing prepared on the way to it.
async function refused(call) {
  let said;
  process.stderr.write = (text) => { written += text; return true; };
  try {
    await assert.rejects(call, (error) => {
      assert.match(error.message, /https:\/\/github\.com\/ejc3\/fcvm/);
      assert.match(error.message, /FCVM_BIN/);
      said = error.message;
      return true;
    });
  } finally {
    process.stderr.write = stderr;
  }
  assert.doesNotMatch(written, /preparing/);
  return said;
}

for (const [what, bin, reason] of [
  ['that is not there', 'nope/fcvm', /no such file/],
  ['that is not executable', 'not-executable', /not executable/],
  ['that is a directory', 'a-directory', /is a directory/],
]) {
  for (const [how, call] of [['launch', () => restore(wanted)], ['prepare', () => renew(wanted)]]) {
    test(`${how} with an FCVM_BIN ${what}`, GUARD, async () => {
      process.env.FCVM_BIN = path.join(dir, bin);
      const said = await refused(call);
      assert.ok(said.includes(process.env.FCVM_BIN), said);
      assert.match(said, reason);
    });
  }
}

test('launch with no fcvm on the PATH', GUARD, async () => {
  delete process.env.FCVM_BIN;
  const before = process.env.PATH;
  // What the package runs besides fcvm, and no fcvm.
  const bin = path.join(dir, 'bin');
  fs.mkdirSync(bin);
  for (const tool of ['sh', 'cat', 'flock']) fs.symlinkSync(`/usr/bin/${tool}`, path.join(bin, tool));
  process.env.PATH = bin;
  try {
    assert.match(await refused(() => restore(wanted)), /fcvm is not on the PATH/);
  } finally {
    process.env.PATH = before;
  }
});
