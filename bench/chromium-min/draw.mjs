// Draws one page in the clone at $CDP, as min.mjs does, for bench/browser-memory/probe.py --render: node draw.mjs URL
const at = process.env.CDP, ws = new WebSocket(`ws://${at}/devtools/page/${(await (await fetch(`http://${at}/json/list`)).json()).find((t) => t.type === 'page').id}`);
await new Promise((ok, no) => { ws.onopen = ok; ws.onerror = () => no(Error('no DevTools at ' + at)); });
let n = 0, loader; const waiting = new Map(), loaded = new Set(), done = Promise.withResolvers();
ws.onmessage = (m) => { const d = JSON.parse(m.data); if (d.id) { const w = waiting.get(d.id); d.error ? w.reject(Error(d.error.message)) : w.resolve(d.result); return; }
  if (d.method === 'Page.lifecycleEvent' && d.params.name === 'load') { loaded.add(d.params.loaderId); if (d.params.loaderId === loader) done.resolve(); } };
const send = (method, params = {}) => { const w = Promise.withResolvers(); waiting.set(++n, w); ws.send(JSON.stringify({ id: n, method, params })); return w.promise; };
const guard = setTimeout(() => { console.error('no picture in 60 s'); process.exit(1); }, 60000);
await send('Page.enable'); await send('Page.setLifecycleEventsEnabled', { enabled: true }); await send('Emulation.setDeviceMetricsOverride', { width: 1280, height: 800, deviceScaleFactor: 1, mobile: false });
await send('Page.setFontFamilies', { fontFamilies: { standard: 'Liberation Serif', serif: 'Liberation Serif', sansSerif: 'Liberation Sans', fixed: 'Liberation Mono' } }).catch(() => {});
loader = (await send('Page.navigate', { url: process.argv[2] })).loaderId; if (!loaded.has(loader)) await done.promise;
console.log((await send('Page.captureScreenshot', { format: 'png', captureBeyondViewport: false, optimizeForSpeed: true })).data.length); clearTimeout(guard); process.exit(0);
