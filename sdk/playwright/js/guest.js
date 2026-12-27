// Runs in the VM: one browser behind Playwright's own server. The control port answers, and fcvm
// takes the snapshot, when the browser has drawn a page. So a restored VM has a warm browser.
const crypto = require('crypto');
const fs = require('fs');
const http = require('http');
const net = require('net');
const playwright = require('/opt/fcvm/node_modules/playwright-core');
const { browser, options, ports, host } = JSON.parse(process.env.FCVM_PLAYWRIGHT);
// Whoever has it drives the browser.
const token = crypto.randomBytes(16).toString('hex');
fs.writeFileSync('/opt/fcvm/token', token, { mode: 0o600 });

// localhost:PORT in the VM leads to the same port of the host's loopback. fcvm refuses the
// ports that this VM was not given, whatever is asked for here.
function forward(port) {
  const listen = (address) =>
    new Promise((resolve, reject) => {
      const server = net.createServer({ allowHalfOpen: true }, (client) => {
        const up = net.connect({ port, host, allowHalfOpen: true });
        client.pipe(up).pipe(client);
        client.on('error', () => up.destroy());
        up.on('error', () => client.destroy());
      });
      server.on('error', reject).listen(port, address, resolve);
    });
  return Promise.all([listen('127.0.0.1'), listen('::1').catch(() => {})]);
}

async function control(request, answer) {
  const url = new URL(request.url, 'http://vm');
  if (url.pathname === '/ready') return answer.end('ready');
  if (url.pathname !== `/${token}`) return answer.writeHead(404).end();
  const wanted = url.searchParams.get('localhost');
  await Promise.all(wanted ? wanted.split(',').map(Number).map(forward) : []);
  answer.end('ok');
}

(async () => {
  const server = await playwright[browser].launchServer({
    ...options, host: '0.0.0.0', port: ports.browser, wsPath: `/${token}`,
  });
  server.on('close', () => process.exit(1));
  const client = await playwright[browser].connect(`ws://127.0.0.1:${ports.browser}/${token}`);
  const page = await client.newPage();
  await page.setContent('<h1>warm</h1><button>go</button><input>');
  await page.click('button');
  await page.fill('input', 'text');
  await page.screenshot();
  await client.close();
  http.createServer((request, answer) => {
    control(request, answer).catch((error) => answer.writeHead(500).end(String(error)));
  }).listen(ports.control, '0.0.0.0');
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
