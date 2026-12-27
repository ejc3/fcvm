'use strict';
// Playwright Test with each worker's browser in a microVM. A `baseURL` on localhost is reachable.
const base = require('@playwright/test');
const fcvm = require('./index');
const { ports } = require('./options');

const LOCAL = ['localhost', '127.0.0.1', '[::1]'];
function portOf(url) {
  if (!url) return [];
  const { protocol, hostname, port } = new URL(url);
  return LOCAL.includes(hostname) ? [Number(port) || (protocol === 'https:' ? 443 : 80)] : [];
}

const test = base.test.extend({
  browser: [async ({ browserName, launchOptions, headless, channel }, use, info) => {
    const given = launchOptions?.fcvm || {};
    const localhost = [...ports(given.localhost), ...portOf(info.project.use.baseURL)];
    const browser = await fcvm[browserName].launch({ ...launchOptions, headless, channel, fcvm: { ...given, localhost } });
    await use(browser);
    await browser.close();
  }, { scope: 'worker', timeout: 0 }],
});

module.exports = { ...base, test, default: test };
