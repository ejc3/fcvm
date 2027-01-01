'use strict';
// Snapshots of a VM with a running browser, and VMs restored from them.
const { spawn } = require('child_process');
const crypto = require('crypto');
const fs = require('fs');
const http = require('http');
const net = require('net');
const os = require('os');
const path = require('path');

const GUEST = fs.readFileSync(path.join(__dirname, 'guest.js'), 'utf8');
const PORTS = { browser: 61900, control: 61901 };
// Where a rootless VM reaches the host's loopback.
const HOST = '10.0.2.2';
// Gives the VM what guest.js waits for.
const CONFIGURE = 'umask 077; cd /opt/fcvm && printf %s "$FCVM_PLAYWRIGHT" > config.new && mv config.new config';
const PREPARE_MS = 10 * 60 * 1000;
// The Chromium that replaces the image's when both are of this version: bench/chromium-min's build, for arm64 alone.
const CHROMIUM = {
  version: '161.0.8219.4',
  url: 'https://github.com/ejc3/fcvm/releases/download/chromium-min-161.0.8219.4/chromium-min-161.0.8219.4-arm64.tar.zst',
  sha256: '67dc8540bf3d5587f18c862d5580856ca8f9f29e4ce772df1fb056189e889410',
};

const fcvm = () => process.env.FCVM_BIN || 'fcvm';
const cache = () => {
  const root = process.env.XDG_CACHE_HOME || path.join(os.homedir(), '.cache');
  return path.join(root, 'fcvm-playwright');
};

// Runs a command that ends when this process does, however it ends: the shell reads our end of
// its stdin, which the kernel closes, and then stops the command. fcvm removes its VM on SIGTERM.
const UNTIL_WE_END = 'exec 3<&0; "$@" 3<&- </dev/null & p=$!; trap "kill $p; wait $p; exit" TERM;'
  + ' { cat <&3 >/dev/null; kill $p; } & wait $p; s=$?; kill $! 2>/dev/null; exit $s';

function start(args) {
  const child = spawn('sh', ['-c', UNTIL_WE_END, 'sh', fcvm(), ...args], {
    stdio: ['pipe', 'ignore', 'pipe'],
    env: { ...process.env, RUST_LOG: process.env.FCVM_PLAYWRIGHT_LOG || 'error' },
  });
  let said = '';
  child.stderr.setEncoding('utf8').on('data', (text) => { said = (said + text).slice(-4000); });
  child.stdin.on('error', () => {});
  const ended = new Promise((resolve) => {
    child.on('error', (error) => resolve(String(error)));
    child.on('close', () => resolve(said.trim()));
  });
  const handles = [child, child.stdin, child.stderr];
  const stop = () => {
    // Whoever waits for the end gets to see it.
    handles.forEach((handle) => handle.ref());
    child.stdin.end();
    return ended;
  };
  const over = new AbortController();
  const vm = { child, ended, gone: false, over: over.signal, stop };
  ended.then(() => { vm.gone = true; over.abort(); });
  // The VM alone does not keep this process from ending.
  handles.forEach((handle) => handle.unref());
  return vm;
}

function run(args, { umask, env } = {}) {
  return new Promise((resolve, reject) => {
    const command = umask ? ['sh', '-c', `umask ${umask}; exec "$@"`, 'sh', fcvm(), ...args] : [fcvm(), ...args];
    const child = spawn(command[0], command.slice(1), { stdio: ['ignore', 'pipe', 'pipe'], env: { ...process.env, ...env } });
    let out = '';
    let said = '';
    child.stdout.on('data', (text) => { out += text; });
    child.stderr.on('data', (text) => { said = (said + text).slice(-4000); });
    child.on('error', (error) => reject(missing(error)));
    child.on('close', (code) => {
      if (code === 0) resolve(out);
      else reject(new Error(`fcvm ${args.slice(0, 2).join(' ')} failed: ${said.trim()}`));
    });
  });
}

const INSTALL = 'Install it (https://github.com/ejc3/fcvm), or set FCVM_BIN.';

function missing(error) {
  if (error.code !== 'ENOENT') return error;
  return new Error(`fcvm is not on the PATH. ${INSTALL}`);
}

// Why `file` cannot be run, or undefined when it can.
function unrunnable(file) {
  try {
    if (fs.statSync(file).isDirectory()) return 'it is a directory';
    fs.accessSync(file, fs.constants.X_OK);
  } catch (error) {
    if (error.code === 'ENOENT') return 'there is no such file';
    return error.code === 'EACCES' ? 'it is not executable' : error.code;
  }
}

// Fails when fcvm cannot be run. Asked before a VM is wanted: `start` runs it through a shell, whose
// 'not found' would look like a snapshot that is gone.
function found() {
  const bin = fcvm();
  if (bin.includes('/')) {
    const why = unrunnable(bin);
    if (why) throw new Error(`cannot run ${bin} (FCVM_BIN): ${why}. ${INSTALL}`);
    return;
  }
  const dirs = (process.env.PATH ?? '/usr/bin:/bin').split(':');
  if (dirs.every((dir) => unrunnable(path.resolve(dir, bin)))) {
    throw new Error(`${bin} is not on the PATH. ${INSTALL}`);
  }
}

async function freePorts(count) {
  const servers = [];
  for (let at = 0; at < count; at++) {
    const server = net.createServer();
    await new Promise((resolve, reject) => server.on('error', reject).listen(0, '127.0.0.1', resolve));
    servers.push(server);
  }
  const ports = servers.map((server) => server.address().port);
  await Promise.all(servers.map((server) => new Promise((resolve) => server.close(resolve))));
  return ports;
}

const get = (port, where, signal) => new Promise((resolve, reject) => {
  http.get({ port, host: '127.0.0.1', path: where, agent: false, signal }, (answer) => {
    let text = '';
    answer.on('data', (part) => { text += part; });
    answer.on('end', () => (answer.statusCode === 200 ? resolve(text)
      : reject(Object.assign(new Error(`the VM answered ${answer.statusCode}: ${text}`), { answered: answer.statusCode !== 503 }))));
    answer.on('error', reject);
  }).on('error', reject);
});

// Ask until the VM answers; 503 is not yet. Fails when the VM ends or the time is up.
async function answer(vm, port, where, ms) {
  const deadline = Date.now() + ms;
  for (;;) {
    if (vm.gone) throw new Error(`the VM did not start: ${await vm.ended}`);
    try {
      const left = AbortSignal.timeout(Math.max(1, Math.min(deadline - Date.now(), 0x7fffffff)));
      return await get(port, where, AbortSignal.any([left, vm.over]));
    } catch (error) {
      if (error.answered) throw error;
      if (vm.gone) continue;
      if (Date.now() >= deadline) throw Object.assign(new Error(`the VM did not answer in ${ms} ms`), { late: true });
      await new Promise((resolve) => setTimeout(resolve, 2));
    }
  }
}

const publish = ([browser, control]) =>
  `127.0.0.1:${browser}:${PORTS.browser},127.0.0.1:${control}:${PORTS.control}`;

function describe({ version, browser, options, cpu = 4, memory = 2048 }) {
  const named = process.env.FCVM_PLAYWRIGHT_IMAGE;
  const image = named || `mcr.microsoft.com/playwright:v${version}-noble`;
  // An image that was named keeps its browsers. A channel is another program than the headless shell that we build.
  const ours = process.arch === 'arm64' && browser === 'chromium' && !named && !options.channel;
  const what = { version, browser, options, cpu, memory, image, guest: GUEST, chromium: ours ? CHROMIUM : undefined };
  const key = crypto.createHash('sha256').update(JSON.stringify(what)).digest('hex').slice(0, 16);
  const tag = `playwright-${browser}-${version.replaceAll('.', '-')}-${key}`;
  return { ...what, tag, file: path.join(cache(), `${tag}.json`) };
}

const read = (file) => {
  try {
    return JSON.parse(fs.readFileSync(file, 'utf8'));
  } catch {
    return undefined;
  }
};

// Boot a VM with the browser and keep its snapshot. Under the snapshot's lock, see `prepared`.
async function prepare(wanted) {
  const token = crypto.randomBytes(16).toString('hex');
  const ports = await freePorts(2);
  const config = { browser: wanted.browser, options: wanted.options, chromium: wanted.chromium, ports: PORTS, host: HOST, token };
  const name = `${wanted.tag}-prepare-${process.pid}`;
  const install = `npm install --silent --no-save --prefix /opt/fcvm playwright-core@${wanted.version}`;
  const vm = start(['podman', 'run', '--name', name, '--rootless-stack', 'tun', '--no-snapshot',
    '--cpu', String(wanted.cpu), '--mem', String(wanted.memory), '--host-loopback-ports', '',
    '--publish', publish(ports),
    '--health-check', `http://localhost:${PORTS.control}/ready`,
    wanted.image, 'sh', '-c', `${install} && exec node -e "$0"`, wanted.guest]);
  try {
    await answer(vm, ports[1], '/up', PREPARE_MS);
    // Every user of this host can read a command's arguments, and the options may have a password.
    await run(['exec', '--name', name, '--env', 'FCVM_PLAYWRIGHT', '--', 'sh', '-c', CONFIGURE],
      { env: { FCVM_PLAYWRIGHT: JSON.stringify(config) } });
    await answer(vm, ports[1], '/ready', PREPARE_MS);
    // The memory image has the token in it, and whatever the browser had.
    await run(['snapshot', 'create', name, '--tag', wanted.tag], { umask: '077' });
    // The token lets whoever has it drive the browser.
    const partial = `${wanted.file}.${process.pid}`;
    fs.writeFileSync(partial, JSON.stringify({ tag: wanted.tag, token }), { mode: 0o600 });
    fs.renameSync(partial, wanted.file);
  } finally {
    await vm.stop();
  }
}

// The snapshot for `wanted`, made now if there is none, or only the one with the token `stale`. One
// process makes it and the others wait.
async function prepared(wanted, stale) {
  const made = () => {
    const snapshot = read(wanted.file);
    return snapshot?.token === stale ? undefined : snapshot;
  };
  if (made()) return made();
  fs.mkdirSync(cache(), { recursive: true, mode: 0o700 });
  const holder = spawn('flock', [`${wanted.file}.lock`, 'sh', '-c', 'echo held; cat'], {
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  try {
    await new Promise((resolve, reject) => {
      holder.on('error', reject).stdout.once('data', resolve);
      holder.on('close', () => reject(new Error(`cannot lock ${wanted.file}.lock`)));
    });
    if (!made()) {
      process.stderr.write(`fcvm-playwright: preparing ${wanted.browser} ${wanted.version}, once\n`);
      await prepare(wanted);
    }
    return made();
  } finally {
    holder.stdin.end();
  }
}

// A new VM with a browser. `localhost` are the ports of this host's loopback that it reaches.
async function restore(wanted, { localhost = [], timeout = 30000 } = {}) {
  found();
  let snapshot = await prepared(wanted);
  for (let attempt = 1; ; attempt++) {
    const ports = await freePorts(2);
    const name = `playwright-${crypto.randomBytes(6).toString('hex')}`;
    const vm = start(['snapshot', 'run', '--snapshot', snapshot.tag, '--name', name,
      '--rootless-stack', 'tun', '--no-dirty-tracking', '--publish', publish(ports),
      '--host-loopback-ports', localhost.join(',')]);
    try {
      await answer(vm, ports[1], `/${snapshot.token}?localhost=${localhost.join(',')}`, timeout);
      return { ...vm, vm, name, endpoint: `ws://127.0.0.1:${ports[0]}/${snapshot.token}` };
    } catch (error) {
      const said = await vm.stop();
      if (attempt === 3 || error.late) throw error;
      // Someone took a port meanwhile. Otherwise the snapshot is gone, or another fcvm's.
      if (!/address (already )?in use|os error 98/i.test(said)) snapshot = await prepared(wanted, snapshot.token);
    }
  }
}

// Make the snapshot, also if there is one.
const renew = async (wanted) => {
  found();
  return prepared(wanted, read(wanted.file)?.token);
};

module.exports = { PORTS, answer, describe, renew, restore };
