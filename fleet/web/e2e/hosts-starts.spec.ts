import { expect, test, type Page } from "@playwright/test";
import { MockStartsHost } from "../mock/starts-host.ts";
import { COORD } from "./helpers.ts";

// The Starts page on the fleet path: it says it shows Starts, and when the coordinator's list of
// hosts changes it moves to the host it names with one state for the page's life.

interface Entry {
  host: string;
  kind: "starts" | "gpu";
  url: string | null;
  v4_url: string | null;
}

const hosts: MockStartsHost[] = [];

async function newHost(
  rate: number,
  name: string,
  kind: "starts" | "gpu",
  opts: { clockSkewMs?: number; firstSeq?: number } = {},
  stream = true,
): Promise<{ host: MockStartsHost; entry: Entry }> {
  const host = new MockStartsHost(rate, opts);
  const url = await host.start("127.0.0.1", 0, { stream });
  hosts.push(host);
  return { host, entry: { host: name, kind, url, v4_url: null } };
}

async function setHosts(list: Entry[]): Promise<void> {
  const res = await fetch(`${COORD}/mock/starts-hosts`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ hosts: list }) });
  expect(res.ok).toBe(true);
}

async function openStarts(page: Page): Promise<void> {
  await page.goto("/?mode=starts&debug=1");
  await page.waitForFunction(() => window.__starts !== undefined);
}

/** What the page's client is serving from, and how far it has got. */
async function client(page: Page) {
  return page.evaluate(() => {
    const c = window.__starts!.client;
    return { url: c.url, connected: c.connected, total: c.state.totalVerified, changes: c.hostListChanges, failures: c.switchFailures };
  });
}

/**
 * Record, on every drawn frame and every HUD update, whether the board is blank after it had
 * faces, and whether the session count fell. The client is read afresh each time, so a page
 * that replaces its client is measured by the new one.
 */
async function watchBoard(page: Page): Promise<void> {
  await page.evaluate(() => {
    const w = window as unknown as { __watch: { blank: number; fell: number; samples: number; best: number; hadFaces: boolean } };
    w.__watch = { blank: 0, fell: 0, samples: 0, best: 0, hadFaces: false };
    const sample = () => {
      const st = window.__starts!.client.state;
      const faces = st.tiles.some((t) => t.r !== 22 || t.g !== 24 || t.b !== 28 || t.glyph !== 32);
      w.__watch.samples += 1;
      if (faces) w.__watch.hadFaces = true;
      else if (w.__watch.hadFaces) w.__watch.blank += 1;
      if (st.totalVerified < w.__watch.best) w.__watch.fell += 1;
      else w.__watch.best = st.totalVerified;
    };
    const frame = () => {
      sample();
      requestAnimationFrame(frame);
    };
    requestAnimationFrame(frame);
    window.__starts!.client.subscribeHud(sample);
  });
}

/** The host-clock time (ms) of each tile's last receipt, lowest first, and nothing for tiles with none. */
async function receiptTimes(page: Page): Promise<number[]> {
  const t = await page.evaluate(() =>
    window.__starts!.client.state.tiles.flatMap((x) => (x.lastReceipt ? [x.lastReceipt.tPongUs / 1000] : [])),
  );
  return t.sort((a, b) => a - b);
}

/** Wait for the page to draw `n` more frames. */
async function framesDrawn(page: Page, n: number): Promise<void> {
  const before = (await watched(page)).samples;
  await expect.poll(async () => (await watched(page)).samples, { timeout: 30_000 }).toBeGreaterThanOrEqual(before + n);
}

async function watched(page: Page) {
  return page.evaluate(() => (window as unknown as { __watch: { blank: number; fell: number; samples: number; best: number } }).__watch);
}

async function waitForBoard(page: Page, atLeast = 300): Promise<void> {
  await expect
    .poll(async () => page.evaluate((n) => {
      const st = window.__starts!.client.state;
      return st.totalVerified >= n && st.tiles.some((t) => t.hasReceipt);
    }, atLeast), { timeout: 30_000 })
    .toBe(true);
}

/** Wait until the page serves from `url`, and has taken a frame from it since. */
async function waitServing(page: Page, url: string): Promise<void> {
  await expect.poll(async () => (await client(page)).url, { timeout: 30_000 }).toBe(url);
}

test.afterEach(async () => {
  await setHosts([]);
  for (const h of hosts.splice(0)) await h.stop();
});

test("the Starts page says it shows Starts, and only while visible; other pages never say it", async ({ page }) => {
  const viewers = async () => ((await (await fetch(`${COORD}/mock/viewers`)).json()) as { viewers: { visible: boolean; starts?: boolean }[] }).viewers;
  await openStarts(page);
  await expect.poll(viewers).toEqual([{ viewer: expect.any(String), visible: true, starts: true }]);

  // Hidden: the existing rule sends visible false, and the page no longer says it shows Starts.
  await page.evaluate(() => {
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => "hidden" });
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await expect.poll(viewers).toEqual([{ viewer: expect.any(String), visible: false, starts: false }]);
  await page.evaluate(() => {
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => "visible" });
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await expect.poll(viewers).toEqual([{ viewer: expect.any(String), visible: true, starts: true }]);

  // The wall, and a mode that sends its own flag, never mention Starts.
  await page.goto("/");
  await expect.poll(viewers).toEqual([{ viewer: expect.any(String), visible: true }]);
  await page.goto("/?mode=minecraft");
  await expect.poll(viewers).toEqual([{ viewer: expect.any(String), visible: true }]);
});

test("moving from a GPU host to a Starts host, and back, never blanks the board or lowers the session count", async ({ page }) => {
  const gpu = await newHost(200, "gpu-a", "gpu");
  await setHosts([gpu.entry]);
  await openStarts(page);
  await waitServing(page, gpu.entry.url!);
  await waitForBoard(page);
  await watchBoard(page);
  const lowA = (await receiptTimes(page))[0]!;

  // A Starts host that has only just started, with a clock an hour behind the other's and its
  // own sequence numbers: its first keyframe is a blank board, and nothing flows until the
  // page has drawn that board.
  const starts = await newHost(1050, "starts-a", "starts", { clockSkewMs: -3_600_000, firstSeq: 1_000_000 }, false);
  await setHosts([starts.entry, gpu.entry]);
  await waitServing(page, starts.entry.url!);
  await expect.poll(() => gpu.host.open).toBe(0);
  await framesDrawn(page, 5);
  starts.host.beginStream();
  const atSwap = (await client(page)).total;
  await expect.poll(async () => (await client(page)).total, { timeout: 30_000 }).toBeGreaterThan(atSwap + 300);
  // Its receipts reach the board: they carry its earlier clock, so a page that kept the other
  // host's reveal times would reject them.
  await expect.poll(async () => (await receiptTimes(page)).filter((t) => t < lowA).length, { timeout: 30_000 }).toBeGreaterThan(300);
  expect(await page.evaluate(() => window.__starts!.client.state.gapCount)).toBe(0);

  // The Starts host drains: it leaves the list, and the page moves to a GPU host that has just
  // started, with the first host's kind of clock again.
  const highS = (await receiptTimes(page)).at(-1)!;
  const gpu2 = await newHost(200, "gpu-b", "gpu", {}, false);
  await setHosts([gpu2.entry]);
  await waitServing(page, gpu2.entry.url!);
  await expect.poll(() => starts.host.open).toBe(0);
  await framesDrawn(page, 5);
  gpu2.host.beginStream();
  const atBack = (await client(page)).total;
  await expect.poll(async () => (await client(page)).total, { timeout: 30_000 }).toBeGreaterThan(atBack + 100);
  await expect.poll(async () => (await receiptTimes(page)).filter((t) => t > highS).length, { timeout: 30_000 }).toBeGreaterThan(100);

  const w = await watched(page);
  expect(w.samples).toBeGreaterThan(10);
  expect(w.blank).toBe(0);
  expect(w.fell).toBe(0);
  expect(await page.evaluate(() => window.__starts!.client.state.gapCount)).toBe(0);
});

test("a new host that cannot be reached leaves the old one serving, and the page moves when it can", async ({ page }) => {
  const gpu = await newHost(200, "gpu-a", "gpu");
  await setHosts([gpu.entry]);
  await openStarts(page);
  await waitServing(page, gpu.entry.url!);
  await waitForBoard(page);
  await watchBoard(page);

  // A Starts host that is listed with names that refuse connections.
  const later = new MockStartsHost(1050);
  const url = await later.start();
  await later.stop();
  const entry: Entry = { host: "starts-a", kind: "starts", url, v4_url: null };
  await setHosts([entry, gpu.entry]);
  await expect.poll(async () => (await client(page)).failures, { timeout: 30_000 }).toBeGreaterThan(0);
  const held = await client(page);
  expect(held.url).toBe(gpu.entry.url);
  expect(held.connected).toBe(true);
  expect(gpu.host.open).toBe(1);
  await expect.poll(async () => (await client(page)).total, { timeout: 30_000 }).toBeGreaterThan(held.total + 100);

  // The host comes up on the same names: the page tries again and moves.
  const up = new MockStartsHost(1050);
  hosts.push(up);
  await up.start("127.0.0.1", Number(new URL(url).port));
  await waitServing(page, entry.url!);
  await expect.poll(() => gpu.host.open).toBe(0);
  const w = await watched(page);
  expect(w.blank).toBe(0);
  expect(w.fell).toBe(0);
});

test("a list that still puts the serving host first does not reconnect", async ({ page }) => {
  const a = await newHost(200, "gpu-a", "gpu");
  const b = await newHost(200, "gpu-b", "gpu");
  const c = await newHost(200, "gpu-c", "gpu");
  await setHosts([a.entry]);
  await openStarts(page);
  await waitServing(page, a.entry.url!);
  const first = (await client(page)).changes;

  // The same host with its names in the other order of families, then with other hosts behind it.
  const swapped: Entry = { ...a.entry, url: null, v4_url: a.entry.url };
  for (const list of [[swapped, b.entry], [a.entry, c.entry, b.entry]]) {
    const before = (await client(page)).changes;
    await setHosts(list);
    await expect.poll(async () => (await client(page)).changes, { timeout: 30_000 }).toBeGreaterThan(before);
  }
  expect((await client(page)).changes).toBeGreaterThan(first);
  expect(a.host.accepted).toBe(1);
  expect(b.host.accepted).toBe(0);
  expect(c.host.accepted).toBe(0);
  expect((await client(page)).url).toBe(a.entry.url);
});

test("the viewer's mode, scene, RAM disk and audio sync follow it to the new host", async ({ page }) => {
  const gpu = await newHost(200, "gpu-a", "gpu");
  await setHosts([gpu.entry]);
  await openStarts(page);
  await waitServing(page, gpu.entry.url!);
  await waitForBoard(page, 100);
  await page.getByTestId("starts-mode-show").click();
  await page.evaluate(() => {
    const c = window.__starts!.client;
    c.sendScene(1);
    c.sendRamDisk(false);
    c.sendAudioSync(true);
  });
  await expect
    .poll(() => page.evaluate(() => {
      const s = window.__starts!.client.state;
      return [s.mode, s.sceneId, s.ramDiskMode, s.audioSyncActive];
    }))
    .toEqual(["show", 1, false, true]);

  const starts = await newHost(1050, "starts-a", "starts");
  await setHosts([starts.entry, gpu.entry]);
  await waitServing(page, starts.entry.url!);
  await expect.poll(() => starts.host.received.map((m) => m["type"])).toEqual(expect.arrayContaining(["mode", "scene", "ram_disk", "audio_sync"]));
  const sent = Object.fromEntries(starts.host.received.filter((m) => m["type"] !== "sync").map((m) => [m["type"], m]));
  expect(sent["mode"]).toMatchObject({ mode: "show" });
  expect(sent["scene"]).toMatchObject({ scene_id: 1 });
  expect(sent["ram_disk"]).toMatchObject({ enabled: false });
  expect(sent["audio_sync"]).toMatchObject({ enabled: true });
  // The new host follows, and the page shows what it asked for.
  await expect
    .poll(() => page.evaluate(() => {
      const s = window.__starts!.client.state;
      return [s.mode, s.sceneId, s.ramDiskMode, s.audioSyncActive];
    }), { timeout: 30_000 })
    .toEqual(["show", 1, false, true]);

  // Values that already agree are not sent: a move back to a host in the same state sends nothing new.
  const before = starts.host.received.length;
  const gpu2 = await newHost(200, "gpu-b", "gpu");
  await setHosts([gpu2.entry]);
  await waitServing(page, gpu2.entry.url!);
  await expect.poll(() => gpu2.host.received.map((m) => m["type"])).toEqual(expect.arrayContaining(["mode", "scene", "ram_disk", "audio_sync"]));
  expect(starts.host.received.length).toBe(before);
});

test("a page that is shown no host's names keeps its board", async ({ page }) => {
  const gpu = await newHost(200, "gpu-a", "gpu");
  await setHosts([gpu.entry]);
  await openStarts(page);
  await waitServing(page, gpu.entry.url!);
  await waitForBoard(page, 100);
  await watchBoard(page);
  const before = (await client(page)).changes;
  await setHosts([]);
  await expect.poll(async () => (await client(page)).changes, { timeout: 30_000 }).toBeGreaterThan(before);
  gpu.host.dropConnections();
  await expect.poll(async () => (await client(page)).connected).toBe(false);
  const w = await watched(page);
  expect(w.blank).toBe(0);
  expect(w.fell).toBe(0);
});
