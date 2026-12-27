'use strict';
// Playwright whose browsers each run in a microVM of their own.
const playwright = require('playwright');
const { version } = require('playwright/package.json');
const { split } = require('./options');
const { renew, restore } = require('./vm');

async function launch(browser, given) {
  const { wanted, localhost, connect } = split(version, browser, given);
  const vm = await restore(wanted, { localhost, timeout: connect.timeout || 0x7fffffff });
  let remote;
  try {
    remote = await playwright[browser].connect(vm.endpoint, connect);
  } catch (error) {
    await vm.stop();
    throw error;
  }
  const close = remote.close.bind(remote);
  remote.close = async (options) => {
    await close(options).catch((error) => { if (remote.isConnected()) throw error; });
    await vm.stop();
  };
  remote[Symbol.asyncDispose] = () => remote.close();
  remote.on('disconnected', () => vm.stop());
  return remote;
}

const instead = (name) => () => Promise.reject(new Error(
  `fcvm-playwright: \`${name}\` is not supported. Use \`launch\`, or \`${name}\` from 'playwright'.`));

const inVm = (browser) => new Proxy(playwright[browser], {
  get(type, name) {
    if (name === 'launch') return (options) => launch(browser, options);
    if (name === 'launchServer' || name === 'launchPersistentContext') return instead(name);
    const value = Reflect.get(type, name, type);
    return typeof value === 'function' ? value.bind(type) : value;
  },
});

module.exports = {
  ...playwright,
  devices: playwright.devices,
  chromium: inVm('chromium'),
  firefox: inVm('firefox'),
  webkit: inVm('webkit'),
  prepare: async (browser = 'chromium', options) => { await renew(split(version, browser, options).wanted); },
};
