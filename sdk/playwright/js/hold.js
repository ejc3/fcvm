'use strict';
// For the Python package: a VM for one `launch`, until stdin ends. Says where its browser is.
const { split } = require('./options');
const { renew, restore } = require('./vm');

const { version, browser, options, prepare } = JSON.parse(process.argv[2]);
(async () => {
  const { wanted, localhost, connect } = split(version, browser, options);
  if (prepare) {
    await renew(wanted);
    return console.log('{}');
  }
  const vm = await restore(wanted, { localhost, timeout: connect.timeout || 0x7fffffff });
  console.log(JSON.stringify({ endpoint: vm.endpoint, connect }));
  process.stdin.resume().on('end', () => vm.stop());
})().catch((error) => {
  console.log(JSON.stringify({ error: String(error.message || error) }));
  process.exitCode = 1;
});
