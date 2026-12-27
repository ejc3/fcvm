// Time from starting a fresh browser to holding its screenshot (a complete PNG), one page at a
// time, the arms interleaved. See README.md; run.sh writes the arms file and calls this.
//   node bench.mjs --suite blood|sites --arms FILE --out DIR --reps N [--memory] [--pictures]
import fs from 'node:fs'; import os from 'node:os'; import { spawn, execFileSync } from 'node:child_process'; import { once } from 'node:events'; import { parseArgs } from 'node:util';

const { values: opt } = parseArgs({ options: { suite: { type: 'string' }, arms: { type: 'string' }, out: { type: 'string' }, reps: { type: 'string', default: '10' },
  warm: { type: 'string', default: '2' }, pictures: { type: 'boolean' }, memory: { type: 'boolean' } } });
const cfg = JSON.parse(fs.readFileSync(opt.arms)), ARMS = cfg.arms, OUT = opt.out, REPO = cfg.repo;
const pool = () => JSON.parse(execFileSync(cfg.fcvm, ['netpool', 'stats'])), before = pool(); let tuns = 0;
const { visual } = await import(REPO + '/tests/lab/score.mjs'), { flags, pngOK } = await import(REPO + '/bench/browsers.mjs');
const now = () => performance.now(), sleep = (ms) => new Promise((r) => setTimeout(r, ms));
fs.mkdirSync(OUT + '/png', { recursive: true });
const tmp = fs.mkdtempSync('/dev/shm/bb-'), env = { ...process.env, RUST_LOG: 'fcvm=warn', TZ: 'UTC' };
const row = (o) => fs.appendFileSync(OUT + '/rows.jsonl', JSON.stringify(o) + '\n');
const file = (p, what) => `${OUT}/png/${p.id.replaceAll('/', '_')}.${what}.png`;

// The pages. `blood`: the 40 of Blood Browser's own benchmark, from its lab server on the host's
// loopback, which a guest reaches at 10.0.2.2. `sites`: this repository's recorded sites.
let pages;
if (opt.suite === 'blood') {
  const { ids } = await import(REPO + '/bench/pages.mjs'), { corpus } = await import(REPO + '/tests/corpus/corpus.mjs'), { serve } = await import(REPO + '/tests/lab/server.mjs');
  const all = corpus(), port = cfg.lab_port;
  pages = ids.map((id) => { const p = all.find((q) => q.id === id); if (!p) throw Error('page not built: ' + id); return { ...p, host: `http://127.0.0.1:${port}${p.path}`, guest: `http://10.0.2.2:${port}${p.path}` }; });
  await serve({ port });
} else {
  pages = cfg.sites.map((u) => ({ id: u.replace(/^https:\/\//, '').replace(/\/+$/, ''), host: u, guest: u, width: 1280, height: 800 }));
}

class Cdp {
  constructor(ws) { this.ws = ws; this.n = 0; this.waiting = new Map(); this.on = () => {}; ws.onmessage = (m) => { const d = JSON.parse(m.data); if (!d.id) return this.on(d); const w = this.waiting.get(d.id); this.waiting.delete(d.id); d.error ? w.reject(Error(d.error.message)) : w.resolve(d.result); };
    ws.onclose = () => { for (const w of this.waiting.values()) w.reject(Error(this.late || 'connection closed')); }; }
  // A browser that stops answering fails its page: the connection is closed, which rejects every request on it.
  send(method, params = {}) { const id = ++this.n, w = Promise.withResolvers(), late = setTimeout(() => { this.late = `${method}: no answer in 60 s`; this.ws.close(); }, 60000);
    this.waiting.set(id, w); this.ws.send(JSON.stringify({ id, method, params })); const got = w.promise.finally(() => clearTimeout(late)); got.catch(() => {}); return got; } // sent together, they fail together, and one is awaited
}
// The port's forwarder can accept before the guest runs, and a SYN sent then is only sent again a
// second later. So start another attempt every few ms and keep the first that answers.
async function first(attempt, drop, ms = 60000) {
  const got = Promise.withResolvers(), end = now() + ms; let done = false, last;
  (async () => { while (!done && now() < end) { attempt().then((v) => { if (done) return drop(v); done = true; got.resolve(v); }, (e) => { last = e; }); await sleep(4); }
    if (!done) { done = true; got.reject(Error('no answer: ' + (last?.message || ''))); } })();
  return got.promise;
}
const socket = (url) => new Promise((ok, no) => { const ws = new WebSocket(url); ws.onopen = () => ok(ws); ws.onerror = (e) => no(Error(e.message || 'ws')); });
const target = async (port) => (await (await fetch(`http://127.0.0.1:${port}/json/list`, { signal: AbortSignal.timeout(500) })).json()).find((t) => t.type === 'page').id;

// One screenshot from the page a Chromium has open. The page's id is part of a snapshot, so every
// clone of one has the same: `id` is looked up once per arm and used directly after that.
async function chromium(p, url, port, id, fonts = true) {
  const c = new Cdp(await first(() => socket(`ws://127.0.0.1:${port}/devtools/page/${id}`), (ws) => ws.close())), ready = now();
  let loader; const loaded = new Set(), done = Promise.withResolvers();
  c.on = (e) => { if (e.method === 'Page.lifecycleEvent' && e.params.name === 'load') { loaded.add(e.params.loaderId); if (e.params.loaderId === loader) done.resolve(); } };
  // sent together: Chromium answers one session's commands in order
  const setup = [c.send('Page.enable'), c.send('Page.setLifecycleEventsEnabled', { enabled: true }), c.send('Emulation.setDeviceMetricsOverride', { width: p.width, height: p.height, deviceScaleFactor: 1, mobile: false }),
    ...(fonts ? [c.send('Page.setFontFamilies', { fontFamilies: { standard: 'Liberation Serif', serif: 'Liberation Serif', sansSerif: 'Liberation Sans', fixed: 'Liberation Mono' } })] : [])];
  const nav = await c.send('Page.navigate', { url }); await Promise.all(setup);
  if (nav.errorText) throw Error(nav.errorText);
  loader = nav.loaderId; if (!loaded.has(loader)) await Promise.race([done.promise, sleep(60000).then(() => { throw Error('no load event'); })]);
  const shot = await c.send('Page.captureScreenshot', { format: 'png', captureBeyondViewport: false, optimizeForSpeed: true });
  c.ws.close();
  return { png: Buffer.from(shot.data, 'base64'), ready };
}
async function blood(p, url, port) {
  await first(async () => { const r = await fetch(`http://127.0.0.1:${port}/health`, { signal: AbortSignal.timeout(60000) }); await r.arrayBuffer(); return r; }, () => {}); const ready = now();
  const r = await fetch(`http://127.0.0.1:${port}/v1/screenshot`, { method: 'POST', headers: { 'content-type': 'application/json' }, signal: AbortSignal.timeout(60000), body: JSON.stringify({ url, width: p.width, height: p.height, scale: 1, wait_until: 'load', timeout_ms: 60000 }) });
  if (!r.ok) throw Error(`HTTP ${r.status} ${(await r.text()).slice(0, 200)}`);
  return { png: Buffer.from(await r.arrayBuffer()), ready };
}

let port = cfg.first_port; const ports = () => { port = port >= cfg.first_port + 5000 ? cfg.first_port : port + 1; return port; };
const targets = new Map();
function clone(a) { if (a.stack === 'tun') tuns++; const pt = ports(), t0 = now(), log = fs.openSync(OUT + '/vm.log', 'a');
  const proc = spawn(cfg.fcvm, ['snapshot', 'run', ...(a.base ? ['--snapshot', a.tag, '--memory-base', a.base] : ['--pid', String(a.serve)]), '--name', `bb-${process.pid}-${pt}`, '--rootless-stack', a.stack, '--publish', `127.0.0.1:${pt}:9222`], { stdio: ['ignore', log, log], env });
  fs.closeSync(log); return { proc, pt, t0, exit: once(proc, 'exit') }; }
async function draw(a, p, pt) {
  if (a.engine === 'blood') return blood(p, p.guest, pt);
  if (!targets.has(a.name)) targets.set(a.name, await first(() => target(pt), () => {}));
  return chromium(p, p.guest, pt, targets.get(a.name));
}
// Held memory has no server that records: before the runs, one clone draws the pages LIST names, and says which pages of memory it used.
async function list(a) { const names = (process.env.LIST || 'wikipedia').split(','), chosen = pages.filter((p) => names.some((n) => n === 'all' || p.id.includes(n)));
  if (!chosen.length) throw Error(`no page has a name in LIST=${names}`);
  const c = clone(a);
  try { for (const p of chosen) await draw(a, p, c.pt); row({ prefault_list: a.name, pages: chosen.map((p) => p.id), ...JSON.parse(execFileSync(cfg.fcvm, ['snapshot', 'prefault-list', `bb-${process.pid}-${c.pt}`], { encoding: 'utf8' })) }); }
  finally { c.proc.kill('SIGTERM'); await c.exit; } }
async function vm(a, p) { const c = clone(a);
  try { const r = await draw(a, p, c.pt); return { ms: now() - c.t0, ready: r.ready - c.t0, png: r.png }; } finally { c.proc.kill('SIGTERM'); await c.exit; } }

// Kitesurf: its engine stays up, as it is deployed, and every connection to it is a new page session.
const engines = new Map();
async function engine(a) {
  const pt = ports(), dir = a.kitesurf, bin = fs.readdirSync(dir + '/tools').map((d) => `${dir}/tools/${d}/bin`).find((d) => fs.existsSync(d + '/node')), log = fs.openSync(`${OUT}/${a.name}.log`, 'a');
  const proc = spawn(bin + '/node', ['scripts/wpt-engine.mjs', 'serve', '--port', String(pt), '--dist', fs.realpathSync(dir + '/dist-default')], { cwd: dir + '/src', detached: true, stdio: ['ignore', log, log],
    env: { ...env, PATH: `${bin}:/usr/bin:/bin`, NODE_EXTRA_CA_CERTS: cfg.ca, WRANGLER_SEND_METRICS: 'false', WRANGLER_LOG_PATH: `${tmp}/wrangler`, CI: '1' } });
  fs.closeSync(log); engines.set(a.name, { pt, proc });
  await first(async () => { const r = await fetch(`http://127.0.0.1:${pt}/health`); if (!r.ok) throw Error('HTTP ' + r.status); return r.text(); }, () => {}, 180000);
}
async function kitesurf(a, p) { const t0 = now(), r = await chromium(p, p.host, engines.get(a.name).pt, 'kitesurf', false); return { ms: now() - t0, ready: r.ready - t0, png: r.png }; }
process.on('exit', () => { for (const e of engines.values()) try { process.kill(-e.proc.pid, 'SIGKILL'); } catch { /* gone */ } });

// A command that writes the picture and exits. The clock stops at the complete PNG, not at the exit.
async function command(argv, p) {
  const f = `${tmp}/s${ports()}.png`, done = Promise.withResolvers(); let err = '';
  const look = () => { try { const b = fs.readFileSync(f); if (pngOK(b, p)) done.resolve(b); } catch { /* not whole yet */ } };
  const watch = fs.watch(tmp, (_, n) => { if (f.endsWith(n)) look(); }), t0 = now();
  const proc = spawn(argv[0], argv.slice(1).map((x) => x.replace('$OUT', f)), { stdio: ['ignore', 'ignore', 'pipe'], env, detached: opt.memory }); // under time(1) the browser is its child
  const late = setTimeout(() => { try { process.kill(opt.memory ? -proc.pid : proc.pid, 'SIGKILL'); } catch { /* gone */ } }, 90000);
  proc.stderr.on('data', (d) => { err = (err + d).slice(-400); });
  const exit = once(proc, 'exit').then(([code]) => { look(); setTimeout(() => done.reject(Error(`no picture, exit ${code}: ${err}`)), 20); });
  try { const png = await done.promise, ms = now() - t0; await exit; return { ms, png, rss: +/RSS (\d+)/.exec(err)?.[1] / 1024 || undefined }; } finally { clearTimeout(late); watch.close(); fs.rmSync(f, { force: true }); }
}
const size = (p) => ['--width', String(p.width), '--height', String(p.height), '--scale', '1'];
const bloodArgs = (p, wait) => [cfg.blood, 'screenshot', ...size(p), '--timeout', '60000', ...(wait ? ['--wait-until', wait] : []), '-o', '$OUT', p.host];
const shellArgs = [cfg.shell, ...flags, '--ignore-certificate-errors'], time = opt.memory ? ['/usr/bin/time', '-f', 'RSS %M'] : [];
const run = (a, p) => a.kind === 'vm' ? vm(a, p) : a.kind === 'kitesurf' ? kitesurf(a, p) : a.kind === 'blood-cold' ? command([...time, ...bloodArgs(p, 'load')], p)
  : command([...time, ...shellArgs, '--incognito', `--user-data-dir=${tmp}/prof`, `--window-size=${p.width},${p.height}`, '--screenshot=$OUT', p.host], p);
async function reference(p) { const pt = ports(), proc = spawn(cfg.shell, [...shellArgs.slice(1), `--user-data-dir=${tmp}/ref`, `--remote-debugging-port=${pt}`, 'about:blank'], { stdio: 'ignore', env }), exit = once(proc, 'exit');
  try { return (await chromium(p, p.host, pt, await first(() => target(pt), () => {}))).png; } finally { proc.kill('SIGKILL'); await exit; } }

// Host memory the clones hold: what left MemAvailable, and the 2 MiB pages taken from the pool.
function host() { const m = Object.fromEntries(fs.readFileSync('/proc/meminfo', 'utf8').split('\n').filter(Boolean).map((l) => { const [k, v] = l.split(':'); return [k, parseInt(v)]; }));
  return { mib: (m.MemTotal - m.MemAvailable) / 1024, huge: (m.HugePages_Total - m.HugePages_Free) * 2, reserved: m.HugePages_Rsvd * 2 }; }

row({ meta: 1, suite: opt.suite, date: new Date().toISOString(), kernel: os.release(), cpus: os.cpus().length, pages: pages.length, arms: ARMS, load: os.loadavg() });
for (const a of ARMS) if (a.kind === 'kitesurf') await engine(a);
for (const a of ARMS) if (a.base) await list(a);
if (opt.memory) {
  for (const a of ARMS.filter((x) => x.kind !== 'vm')) for (const p of pages) { const x = await run(a, p).catch((e) => ({ error: e.message })); row({ peak: a.name, page: p.id, rss: x.rss, error: x.error }); }
  // Clones held after one page each. The first draws the page the others draw, so what is left to grow with N is each clone's own.
  for (const a of ARMS.filter((x) => x.kind === 'vm')) { const held = [], p = pages.find((x) => x.id.includes('wikipedia')) || pages[0]; await vm(a, p); await sleep(3000); const base = host();
    try { for (const n of [1, 2, 4, 8, 16]) { while (held.length < n) { const c = clone(a); held.push(c); await draw(a, p, c.pt); } await sleep(4000); const h = host(); row({ held: a.name, page: p.id, n, mib: h.mib - base.mib, huge: h.huge - base.huge, reserved: h.reserved - base.reserved }); }
    } finally { for (const c of held) { c.proc.kill('SIGTERM'); await c.exit; } } await sleep(2000); }
} else {
  const ref = {};
  if (opt.pictures) for (const p of pages) { // two references: how much a page differs from itself
    ref[p.id] = await reference(p); fs.writeFileSync(file(p, 'reference'), ref[p.id]);
    row({ picture: 'reference again', page: p.id, visual: visual(ref[p.id], await reference(p)).visual });
    try { const x = await command(bloodArgs(p), p); fs.writeFileSync(file(p, 'blood-default-wait'), x.png); row({ picture: 'blood-default-wait', page: p.id, ms: x.ms, visual: visual(ref[p.id], x.png).visual }); } catch (e) { row({ picture: 'blood-default-wait', page: p.id, error: e.message.slice(0, 300) }); } }
  for (let w = 0; w < +opt.warm; w++) for (const p of pages) for (const a of ARMS) await run(a, p).catch(() => {}); // records the snapshots' working sets
  for (let r = 0; r < +opt.reps; r++) for (const [i, p] of pages.entries()) for (let k = 0; k < ARMS.length; k++) {
    const a = ARMS[(k + i + r) % ARMS.length]; let o = { rep: r, page: p.id, arm: a.name };
    try { const x = await run(a, p); if (!pngOK(x.png, p)) throw Error('not a complete picture of the asked size'); o = { ...o, ok: true, ms: x.ms, ready: x.ready };
      if (r === 0 && ref[p.id]) { o.visual = visual(ref[p.id], x.png).visual; fs.writeFileSync(file(p, a.name), x.png); } } catch (e) { o.ok = false; o.error = String(e.message).slice(0, 300); }
    row(o); }
}
// Every TUN clone was to run in a namespace of the pool: one that got none, refused or not, built its own, which is slower.
const after = pool(), grants = after.grants - before.grants, misses = after.misses - before.misses; row({ netpool: { clones: tuns, grants, misses } });
if (grants !== tuns || misses) throw Error(`${tuns} TUN clones, ${grants} namespaces granted by the pool, ${misses} refused`);
row({ end: 1, load: os.loadavg() }); fs.rmSync(tmp, { recursive: true, force: true }); process.exit(0);
