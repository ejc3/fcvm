#!/usr/bin/env node
'use strict';
const { prepare } = require('./index');

const [command, ...browsers] = process.argv.slice(2);
if (command !== 'prepare') {
  console.error('usage: fcvm-playwright prepare [chromium] [firefox] [webkit]');
  process.exit(2);
}
(async () => {
  for (const browser of browsers.length ? browsers : ['chromium']) await prepare(browser);
})().catch((error) => {
  console.error(String(error.message || error));
  process.exit(1);
});
