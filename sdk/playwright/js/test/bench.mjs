// The same Playwright code on a browser of this host and on one in a VM, in turns. Then the memory
// of eight browsers of each kind.
//   npx playwright install chromium && node test/bench.mjs [rounds]     on an idle machine
import fs from 'node:fs';
import http from 'node:http';
import { once } from 'node:events';
import { chromium as onHost } from 'playwright';
import { chromium as inVm } from '../index.mjs';

const rounds = Number(process.argv[2] || 20);
const site = http.createServer((request, answer) => {
  answer.setHeader('content-type', 'text/html');
  answer.end(`<title>form</title><input id=name><button onclick="out.textContent = document.querySelector('input').value">go</button>
    <p id=out></p>${'<p>A paragraph of text to lay out and draw.</p>'.repeat(200)}`);
}).listen(0, '127.0.0.1');
await once(site, 'listening');
const { port } = site.address();
const url = `http://localhost:${port}/`;

// What an agent does: look, click, type, look again.
async function steps(page) {
  for (let step = 0; step < 10; step++) {
    await page.fill('#name', `step ${step}`);
    await page.click('button');
    if (await page.textContent('#out') !== `step ${step}`) throw new Error('the page shows something else');
    await page.screenshot();
  }
}

async function once_(launch) {
  const start = performance.now();
  const at = () => performance.now() - start;
  const browser = await launch();
  const launched = at();
  const page = await browser.newPage();
  await page.goto(url);
  await page.screenshot();
  const drawn = at();
  await steps(page);
  const done = at();
  await browser.close();
  return { launch: launched, 'first picture': drawn, '10 steps': done - drawn, close: at() - done };
}

const arms = {
  host: () => onHost.launch(),
  vm: () => inVm.launch({ fcvm: { localhost: [port] } }),
};
const taken = { host: [], vm: [] };
for (const launch of Object.values(arms)) await once_(launch);
for (let round = 0; round < rounds; round++) {
  for (const arm of round % 2 ? ['host', 'vm'] : ['vm', 'host']) taken[arm].push(await once_(arms[arm]));
}
const middle = (values) => values.sort((a, b) => a - b)[values.length >> 1];
for (const [arm, runs] of Object.entries(taken)) {
  const line = Object.keys(runs[0]).map((what) => {
    const values = runs.map((run) => run[what]);
    return [what, { median: Math.round(middle(values)), least: Math.round(values[0]), most: Math.round(values.at(-1)) }];
  });
  console.log(JSON.stringify({ arm, rounds, ms: Object.fromEntries(line) }));
}

// The proportional set size, in MiB, of the processes that descend from this one.
function memory() {
  const parents = new Map();
  for (const pid of fs.readdirSync('/proc').filter((name) => /^\d+$/.test(name))) {
    try {
      parents.set(pid, /^PPid:\s+(\d+)/m.exec(fs.readFileSync(`/proc/${pid}/status`, 'utf8'))[1]);
    } catch { /* it ended */ }
  }
  const ours = (pid) => pid !== undefined && (pid === String(process.pid) || ours(parents.get(pid)));
  let kib = 0;
  for (const [pid, parent] of parents) {
    if (ours(parent)) kib += Number(/^Pss:\s+(\d+)/m.exec(fs.readFileSync(`/proc/${pid}/smaps_rollup`, 'utf8'))[1]);
  }
  return kib / 1024;
}
for (const [arm, launch] of Object.entries(arms)) {
  const open = [];
  for (let at = 0; at < 8; at++) {
    open.push(await launch());
    const page = await open.at(-1).newPage();
    await page.goto(url);
    await page.screenshot();
  }
  console.log(JSON.stringify({ arm, browsers: 8, 'MiB each': Math.round(memory() / 8) }));
  for (const browser of open) await browser.close();
}
site.close();
