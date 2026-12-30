// Memory and speed of builds and settings of one Chromium, on the host and in fcvm clones. See README.md; min.sh calls this.
//   node min.mjs guard|clones|alone|stack|isolation|dump --arms FILE --out DIR [--reps N] [--warm N] [--pages RE] [--pictures] [--settle MS] [--idle MS] [--keep N]
//   --keep N: the pictures of the first N rounds are kept, and compared by --pictures
//   guard --idle MS starts the clock MS after the browser answered: a page in a running browser, where guard alone counts from the start of the process or clone
import fs from 'node:fs'; import os from 'node:os'; import { spawn, execFileSync } from 'node:child_process'; import { once } from 'node:events'; import { parseArgs } from 'node:util';

const { values: opt, positionals: [mode] } = parseArgs({ allowPositionals: true, options: { arms: { type: 'string' }, out: { type: 'string' }, reps: { type: 'string', default: '10' },
  warm: { type: 'string', default: '1' }, pages: { type: 'string', default: '.' }, pictures: { type: 'boolean' }, counts: { type: 'string', default: '1,2,4,8,16' }, settle: { type: 'string', default: '2000' }, idle: { type: 'string', default: '0' }, keep: { type: 'string', default: '2' } } });
const cfg = JSON.parse(fs.readFileSync(opt.arms)), ARMS = cfg.arms, OUT = opt.out, CG = cfg.cgroup, HERE = import.meta.dirname;
const { visual } = await import(cfg.repo + '/tests/lab/score.mjs'), { flags, pngOK } = await import(cfg.repo + '/bench/browsers.mjs');
const now = () => performance.now(), sleep = (ms) => new Promise((r) => setTimeout(r, ms));
fs.mkdirSync(OUT + '/png', { recursive: true });
const tmp = fs.mkdtempSync('/dev/shm/cm-'), env = { ...process.env, RUST_LOG: 'fcvm=warn', TZ: 'UTC', FCVM_CGROUP_PARENT: 'none' };
const row = (o) => fs.appendFileSync(OUT + '/rows.jsonl', JSON.stringify(o) + '\n');
const pages = cfg.sites.map((u) => ({ id: u.replace(/^https:\/\//, '').replace(/\/+$/, ''), url: u, width: 1280, height: 800 })).filter((p) => new RegExp(opt.pages).test(p.id));
if (!pages.length) throw Error('no page matches ' + opt.pages);

// --- DevTools
class Cdp {
  constructor(ws) { this.ws = ws; this.n = 0; this.waiting = new Map(); this.on = () => {};
    ws.onmessage = (m) => { const d = JSON.parse(m.data); if (!d.id) return this.on(d); const w = this.waiting.get(d.id); this.waiting.delete(d.id); d.error ? w.reject(Error(d.error.message)) : w.resolve(d.result); };
    ws.onclose = () => { for (const w of this.waiting.values()) w.reject(Error(this.late || 'connection closed')); }; }
  send(method, params = {}, sessionId) { const id = ++this.n, w = Promise.withResolvers(), late = setTimeout(() => { this.late = `${method}: no answer in 60 s`; this.ws.close(); }, 60000);
    this.waiting.set(id, w); this.ws.send(JSON.stringify({ id, method, params, sessionId })); const got = w.promise.finally(() => clearTimeout(late)); got.catch(() => {}); return got; }
}
// A forwarded port can accept before the guest runs: start another attempt every few ms and keep the first that answers.
async function first(attempt, drop = () => {}, ms = 60000) {
  const got = Promise.withResolvers(), end = now() + ms; let done = false, last;
  (async () => { while (!done && now() < end) { attempt().then((v) => { if (done) return drop(v); done = true; got.resolve(v); }, (e) => { last = e; }); await sleep(4); }
    if (!done) { done = true; got.reject(Error('no answer: ' + (last?.message || ''))); } })();
  return got.promise;
}
const socket = (url) => new Promise((ok, no) => { const ws = new WebSocket(url); ws.onopen = () => ok(ws); ws.onerror = (e) => no(Error(e.message || 'ws')); });
const json = async (port, path) => (await fetch(`http://127.0.0.1:${port}${path}`, { signal: AbortSignal.timeout(500) })).json();
const target = async (port) => (await json(port, '/json/list')).find((t) => t.type === 'page').id;
const fonts = { fontFamilies: { standard: 'Liberation Serif', serif: 'Liberation Serif', sansSerif: 'Liberation Sans', fixed: 'Liberation Mono' } };

// Load `p` in the page this session holds, wait for its load event, take the picture. The page stays open.
async function picture(c, p, session) {
  let loader; const loaded = new Set(), done = Promise.withResolvers();
  c.on = (e) => { if (e.method === 'Page.lifecycleEvent' && e.params.name === 'load') { loaded.add(e.params.loaderId); if (e.params.loaderId === loader) done.resolve(); } };
  const setup = [c.send('Page.enable', {}, session), c.send('Page.setLifecycleEventsEnabled', { enabled: true }, session),
    c.send('Emulation.setDeviceMetricsOverride', { width: p.width, height: p.height, deviceScaleFactor: 1, mobile: false }, session), c.send('Page.setFontFamilies', fonts, session).catch(() => {})];
  const nav = await c.send('Page.navigate', { url: p.url }, session); await Promise.all(setup);
  if (nav.errorText) throw Error(nav.errorText);
  loader = nav.loaderId; if (!loaded.has(loader)) await Promise.race([done.promise, sleep(60000).then(() => { throw Error('no load event'); })]);
  const shot = await c.send('Page.captureScreenshot', { format: 'png', captureBeyondViewport: false, optimizeForSpeed: true }, session);
  return Buffer.from(shot.data, 'base64');
}

// --- processes, each browser or clone in a cgroup of its own
let port = cfg.first_port, serial = 0; const ports = () => { port = port >= cfg.first_port + 4000 ? cfg.first_port : port + 1; return port; };
function start(argv, extra = {}) {
  const cg = `${CG}/b${process.pid}-${++serial}`; fs.mkdirSync(cg); const t0 = now(), log = fs.openSync(OUT + '/browsers.log', 'a');
  const proc = spawn('/bin/sh', ['-c', 'echo $$ > "$0/cgroup.procs"; exec "$@"', cg, ...argv], { stdio: ['ignore', log, log], env: { ...env, ...extra } }); fs.closeSync(log);
  return { proc, cg, t0, exit: once(proc, 'exit') };
}
// With a session bus Chromium has systemd move it to a scope of its own, out of the reach of everything measured here.
const NOBUS = { DBUS_SESSION_BUS_ADDRESS: 'disabled:' };
function inside(c) { const at = fs.readFileSync(`/proc/${c.proc.pid}/cgroup`, 'utf8').trim(); if (!c.cg.endsWith(at.slice(3))) throw Error('the browser left its cgroup for ' + at); }
const cpu = (c) => (inside(c), +/usage_usec (\d+)/.exec(fs.readFileSync(c.cg + '/cpu.stat', 'utf8'))[1] / 1000);
async function end(c, signal = 'SIGTERM') {
  try { c.ws?.close(); } catch { /* closed */ }
  c.proc.kill(signal); await c.exit;
  if (c.prof) fs.writeFileSync(c.cg + '/cgroup.kill', '1');
  for (let i = 0; ; i++) { try { fs.rmdirSync(c.cg); break; } catch (e) { if (i > 500) throw e; await sleep(10); } }
  if (c.prof) fs.rmSync(c.prof, { recursive: true, force: true });
}
function hostBrowser(a) {
  const pt = ports();
  if (a.kind === 'blood') return Object.assign(start([cfg.blood, 'serve', '--cdp', '--port', String(pt)], NOBUS), { pt });
  const prof = `${tmp}/p${pt}`;
  return Object.assign(start(merged([a.shell, ...flags.filter((f) => !(a.drop || []).includes(f)), '--ignore-certificate-errors', `--user-data-dir=${prof}`, '--window-size=1280,800', '--remote-allow-origins=*', `--remote-debugging-port=${pt}`, ...a.flags, 'about:blank']), { ...NOBUS, ...a.env }), { pt, prof });
}
// The last --disable-features or --enable-features on a command line is the only one Chromium reads.
function merged(argv) { const got = {}, out = argv.filter((f) => { const m = /^--(disable|enable)-features=(.*)$/.exec(f); if (m) (got[m[1]] ||= []).push(m[2]); return !m; });
  for (const [k, v] of Object.entries(got)) out.splice(1, 0, `--${k}-features=${v.join(',')}`); return out; }
const uses = new Map();
function clone(a, k) {
  const pt = ports(), n = k ?? (uses.get(a.name) || 0), s = a.snaps[n % a.snaps.length]; uses.set(a.name, n + 1);
  return Object.assign(start([cfg.fcvm, 'snapshot', 'run', '--snapshot', s.tag, ...(s.base ? ['--memory-base', s.base] : []), '--name', `cm-${process.pid}-${pt}`, '--rootless-stack', 'tun', '--publish', `127.0.0.1:${pt}:9222`]), { pt, snap: s });
}
const open = (a, k) => (a.kind === 'vm' ? clone(a, k) : hostBrowser(a));
const targets = new Map(); // a page's id is part of its snapshot
async function blood(p, c) { // Blood Browser in a clone answers over HTTP
  const at = `http://127.0.0.1:${c.pt}`; await first(async () => (await fetch(at + '/health', { signal: AbortSignal.timeout(60000) })).arrayBuffer()); await running(c);
  const r = await fetch(at + '/v1/screenshot', { method: 'POST', headers: { 'content-type': 'application/json' }, signal: AbortSignal.timeout(60000), body: JSON.stringify({ url: p.url, width: p.width, height: p.height, scale: 1, wait_until: 'load', timeout_ms: 60000 }) });
  if (!r.ok) throw Error(`HTTP ${r.status} ${(await r.text()).slice(0, 200)}`);
  return Buffer.from(await r.arrayBuffer());
}
// The page a browser on the host starts with; Blood Browser starts without one.
async function host(c) {
  const v = await first(() => json(c.pt, '/json/version')); c.ws = await first(() => socket(v.webSocketDebuggerUrl), (ws) => ws.close()); c.cdp = new Cdp(c.ws);
  const old = (await c.cdp.send('Target.getTargets')).targetInfos.find((t) => t.type === 'page'); return attach(c, old?.targetId);
}
async function attach(c, id) { const targetId = id || (await c.cdp.send('Target.createTarget', { url: 'about:blank' })).targetId;
  return { targetId, session: (await c.cdp.send('Target.attachToTarget', { targetId, flatten: true })).sessionId }; }
async function running(c) { c.ready = now() - c.t0; if (+opt.idle) { await sleep(+opt.idle); c.cpu0 = cpu(c); c.t0 = now(); } }
async function draw(a, p, c) {
  if (a.http) return blood(p, c);
  if (a.kind !== 'vm') { const { session } = await host(c); await running(c); return picture(c.cdp, p, session); }
  let id = targets.get(c.snap.tag); if (!id) targets.set(c.snap.tag, id = await first(() => target(c.pt)));
  c.ws = await first(() => socket(`ws://127.0.0.1:${c.pt}/devtools/page/${id}`), (ws) => ws.close()); c.cdp = new Cdp(c.ws); await running(c);
  return picture(c.cdp, p);
}

// Guest pages that are the clone's own: present in the VMM's mapping of guest memory and no longer the shared file's.
function own(c) {
  const vmm = fs.readFileSync(c.cg + '/cgroup.procs', 'utf8').trim().split('\n').find((q) => /^firecracker/.test(fs.readFileSync(`/proc/${q}/comm`, 'utf8')));
  if (!vmm) throw Error('no VMM in ' + c.cg);
  const fd = fs.openSync(`/proc/${vmm}/pagemap`, 'r'); let mine = 0, present = 0, mapped = 0;
  // Free page reporting cuts the guest's one mapping into many, some of them anonymous: take everything from its first piece to its last.
  const maps = fs.readFileSync(`/proc/${vmm}/maps`, 'utf8').split('\n').map((l) => /^([0-9a-f]+)-([0-9a-f]+) \S+ \S+ \S+ \d+\s*(.*)$/.exec(l)).filter(Boolean).map((m) => ({ a: parseInt(m[1], 16), z: parseInt(m[2], 16), name: m[3] }));
  const guest = maps.filter((m) => /memfd|memory\.bin|memory-base|\/dev\/shm/.test(m.name)), lo = Math.min(...guest.map((m) => m.a)), hi = Math.max(...guest.map((m) => m.z));
  try { for (const { a, z } of maps) {
    if (a < lo || z > hi) continue; const n = (z - a) / 4096; mapped += n;
    const b = Buffer.alloc(n * 8); if (fs.readSync(fd, b, 0, b.length, a / 4096 * 8) !== b.length) throw Error('short read of pagemap');
    for (let i = 7; i < b.length; i += 8) if (b[i] & 0xc0) { present++; if (!(b[i] & 0x20)) mine++; } } } finally { fs.closeSync(fd); }
  if (mapped < 16384) throw Error('the guest memory is not where it was expected in the VMM');
  return { own: mine / 256, present: present / 256 };
}
const smaps = (c, ...more) => (inside(c), JSON.parse(execFileSync('sudo', ['-n', 'python3', '-I', HERE + '/smaps.py', c.cg, ...more], { maxBuffer: 1 << 28 })));
function used() { const m = Object.fromEntries(fs.readFileSync('/proc/meminfo', 'utf8').split('\n').filter(Boolean).map((l) => { const [k, v] = l.split(':'); return [k, parseInt(v)]; })); return (m.MemTotal - m.MemAvailable) / 1024; }
async function settled() { let last = used(); for (let same = 0, i = 0; same < 3; i++) { if (i > 60) throw Error('memory in use does not settle'); await sleep(500); const u = used(); same = Math.abs(u - last) < 8 ? same + 1 : 0; last = u; } return last; }
const slope = (x, y) => { const mx = x.reduce((a, b) => a + b) / x.length, my = y.reduce((a, b) => a + b) / y.length; return x.reduce((s, v, i) => s + (v - mx) * (y[i] - my), 0) / x.reduce((s, v) => s + (v - mx) ** 2, 0); };

const modes = {
  // a fresh browser for every page: ms, CPU, pictures, and what a clone wrote
  async guard() {
    const shots = {}; const file = (p, what) => `${OUT}/png/${p.id.replaceAll('/', '_')}.${what}.png`;
    const one = async (a, p) => { const c = open(a); try { const png = await draw(a, p, c), ms = now() - c.t0; return { ms, ready: c.ready, cpu: cpu(c) - (c.cpu0 || 0), png, ...(a.kind === 'vm' ? { ...own(c), snap: c.snap.tag } : {}) }; } finally { await end(c, a.kind === 'vm' ? 'SIGTERM' : 'SIGKILL'); } };
    for (let w = 0; w < +opt.warm; w++) for (const p of pages) for (const a of ARMS) await one(a, p);
    for (let r = 0; r < +opt.reps; r++) for (const [i, p] of pages.entries()) for (let k = 0; k < ARMS.length; k++) {
      const a = ARMS[(k + i + r) % ARMS.length]; let o = { rep: r, page: p.id, arm: a.name };
      try { const { png, ...x } = await one(a, p); if (!pngOK(png, p)) throw Error('not a complete picture of the asked size'); o = { ...o, ok: true, ...x }; if (r < +opt.keep) { (shots[p.id] ||= {})[a.name + '/' + r] = png; fs.writeFileSync(file(p, a.name + '.' + r), png); } }
      catch (e) { o.ok = false; o.error = String(e.message).slice(0, 300); }
      row(o); }
    if (opt.pictures) for (const p of pages) { const ref = shots[p.id]?.[ARMS[0].name + '/0']; if (!ref) continue; for (const [k, png] of Object.entries(shots[p.id])) if (k !== ARMS[0].name + '/0') row({ picture: k, page: p.id, visual: visual(ref, png).visual }); }
  },
  // MiB each added clone takes from the host
  async clones() {
    const counts = opt.counts.split(',').map(Number);
    for (let r = 0; r < +opt.reps; r++) for (const p of pages) for (const [j] of ARMS.entries()) { const a = ARMS[(j + r) % ARMS.length], held = [], y = [], mine = [], k = r;
      { const c = clone(a, k); try { await draw(a, p, c); await sleep(1000); } finally { await end(c); } } // the shared pages this page needs are in memory now
      const base = await settled();
      try { for (const n of counts) { while (held.length < n) { const c = clone(a, k); held.push(c); await draw(a, p, c); } await sleep(+opt.settle); y.push(used() - base); mine.push(held.reduce((s, c) => s + own(c).own, 0)); } }
      finally { await Promise.all(held.map((c) => end(c))); }
      row({ clones: a.name, rep: r, snap: a.snaps[k % a.snaps.length].tag, page: p.id, counts, mib: y, own: mine, each: slope(counts, y), own_each: slope(counts, mine) }); }
  },
  // one browser on the host: idle, page drawn, page closed
  async alone() {
    for (let r = 0; r < +opt.reps; r++) for (const p of pages) for (const [j] of ARMS.entries()) { const a = ARMS[(j + r) % ARMS.length], c = hostBrowser(a), o = { alone: a.name, rep: r, page: p.id };
      let top = 0; const watch = setInterval(() => { try { const s = fs.readFileSync(c.cg + '/memory.stat', 'utf8'); top = Math.max(top, +/^anon (\d+)/m.exec(s)[1] + +/^shmem (\d+)/m.exec(s)[1]); } catch { /* ended */ } }, 10);
      try {
        const pg = await host(c), b = c.cdp;
        await sleep(3000); o.idle = smaps(c); const png = await picture(b, p, pg.session); o.ok = pngOK(png, p); await sleep(2000); o.drawn = smaps(c); o.cpu = cpu(c);
        await attach(c); await b.send('Target.closeTarget', { targetId: pg.targetId }); await sleep(3000); o.closed = smaps(c); o.anon_top = top / 1024;
      } catch (e) { o.error = String(e.message).slice(0, 300); } finally { clearInterval(watch); await end(c, 'SIGKILL'); }
      row(o); }
  },
  // 1 to 16 browsers on the host, each holding the page
  async stack() {
    const counts = opt.counts.split(',').map(Number);
    for (let r = 0; r < +opt.reps; r++) for (const p of pages) for (const [j] of ARMS.entries()) { const a = ARMS[(j + r) % ARMS.length], held = [], y = [], pss = [], dirty = [], base = await settled();
      try { for (const n of counts) { while (held.length < n) { const c = hostBrowser(a); held.push(c); if (!pngOK(await draw(a, p, c), p)) throw Error('not a complete picture'); } await sleep(+opt.settle); y.push(used() - base); const s = held.map((c) => smaps(c)); pss.push(s.reduce((t, x) => t + x.Pss, 0) / 1024); dirty.push(s.reduce((t, x) => t + x.Private_Dirty, 0) / 1024); } }
      finally { await Promise.all(held.map((c) => end(c, 'SIGKILL'))); }
      row({ stack: a.name, rep: r, page: p.id, counts, mib: y, pss, dirty, each: slope(counts, pss), dirty_each: slope(counts, dirty), mib_each: slope(counts, y) }); }
  },
  // the processes of each arm with a page drawn, and what confines them
  async isolation() {
    for (const a of ARMS) { const c = open(a);
      try { await draw(a, pages[0], c); const py = fs.readFileSync(HERE + '/isolation.py', 'utf8');
        const got = a.kind === 'vm' ? execFileSync(cfg.fcvm, ['exec', '--pid', String(c.proc.pid), '--vm', '--', '/usr/bin/python3', '-c', py]) : execFileSync('sudo', ['-n', 'python3', '-I', HERE + '/isolation.py', c.cg]);
        row({ isolation: a.name, page: pages[0].id, ...JSON.parse(got) }); } finally { await end(c, a.kind === 'vm' ? 'SIGTERM' : 'SIGKILL'); } }
  },
  // Chromium's own account of its allocators, beside the kernel's of its mappings
  async dump() {
    for (const p of pages) for (const a of ARMS.filter((x) => x.kind === 'host')) { const c = hostBrowser(a);
      try { const { session: s } = await host(c), b = c.cdp, got = [], events = Promise.withResolvers();
        await sleep(2000); await picture(b, p, s); await sleep(2000);
        const detail = smaps(c, '--detail'); // before tracing, which takes memory of its own
        b.on = (e) => { if (e.method === 'Tracing.dataCollected') got.push(...e.params.value); if (e.method === 'Tracing.tracingComplete') events.resolve(); };
        await b.send('Tracing.start', { traceConfig: { includedCategories: ['disabled-by-default-memory-infra'], excludedCategories: ['*'], memoryDumpConfig: { triggers: [] } }, transferMode: 'ReportEvents' });
        const d = await b.send('Tracing.requestMemoryDump', { deterministic: false, levelOfDetail: 'detailed' }); await b.send('Tracing.end'); await events.promise;
        fs.writeFileSync(`${OUT}/dump-${a.name}-${p.id.replaceAll('/', '_')}.json`, JSON.stringify({ arm: a.name, page: p.id, success: d.success, smaps: detail, events: got }));
      } finally { await end(c, 'SIGKILL'); } }
  },
};
row({ meta: 1, mode, date: new Date().toISOString(), kernel: os.release(), cpus: os.cpus().length, arms: ARMS, pages: pages.map((p) => p.id), load: os.loadavg() });
await modes[mode]();
row({ end: 1, load: os.loadavg() }); fs.rmSync(tmp, { recursive: true, force: true }); process.exit(0);
