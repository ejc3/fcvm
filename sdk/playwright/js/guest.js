// Runs in the VM: one browser behind Playwright's own server. The control port answers, and fcvm
// takes the snapshot, when the browser has drawn a page. What to run comes in a file (vm.js). So a restored VM has a warm browser.
const fs = require('fs');
const http = require('http');
const net = require('net');
const playwright = require('/opt/fcvm/node_modules/playwright-core');
const CONFIG = '/opt/fcvm/config';
const CONTROL = 61901;
// Whoever has the token drives the browser.
let token;
let ready = false;
let host;

async function config() {
  while (!fs.existsSync(CONFIG)) await new Promise((resolve) => { setTimeout(resolve, 20); });
  const given = JSON.parse(fs.readFileSync(CONFIG, 'utf8'));
  fs.unlinkSync(CONFIG);
  return given;
}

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
  if (url.pathname === '/up') return answer.end('up');
  if (url.pathname === '/ready') return answer.writeHead(ready ? 200 : 503).end();
  if (!ready || url.pathname !== `/${token}`) return answer.writeHead(404).end();
  const wanted = url.searchParams.get('localhost');
  await Promise.all(wanted ? wanted.split(',').map(Number).map(forward) : []);
  answer.end('ok');
}

http.createServer((request, answer) => {
  control(request, answer).catch((error) => answer.writeHead(500).end(String(error)));
}).listen(CONTROL, '0.0.0.0');

(async () => {
  const given = await config();
  ({ token, host } = given);
  const { browser, options, ports } = given;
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
  ready = true;
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
