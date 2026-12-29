// What pages can use, asked of each browser the same way: the answers of a build or a setting must be stock's.
//   node features.mjs MEDIA_DIR NAME=SHELL[;flag...] ...     MEDIA_DIR holds 2x2-green.mp4 and 2x2-green.webm (web-platform-tests, media/)
// Prints one line per answer that differs from the first browser's and exits 1 if there is any.
import fs from 'node:fs'; import http from 'node:http'; import { spawn } from 'node:child_process';
const [media, ...arms] = process.argv.slice(2), sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function ask() {
  const out = {}, limit = (p, ms = 15000) => Promise.race([p, new Promise((_, no) => setTimeout(() => no(Error('no answer')), ms))]);
  const t = async (name, f) => { try { out[name] = await limit(f()); } catch (e) { out[name] = 'ERROR ' + String(e.message || e).slice(0, 120); } };
  const canvas = (w = 8, h = 8) => Object.assign(document.createElement('canvas'), { width: w, height: h });
  const seen = (src) => { const c = canvas(), x = c.getContext('2d'); x.drawImage(src, 0, 0, 8, 8); return [...x.getImageData(4, 4, 1, 1).data].map((v) => Math.round(v / 32)).join(); };
  const mod = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0, 1, 7, 1, 96, 2, 127, 127, 1, 127, 3, 2, 1, 0, 7, 7, 1, 3, 97, 100, 100, 0, 0, 10, 9, 1, 7, 0, 32, 0, 32, 1, 106, 11]);
  const simd = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0, 1, 5, 1, 96, 0, 1, 123, 3, 2, 1, 0, 10, 10, 1, 8, 0, 65, 0, 253, 15, 253, 98, 11]);
  await t('wasm', async () => (await WebAssembly.instantiate(mod)).instance.exports.add(40, 2)); await t('wasm simd', async () => WebAssembly.validate(simd));
  await t('jit', async () => { const f = (n) => { let a = 0; for (let i = 0; i < n; i++) a = (a + i * 7) | 0; return a; }; f(1e5); f(1e5); const s = performance.now(); f(2e8); return performance.now() - s < 1500 ? 'compiled' : 'interpreted'; });
  for (const kind of ['webgl', 'webgl2']) await t(kind, async () => { const g = canvas().getContext(kind); if (!g) return 'no context'; g.clearColor(0, 1, 0, 1); g.clear(g.COLOR_BUFFER_BIT); const p = new Uint8Array(4); g.readPixels(0, 0, 1, 1, g.RGBA, g.UNSIGNED_BYTE, p); return `${p.join()} ${g.getParameter(g.VERSION)} ${(g.getSupportedExtensions() || []).length} extensions`; });
  await t('webgpu', async () => ('gpu' in navigator) ? String(!!(await navigator.gpu.requestAdapter())) : 'absent');
  for (const type of ['image/png', 'image/jpeg', 'image/webp']) await t(type, async () => { const c = canvas(), x = c.getContext('2d'); x.fillStyle = '#c04020'; x.fillRect(0, 0, 8, 8); const i = new Image(); i.src = c.toDataURL(type); await i.decode(); return i.src.slice(5, 15) + seen(i); });
  await t('image/avif', async () => (await ImageDecoder.isTypeSupported('image/avif'))); await t('image/svg', async () => { const i = new Image(); i.src = 'data:image/svg+xml,<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="blue"/></svg>'; await i.decode(); return seen(i); });
  for (const f of ['2x2-green.mp4', '2x2-green.webm']) await t('video ' + f, async () => { const v = Object.assign(document.createElement('video'), { muted: true, src: f }); document.body.append(v); await new Promise((ok, no) => { v.onerror = () => no(Error('media error ' + v.error.code)); v.onloadeddata = ok; }); const drawn = seen(v); await v.play(); return `${drawn} plays at ${v.videoWidth}x${v.videoHeight}`; });
  await t('codecs', async () => ['video/mp4; codecs="avc1.64001f"', 'video/mp4; codecs="hvc1.1.6.L93.B0"', 'video/webm; codecs="vp9"', 'video/mp4; codecs="av01.0.05M.08"', 'audio/mp4; codecs="mp4a.40.2"', 'audio/webm; codecs="opus"', 'audio/mpeg'].map((c) => +MediaSource.isTypeSupported(c)).join());
  await t('audio', async () => { const a = new OfflineAudioContext(1, 4410, 44100), o = a.createOscillator(); o.connect(a.destination); o.start(); return (await a.startRendering()).getChannelData(0).some((v) => v > .5); });
  await t('fonts', async () => { const x = canvas().getContext('2d'); return ['serif', 'sans-serif', 'monospace', 'cursive', 'system-ui'].map((f) => { x.font = '40px ' + f; return [...['Wq@', '\u6f22\u5b57', '\u{1f600}', '\u0645\u0631']].map((s) => x.measureText(s).width.toFixed(1)).join('/'); }).join(' '); });
  await t('worker', async () => new Promise((ok, no) => { const w = new Worker(URL.createObjectURL(new Blob(['postMessage(6*7)']))); w.onmessage = (e) => ok(e.data); w.onerror = no; }));
  await t('service worker', async () => { await navigator.serviceWorker.register('sw.js'); await navigator.serviceWorker.ready; return (await (await new Promise((ok) => { const go = () => fetch('from-sw').then(ok); navigator.serviceWorker.controller ? go() : navigator.serviceWorker.oncontrollerchange = go; })).text()); });
  await t('cross-site frame', async () => new Promise((ok) => { addEventListener('message', (e) => ok(e.data)); const f = document.createElement('iframe'); f.src = `http://localhost:${location.port}/frame.html`; document.body.append(f); }));
  await t('indexeddb', async () => new Promise((ok, no) => { const r = indexedDB.open('x', 1); r.onupgradeneeded = () => r.result.createObjectStore('s'); r.onerror = no; r.onsuccess = () => { const q = r.result.transaction('s', 'readwrite'); q.objectStore('s').put(5, 'k'); q.objectStore('s').get('k').onsuccess = (e) => ok(e.target.result); }; }));
  await t('storage', async () => { localStorage.a = 1; document.cookie = 'c=2'; return localStorage.a + document.cookie; }); await t('crypto', async () => new Uint8Array(await crypto.subtle.digest('SHA-256', new Uint8Array(3))).slice(0, 4).join());
  await t('intl', async () => new Intl.DateTimeFormat('de', { dateStyle: 'full', timeZone: 'UTC' }).format(0) + new Intl.NumberFormat('hi').format(1234567.8)); await t('compression', async () => new Response(new Blob(['aaaa']).stream().pipeThrough(new CompressionStream('gzip'))).arrayBuffer().then((b) => b.byteLength));
  await t('names', async () => { const n = Object.getOwnPropertyNames(window).sort(); let h = 0; for (const c of n.join()) h = (h * 31 + c.charCodeAt()) | 0; return n.length + ' ' + h; });
  return out;
}
const files = { '/': ['text/html', '<!doctype html><meta charset=utf-8><body>'], '/frame.html': ['text/html', '<script>parent.postMessage("from "+location.hostname,"*")</script>'],
  '/sw.js': ['text/javascript', 'onactivate=e=>e.waitUntil(clients.claim());onfetch=e=>{if(e.request.url.endsWith("from-sw"))e.respondWith(new Response("served by the worker"))}'], '/2x2-green.mp4': ['video/mp4', fs.readFileSync(media + '/2x2-green.mp4')], '/2x2-green.webm': ['video/webm', fs.readFileSync(media + '/2x2-green.webm')] };
const srv = http.createServer((q, r) => { const f = files[q.url]; r.writeHead(f ? 200 : 404, { 'content-type': f?.[0] || 'text/plain' }); r.end(f?.[1]); }).listen(0); await new Promise((r) => srv.on('listening', r));
// One browser's answers, or an error within DEADLINE seconds (the page itself allows each probe 15); its processes, socket and profile go either way.
const DEADLINE = +(process.env.DEADLINE || 600);
async function answers(name, spec) {
  const dir = fs.mkdtempSync('/dev/shm/feat-'); let p, ws, timer, over = false;
  try {
    p = spawn(spec[0], ['--remote-debugging-port=0', `--user-data-dir=${dir}`, '--mute-audio', '--autoplay-policy=no-user-gesture-required', ...spec.slice(1), 'about:blank'], { stdio: ['ignore', 'ignore', 'pipe'], env: { ...process.env, DBUS_SESSION_BUS_ADDRESS: 'disabled:' } });
    const gone = new Promise((_, no) => { p.on('error', no); p.on('exit', (c, s) => no(Error(`${name} ended by itself: ${c ?? s}`))); timer = setTimeout(() => no(Error(`${name} gave no answers in ${DEADLINE} s`)), DEADLINE * 1000); });
    const asked = async () => {
      const port = await new Promise((ok) => { let b = ''; p.stderr.on('data', (d) => { b += d; const m = /DevTools listening on ws:\/\/[^:]+:(\d+)/.exec(b); if (m) ok(m[1]); }); });
      let page; while (!page && !over) { page = (await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()).find((t) => t.type === 'page'); if (!page) await sleep(50); }
      ws = new WebSocket(page.webSocketDebuggerUrl); let n = 0; const wait = new Map(); let loaded, lost; const load = new Promise((r) => { loaded = r; }), closed = new Promise((_, no) => { lost = no; });
      ws.onerror = ws.onclose = () => lost(Error(`${name}'s DevTools connection ended`));
      const talk = async () => {
        await new Promise((r) => { ws.onopen = r; });
        ws.onmessage = (m) => { const d = JSON.parse(m.data); if (d.method === 'Page.loadEventFired') loaded(); wait.get(d.id)?.(d); }; const send = (method, params = {}) => new Promise((r) => { wait.set(++n, r); ws.send(JSON.stringify({ id: n, method, params })); });
        await send('Page.enable'); await send('Page.navigate', { url: `http://127.0.0.1:${srv.address().port}/` }); await load;
        return send('Runtime.evaluate', { expression: `(${ask})()`, awaitPromise: true, returnByValue: true });
      };
      const r = await Promise.race([closed, talk()]); return r.result?.result?.value || { error: JSON.stringify(r).slice(0, 300) };
    };
    return await Promise.race([gone, asked()]);
  } finally {
    over = true; clearTimeout(timer); ws?.close();
    if (p?.pid && p.exitCode === null && p.signalCode === null) { const end = new Promise((r) => p.once('exit', r)); p.kill('SIGKILL'); await end; }
    await sleep(300); fs.rmSync(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 }); // its helper processes end after it
  }
}
const got = [];
for (const a of arms) { const name = a.slice(0, a.indexOf('=')); got.push([name, await answers(name, a.slice(a.indexOf('=') + 1).split(';'))]); }
srv.close(); const [first, ref] = got[0]; let bad = 0;
console.log(`${first}:`); for (const [k, v] of Object.entries(ref)) console.log(`  ${k}: ${v}`);
for (const [name, r] of got.slice(1)) { const d = [...new Set([...Object.keys(ref), ...Object.keys(r)])].filter((k) => String(r[k]) !== String(ref[k])); bad += d.length; console.log(`${name}: ${Object.keys(r).length} answers, ${d.length} differ from ${first}`); for (const k of d) console.log(`  ${k}: ${r[k]}   (${first}: ${ref[k]})`); }
process.exit(bad ? 1 : 0);
