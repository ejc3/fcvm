'use strict';
// For the Python package: a VM for one `launch`, until stdin ends. Its first line is what to launch,
// which may have a password. Says where the browser is.
const readline = require('readline');
const { split } = require('./options');
const { renew, restore } = require('./vm');

let vm;
async function hold(line) {
  const { version, browser, options, prepare } = JSON.parse(line);
  const { wanted, localhost, connect } = split(version, browser, options);
  if (prepare) {
    await renew(wanted);
    return console.log('{}');
  }
  vm = await restore(wanted, { localhost, timeout: connect.timeout || 0x7fffffff });
  console.log(JSON.stringify({ endpoint: vm.endpoint, connect }));
}

readline.createInterface({ input: process.stdin })
  .once('line', (line) => hold(line).catch((error) => {
    console.log(JSON.stringify({ error: String(error.message || error) }));
    process.exitCode = 1;
    process.stdin.destroy();
  }))
  .on('close', () => {
    if (vm) return vm.stop();
    // What it started ends with it.
    process.exit(1);
  });
