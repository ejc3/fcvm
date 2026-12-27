'use strict';
// What `launch` is given, as a snapshot to restore and what is this one VM's.
const { PORTS, describe } = require('./vm');

// What `launch` takes and a browser in a VM has no use for, or cannot do.
const IGNORED = ['handleSIGINT', 'handleSIGTERM', 'handleSIGHUP'];
const REFUSED = ['executablePath', 'downloadsPath', 'tracesDir', 'artifactsDir', 'devtools'];

// The ports named in the code, or else in the environment.
function ports(named = process.env.FCVM_PLAYWRIGHT_LOCALHOST || []) {
  const all = (Array.isArray(named) ? named : String(named).split(',')).map(Number);
  for (const port of all) {
    if (!Number.isInteger(port) || port < 1 || port > 65535) throw new Error(`fcvm-playwright: \`localhost\` takes ports, not ${port}`);
    if (Object.values(PORTS).includes(port)) throw new Error(`fcvm-playwright: the VM itself uses port ${port}. Use another on this host`);
  }
  return [...new Set(all)];
}

function split(version, browser, given = {}) {
  const { fcvm = {}, headless = true, timeout = 30000, slowMo, logger, ...options } = given;
  if (!headless) throw new Error('fcvm-playwright: a browser in a VM has no window, so `headless: false` is refused');
  if (options.channel && options.channel !== 'chromium') {
    throw new Error(`fcvm-playwright: the VM has Playwright's own browsers and no channel '${options.channel}'`);
  }
  for (const name of REFUSED) {
    if (options[name] !== undefined) throw new Error(`fcvm-playwright: \`${name}\` is a path or a window on this host, and the browser is in a VM`);
  }
  for (const name of IGNORED) delete options[name];
  const { cpu, memory, localhost } = fcvm;
  return {
    wanted: describe({ version, browser, options, cpu, memory }),
    localhost: ports(localhost),
    connect: { timeout, slowMo, logger },
  };
}

module.exports = { ports, split };
