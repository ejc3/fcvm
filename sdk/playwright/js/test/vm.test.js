'use strict';
// Needs KVM, `fcvm` (or FCVM_BIN) after `fcvm setup`, and the network the first time.
const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const { once } = require('node:events');
const { after, before, describe, test } = require('node:test');
const { version } = require('playwright/package.json');
const fcvm = require('../index');

const GUARD = { timeout: 180000 };
let site;
before(async () => {
  site = http.createServer((request, answer) => {
    answer.setHeader('content-type', 'text/html');
    answer.end(`<title>host</title><h1>${request.url}</h1>
      <a download="note.txt" href="data:text/plain,downloaded">save</a><input type=file>`);
  }).listen(0, '127.0.0.1');
  await once(site, 'listening');
});
after(() => site.close());

for (const name of ['chromium', 'firefox', 'webkit']) {
  describe(name, GUARD, () => {
    test('locators, a page of this host, a download, an upload and a picture', async () => {
      const { port } = site.address();
      const browser = await fcvm[name].launch({ fcvm: { localhost: [port] } });
      try {
        const page = await browser.newPage();
        await page.goto(`http://localhost:${port}/hello`);
        assert.equal(await page.getByRole('heading').innerText(), '/hello');
        assert.equal(await page.evaluate(() => isSecureContext), true);
        await page.locator('input').setInputFiles({ name: 'a.txt', mimeType: 'text/plain', buffer: Buffer.from('up') });
        assert.equal(await page.evaluate(() => document.querySelector('input').files[0].text()), 'up');
        const [download] = await Promise.all([page.waitForEvent('download'), page.click('a')]);
        const saved = await download.createReadStream();
        assert.equal(Buffer.concat(await saved.toArray()).toString(), 'downloaded');
        assert.equal((await page.screenshot()).subarray(1, 4).toString(), 'PNG');
      } finally {
        await browser.close();
      }
      assert.equal(browser.isConnected(), false);
    });
  });
}

// The MiB of their own that the VMs which this process started have written.
function written(root) {
  const processes = fs.readdirSync('/proc').filter((name) => /^\d+$/.test(name)).flatMap((pid) => {
    try {
      const status = fs.readFileSync(`/proc/${pid}/status`, 'utf8');
      return [{ pid: Number(pid), name: /^Name:\s+(.*)/m.exec(status)[1], parent: Number(/^PPid:\s+(\d+)/m.exec(status)[1]) }];
    } catch {
      return [];
    }
  });
  const under = (parent) => processes.filter((one) => one.parent === parent).flatMap((one) => [one, ...under(one.pid)]);
  return under(root).filter(({ name }) => name.startsWith('firecracker'))
    .reduce((sum, { pid }) => sum + Number(/^Private_Dirty:\s+(\d+)/m.exec(fs.readFileSync(`/proc/${pid}/smaps_rollup`, 'utf8'))[1]), 0) / 1024;
}

describe('the Chromium in the VM', GUARD, () => {
  const program = async (options) => {
    const browser = await fcvm.chromium.launch(options);
    try {
      const cdp = await browser.newBrowserCDPSession();
      return (await cdp.send('SystemInfo.getInfo')).commandLine.split(' ')[0];
    } finally {
      await browser.close();
    }
  };

  test("is fcvm's build on arm64, and Playwright's elsewhere", async () => {
    assert.match(await program(), process.arch === 'arm64' ? /^\/opt\/fcvm\/chromium\// : /^\/ms-playwright\//);
  });

  // What the VM writes is its own; the rest of its memory is one copy for all VMs of the snapshot. A file unpacked or a
  // download held just before the snapshot was 300 MiB more of it in every VM.
  test('leaves most of the memory shared with the snapshot', async () => {
    const browser = await fcvm.chromium.launch();
    try {
      const page = await browser.newPage();
      await page.goto('data:text/html,<h1>ready</h1>');
      await new Promise((resolve) => { setTimeout(resolve, 1500); });
      const own = written(process.pid);
      assert.ok(own > 1 && own < 150, `the VM wrote ${own} MiB`);
    } finally {
      await browser.close();
    }
  });

  test('is that of an image that was named', async () => {
    process.env.FCVM_PLAYWRIGHT_IMAGE = `mcr.microsoft.com/playwright:v${version}-noble`;
    try {
      assert.match(await program(), /^\/ms-playwright\//);
    } finally {
      delete process.env.FCVM_PLAYWRIGHT_IMAGE;
    }
  });
});

describe('isolation', GUARD, () => {
  test('a port of this host that was not named is refused', async () => {
    const browser = await fcvm.chromium.launch();
    try {
      const page = await browser.newPage();
      const { port } = site.address();
      for (const host of ['localhost', '127.0.0.1', '10.0.2.2']) {
        await assert.rejects(page.goto(`http://${host}:${port}/`), /ERR_/, host);
      }
    } finally {
      await browser.close();
    }
  });

  test('two VMs of one snapshot have other random numbers and share no storage', async () => {
    const { port } = site.address();
    const browsers = await Promise.all([1, 2].map(() => fcvm.chromium.launch({ fcvm: { localhost: [port] } })));
    try {
      const seen = [];
      for (const browser of browsers) {
        const page = await browser.newPage();
        await page.goto(`http://localhost:${port}/`);
        assert.equal(await page.evaluate(() => localStorage.getItem('mine')), null);
        await page.evaluate(() => localStorage.setItem('mine', 'yes'));
        seen.push(await page.evaluate(() => [crypto.randomUUID(), String(Math.random())]));
        const late = Date.now() - await page.evaluate(() => Date.now());
        assert.ok(Math.abs(late) < 2000, `the VM's clock is off by ${late} ms`);
      }
      assert.notEqual(seen[0][0], seen[1][0]);
      assert.notEqual(seen[0][1], seen[1][1]);
    } finally {
      await Promise.all(browsers.map((browser) => browser.close()));
    }
  });
});

test('Playwright Test runs its workers on VMs', GUARD, async (t) => {
  const free = http.createServer().listen(0, '127.0.0.1');
  await once(free, 'listening');
  const { port } = free.address();
  await new Promise((resolve) => free.close(resolve));
  const output = fs.mkdtempSync(path.join(os.tmpdir(), 'fcvm-playwright-'));
  t.after(() => fs.rmSync(output, { recursive: true }));
  const runner = path.join(__dirname, 'runner');
  const run = spawn(process.execPath, [require.resolve('@playwright/test/cli'), 'test', '-c', runner], {
    env: { ...process.env, PORT: String(port), OUTPUT: output, NODE_OPTIONS: '' }, stdio: ['ignore', 'pipe', 'inherit'],
  });
  const said = Buffer.concat(await run.stdout.toArray()).toString();
  assert.match(said, /8 passed/, said);
  const kept = fs.readdirSync(output, { recursive: true });
  assert.equal(kept.filter((name) => name.endsWith('trace.zip')).length, 8);
  assert.equal(kept.filter((name) => name.endsWith('.webm') && !name.endsWith('mine.webm')).length >= 8, true, kept.join());
});

const vms = (name) => {
  const listed = require('node:child_process').execFileSync(process.env.FCVM_BIN || 'fcvm', ['ls', '--json']);
  return JSON.parse(listed).filter((vm) => vm.name === name);
};

for (const [use, said] of [[{ headless: false }, /has no window/], [{ channel: 'chrome' }, /no channel 'chrome'/]]) {
  test(`Playwright Test refuses ${JSON.stringify(use)}`, GUARD, async () => {
    const out = fs.mkdtempSync(path.join(os.tmpdir(), 'fcvm-playwright-'));
    const config = `${__dirname}/runner/refused.config.js`;
    const run = spawn(process.execPath, [require.resolve('@playwright/test/cli'), 'test', '-c', config, '-g', 'one'], {
      env: { ...process.env, OUTPUT: out, USE: JSON.stringify(use) },
      stdio: ['ignore', 'pipe', 'inherit'],
    });
    const text = (await run.stdout.toArray()).join('');
    fs.rmSync(out, { recursive: true });
    assert.match(text, said);
  });
}

describe('the end', GUARD, () => {
  test('a program goes on after it closed its last browser', async () => {
    const script = `(async () => {
      const browser = await require('./index').chromium.launch();
      await browser.close();
      console.log('closed');
    })();`;
    const user = spawn(process.execPath, ['-e', script], { cwd: `${__dirname}/..`, stdio: ['ignore', 'pipe', 'inherit'] });
    assert.equal((await user.stdout.toArray()).join(''), 'closed\n');
  });

  test('a VM ends with a process that was killed', async () => {
    const script = `const { restore, describe } = require('./vm');
      const { version } = require('playwright/package.json');
      restore(describe({ version, browser: 'chromium', options: {} })).then((vm) => {
        console.log(JSON.stringify({ name: vm.name, pid: vm.vm.child.pid })); setInterval(() => {}, 1e6); });`;
    const user = spawn(process.execPath, ['-e', script], { cwd: `${__dirname}/..`, stdio: ['ignore', 'pipe', 'inherit'] });
    const { name, pid } = JSON.parse(String((await once(user.stdout, 'data'))[0]));
    assert.equal(vms(name).length, 1);
    // The shell that watches for our end holds this pipe's other end until the VM is gone.
    const watch = spawn('tail', ['--pid', String(pid), '-f', '/dev/null'], { stdio: 'ignore' });
    user.kill('SIGKILL');
    await once(watch, 'close');
    assert.deepEqual(vms(name), []);
  });

  test('no other user of this host gets at the token or the options', async () => {
    const password = 'example-password';
    const given = { proxy: { server: 'http://127.0.0.1:9', username: 'example', password } };
    const making = fcvm.prepare('chromium', given);
    let done = false;
    making.finally(() => { done = true; }).catch(() => {});
    let watched = 0;
    while (!done) {
      for (const pid of fs.readdirSync('/proc').filter((name) => /^\d+$/.test(name))) {
        let line = '';
        try { line = fs.readFileSync(`/proc/${pid}/cmdline`, 'utf8'); } catch { /* it ended */ }
        assert.ok(!line.includes(password), 'a password among the arguments');
        if (!line.includes('playwright-chromium') || !line.includes('-prepare-')) continue;
        watched += 1;
        assert.doesNotMatch(line, /"token"/);
      }
      await new Promise((resolve) => { setTimeout(resolve, 200); });
    }
    await making;
    assert.notEqual(watched, 0);
    const { describe: wanted } = require('../vm');
    const { tag } = wanted({ version: require('playwright/package.json').version, browser: 'chromium', options: given });
    const data = process.env.FCVM_DATA_DIR || '/mnt/fcvm-btrfs';
    assert.equal(fs.statSync(path.join(data, 'snapshots', tag)).mode & 0o077, 0);
  });

  test('a snapshot that is gone is made again', async () => {
    const run = (...args) => require('node:child_process').execFileSync(process.env.FCVM_BIN || 'fcvm', args);
    const options = { args: ['--force-color-profile=srgb'] };
    await (await fcvm.chromium.launch(options)).close();
    const { describe: named } = require('../vm');
    const { version } = require('playwright/package.json');
    run('snapshots', 'delete', '--force', named({ version, browser: 'chromium', options }).tag);
    const browser = await fcvm.chromium.launch(options);
    assert.equal(browser.isConnected(), true);
    await browser.close();
  });

  test('a VM that takes a connection and says nothing is given up', async () => {
    const { answer } = require('../vm');
    const mute = require('node:net').createServer(() => {}).listen(0, '127.0.0.1');
    await once(mute, 'listening');
    const guard = new Promise((resolve) => { setTimeout(resolve, 5000, 'still waiting'); });
    const alive = { gone: false, over: new AbortController().signal };
    const given = answer(alive, mute.address().port, '/', 200).catch((error) => error.message);
    assert.match(await Promise.race([given, guard]), /did not answer in 200 ms/);
    // One that ends meanwhile is not waited for either.
    const ends = new AbortController();
    const vm = { gone: false, over: ends.signal, ended: Promise.resolve('it fell over') };
    setTimeout(() => { vm.gone = true; ends.abort(); }, 100);
    const said = answer(vm, mute.address().port, '/', 60000).catch((error) => error.message);
    assert.match(await Promise.race([said, guard]), /it fell over/);
    mute.close();
  });

  test('a port that the VM uses itself is refused', async () => {
    for (const port of [61900, 61901]) {
      await assert.rejects(fcvm.chromium.launch({ fcvm: { localhost: [port] } }), /uses port/);
    }
  });

  test('what a VM cannot do is refused', async () => {
    await assert.rejects(fcvm.chromium.launch({ headless: false }), /no window/);
    await assert.rejects(fcvm.chromium.launch({ channel: 'chrome' }), /channel/);
    await assert.rejects(fcvm.chromium.launch({ executablePath: '/bin/true' }), /executablePath/);
    await assert.rejects(fcvm.chromium.launchPersistentContext('/tmp/x'), /not supported/);
    await assert.rejects(fcvm.chromium.launch({ fcvm: { localhost: [0] } }), /ports/);
  });
});
