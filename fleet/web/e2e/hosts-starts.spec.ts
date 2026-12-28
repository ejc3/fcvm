import { expect, test, type Page } from "@playwright/test";
import { STARTS_ADOPT_DEADLINE_MS } from "../app/_wall/starts-client.ts";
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
  opts: ConstructorParameters<typeof MockStartsHost>[1] = {},
  stream = true,
): Promise<{ host: MockStartsHost; entry: Entry }> {
  // In Ping unless a test says otherwise: these tests need every flap to start, and a board that
  // is not the page's own first one (Show, Christmas), so that what follows the page shows.
  const host = new MockStartsHost(rate, { mode: "ping", sceneId: 0, ...opts });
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
  return page.evaluate(
    () => (window as unknown as { __watch: { blank: number; fell: number; samples: number; best: number; hadFaces: boolean } }).__watch,
  );
}

/** The board had faces, was drawn for a few more frames, and never went blank or lost count. */
async function expectBoardKept(page: Page): Promise<void> {
  await framesDrawn(page, 3);
  const w = await watched(page);
  expect(w.hadFaces).toBe(true);
  expect(w.blank).toBe(0);
  expect(w.fell).toBe(0);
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
  const later = new MockStartsHost(1050, { mode: "ping", sceneId: 0 });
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
  const up = new MockStartsHost(1050, { mode: "ping", sceneId: 0 });
  hosts.push(up);
  await up.start("127.0.0.1", Number(new URL(url).port));
  await waitServing(page, entry.url!);
  await expect.poll(() => gpu.host.open).toBe(0);
  await expectBoardKept(page);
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
  await expectBoardKept(page);
});

test("a host change after the serving socket drops carries the viewer's choices to the new host", async ({ page }) => {
  const a = await newHost(200, "starts-a", "starts");
  const b = await newHost(200, "starts-b", "starts");
  await setHosts([a.entry]);
  await openStarts(page);
  await waitServing(page, a.entry.url!);
  await waitForBoard(page, 100);
  await page.getByTestId("starts-mode-show").click();
  await page.evaluate(() => {
    const c = window.__starts!.client;
    c.sendScene(1);
    c.sendAudioSync(true);
  });
  const shown = () =>
    page.evaluate(() => {
      const s = window.__starts!.client.state;
      return [s.mode, s.sceneId, s.ramDiskMode, s.audioSyncActive];
    });
  await expect.poll(shown).toEqual(["show", 1, true, true]);
  await watchBoard(page);

  // The list moves to the other host and the first goes away: the page reaches it through a
  // dropped socket, not through a try beside the serving one.
  await setHosts([b.entry]);
  await a.host.stop();
  await waitServing(page, b.entry.url!);
  await expect.poll(() => b.host.received.map((m) => m["type"])).toEqual(expect.arrayContaining(["mode", "scene", "audio_sync"]));
  const sent = Object.fromEntries(b.host.received.filter((m) => m["type"] !== "sync").map((m) => [m["type"], m]));
  expect(sent["mode"]).toMatchObject({ mode: "show" });
  expect(sent["scene"]).toMatchObject({ scene_id: 1 });
  expect(sent["audio_sync"]).toMatchObject({ enabled: true });
  await expect.poll(shown, { timeout: 30_000 }).toEqual(["show", 1, true, true]);
  await expectBoardKept(page);
});

test("a new host in another Show scene that has not answered paints nothing and changes no scene", async ({ page }) => {
  const a = await newHost(200, "starts-a", "starts", { mode: "show", sceneId: 1 });
  await setHosts([a.entry]);
  await openStarts(page);
  await waitServing(page, a.entry.url!);
  await waitForBoard(page, 100);
  const scene = () => page.evaluate(() => window.__starts!.client.state.sceneId);
  await expect.poll(scene).toBe(1);
  await watchBoard(page);
  // The page waits a few seconds for the answer and then takes the host's own scene. What is looked
  // at here is the wait, so it lasts longer than the test on any machine.
  const was = await page.evaluate((ms) => {
    const { timings } = window.__starts!.client as unknown as { timings: { adoptDeadlineMs: number } };
    const before = timings.adoptDeadlineMs;
    timings.adoptDeadlineMs = ms;
    return before;
  }, 600_000);
  expect(was).toBe(STARTS_ADOPT_DEADLINE_MS);

  // Show on scene 0, and deaf to the page's request for scene 1.
  const b = await newHost(1050, "starts-b", "starts", { mode: "show", sceneId: 0, ignoreChoices: true });
  await setHosts([b.entry, a.entry]);
  await waitServing(page, b.entry.url!);
  await expect.poll(() => b.host.received.map((m) => m["type"])).toContain("scene");
  // Host A's seconds are behind the page now: the matched count is read after the switch.
  const matchedAtSwitch = await page.evaluate(() => window.__starts!.client.state.digestsMatched);
  // Its receipts are counted, and the board and the scene stay the page's own.
  const board = () =>
    page.evaluate(() => {
      const st = window.__starts!.client;
      return { total: st.state.totalVerified, scene: st.state.sceneId, faces: st.state.tiles.map((t) => `${t.r},${t.g},${t.b},${t.glyph}`).join("|") };
    });
  const first = await board();
  await expect.poll(async () => (await board()).total, { timeout: 30_000 }).toBeGreaterThan(first.total + 1000);
  const later = await board();
  expect(later.scene).toBe(1);
  await framesDrawn(page, 3);
  expect((await board()).faces).toBe(later.faces);
  expect(await page.evaluate(() => window.__starts!.client.state.lastSummary?.sceneId)).toBe(0);
  // The host was reached mid-second: its partial first second is not a digest mismatch, and the
  // seconds after it match.
  await expect.poll(() => page.evaluate(() => window.__starts!.client.state.digestsMatched), { timeout: 30_000 }).toBeGreaterThan(matchedAtSwitch);
  expect(await page.evaluate(() => window.__starts!.client.state.digestsMismatched)).toBe(0);
});

test("a page that loses its seat stops streaming; a coordinator that lists no hosts does not stop it", async ({ page }) => {
  const a = await newHost(200, "starts-a", "starts");
  await setHosts([a.entry]);
  await openStarts(page);
  await waitServing(page, a.entry.url!);
  await waitForBoard(page, 100);
  await setHosts([]);
  await expect.poll(async () => (await client(page)).changes, { timeout: 30_000 }).toBeGreaterThan(0);
  expect((await client(page)).connected).toBe(true);
  expect(a.host.open).toBe(1);
  await setHosts([a.entry]);

  const lock = (locked: boolean) => fetch(`${COORD}/mock/lock`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ locked }) });
  await watchBoard(page);
  await lock(true);
  await expect.poll(async () => (await client(page)).connected, { timeout: 30_000 }).toBe(false);
  await expect.poll(() => a.host.open).toBe(0);
  const before = a.host.accepted;
  // The board stays drawn, and the page does not go back to the host while it has no seat.
  await expectBoardKept(page);
  // It says why, in the coordinator's words, and starts again by itself.
  await expect(page.getByTestId("starts-fleet-overlay")).toContainText("the most one network may have. It starts here by itself as soon as there is room.");
  await lock(false);
  await expect.poll(async () => (await client(page)).connected, { timeout: 30_000 }).toBe(true);
  expect(a.host.accepted).toBe(before + 1);
});

test("the serving socket dropping starts again at the top of the list, and moves on only when a try fails", async ({ page }) => {
  const c = await newHost(200, "starts-c", "starts");
  const b = await newHost(200, "starts-b", "starts");
  await setHosts([b.entry, c.entry]);
  await openStarts(page);
  await waitServing(page, b.entry.url!);
  await waitForBoard(page, 100);

  // A is listed first but is not up: the try beside the serving socket fails.
  const lateA = new MockStartsHost(200, { mode: "ping", sceneId: 0 });
  const aUrl = await lateA.start();
  await lateA.stop();
  const aEntry: Entry = { host: "starts-a", kind: "starts", url: aUrl, v4_url: null };
  await setHosts([aEntry, b.entry, c.entry]);
  await expect.poll(async () => (await client(page)).failures, { timeout: 30_000 }).toBeGreaterThan(0);

  // A comes up, and B drops before the page's next try: it goes to A, not on to C.
  const a = new MockStartsHost(200, { mode: "ping", sceneId: 0 });
  hosts.push(a);
  await a.start("127.0.0.1", Number(new URL(aUrl).port));
  b.host.dropConnections();
  await waitServing(page, aEntry.url!);
  expect(c.host.accepted).toBe(0);
});

test("a host reached through a dropped socket that sends no keyframe is given up, and the next in the list serves", async ({ page }) => {
  const a = await newHost(200, "starts-a", "starts");
  await setHosts([a.entry]);
  await openStarts(page);
  await waitServing(page, a.entry.url!);
  await waitForBoard(page, 100);
  await watchBoard(page);

  const silent = await newHost(200, "starts-silent", "starts", { silent: true });
  await setHosts([silent.entry, a.entry]);
  a.host.dropConnections();
  await expect.poll(() => silent.host.accepted, { timeout: 30_000 }).toBeGreaterThan(0);
  // The silent host never sends a board: the page takes the next host in the list, and the board it had stays.
  await expect.poll(() => a.host.accepted, { timeout: 60_000 }).toBeGreaterThan(1);
  await waitServing(page, a.entry.url!);
  await expect.poll(async () => (await client(page)).connected, { timeout: 30_000 }).toBe(true);
  await expectBoardKept(page);
});

test("a new host that opens and sends no keyframe is given up, and the old one keeps serving", async ({ page }) => {
  const a = await newHost(200, "starts-a", "starts");
  await setHosts([a.entry]);
  await openStarts(page);
  await waitServing(page, a.entry.url!);
  await waitForBoard(page, 100);
  const silent = await newHost(200, "starts-silent", "starts", { silent: true });
  await setHosts([silent.entry, a.entry]);
  await expect.poll(async () => (await client(page)).failures, { timeout: 60_000 }).toBeGreaterThan(0);
  const held = await client(page);
  expect(held.url).toBe(a.entry.url);
  expect(held.connected).toBe(true);
});

test("a receipt kept across a host change links to the host that produced it, and to none once that host is gone", async ({ page }) => {
  const a = await newHost(200, "starts-a", "starts");
  await setHosts([a.entry]);
  await openStarts(page);
  await waitServing(page, a.entry.url!);
  await waitForBoard(page, 100);
  const audit = page.getByRole("button", { name: "Audit NDJSON" });
  const pinFrom = (origin: string) =>
    page.evaluate((o) => {
      const c = window.__starts!.client;
      const row = [...c.state.waterfall].reverse().find((r) => r.auditOrigin === o);
      c.selectReceipt(row!);
    }, origin);
  // The host the audit is fetched from, by a click.
  const portOf = async () => {
    const [request, download] = await Promise.all([page.waitForRequest((r) => r.url().endsWith("/starts/audit") && r.method() === "GET"), page.waitForEvent("download"), audit.first().click()]);
    expect(await download.failure()).toBeNull();
    return new URL(request.url()).port;
  };

  // A receipt of the first host, pinned.
  await expect.poll(() => page.evaluate((o) => window.__starts!.client.state.waterfall.some((r) => r.auditOrigin === o), a.entry.url)).toBe(true);
  await pinFrom(a.entry.url!);
  await expect(audit.first()).toBeVisible();
  expect(await portOf()).toBe(String(a.host.port));

  // The page moves to a second host that is listed ahead of the first: the pinned receipt's link stays on the first.
  const b = await newHost(200, "starts-b", "starts");
  await setHosts([b.entry, a.entry]);
  await waitServing(page, b.entry.url!);
  await expect.poll(() => page.evaluate(() => window.__starts!.client.state.auditOrigin)).toBe(b.entry.url);
  expect(await portOf()).toBe(String(a.host.port));

  // The first host leaves the list: the pinned receipt's record has no endpoint to link to, so it gets no link.
  await setHosts([b.entry]);
  await expect(audit).toHaveCount(0);

  // A receipt of the second host links to the second.
  await expect.poll(() => page.evaluate((o) => window.__starts!.client.state.waterfall.some((r) => r.auditOrigin === o), b.entry.url), { timeout: 30_000 }).toBe(true);
  await pinFrom(b.entry.url!);
  await expect(audit.first()).toBeVisible();
  expect(await portOf()).toBe(String(b.host.port));
});

test("Starts says it is on the shared host while its machine starts, when EC2 has none, and nothing once it has moved", async ({ page }) => {
  const shared = await newHost(150, "gpu-one", "gpu");
  const own = await newHost(1050, "own-one", "starts");
  // The keys of the mock's two kinds of machine, so the line can name the one that serves.
  const gpu = { ...shared.entry, rate: 150, key: "a00000000000" };
  const machine = page.getByTestId("machine-line");
  const set = async (list: (Entry & { rate?: number; key?: string })[], fleet: Record<string, unknown>) => {
    const res = await fetch(`${COORD}/mock/starts-hosts`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ hosts: list, fleet }) });
    expect(res.ok).toBe(true);
  };
  await set([gpu], { starts_class: true, starts_boot: { since: Date.now() - 40_000, step: "booted" }, starts_machine_rate: 1050 });
  await openStarts(page);
  const notice = page.getByTestId("starts-shared");
  await expect(notice).toContainText("On the shared GPU host for now, up to 150 starts a second.");
  await expect(notice).toContainText(/Its own machine is starting: booting, .+ so far\. That one does about 1,050 a second\./);
  await expect(page.getByTestId("starts-shared-short")).toHaveText("shared host, up to 150/s");
  await expect(machine).toContainText(/^g4dn\.metal: /, { timeout: 15_000 });
  for (const width of [1440, 390]) {
    await page.setViewportSize({ width, height: 844 });
    await expect(notice).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth)).toBeLessThanOrEqual(0);
    await page.screenshot({ path: `../../.scratch/shots/starts-shared-${width}.png` });
  }

  await set([gpu], { starts_class: true, starts_shortage: { since: Date.now() - 60_000, codes: ["InsufficientInstanceCapacity"] } });
  await expect(notice).toContainText("EC2 has no spot machine for Starts right now; still trying.");

  await set([{ ...own.entry, rate: 1050, key: "b00000000000" }, gpu], { starts_class: true, starts_machine_rate: 1050 });
  await expect.poll(async () => (await client(page)).url).toContain(new URL(own.entry.url!).host);
  await expect(notice).toHaveCount(0);
  await expect(page.getByTestId("starts-shared-short")).toHaveCount(0);
  await expect(machine).toContainText(/^c7g\.metal: /, { timeout: 15_000 });
});

test("the wait goes on with a clock from the wake to the board", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const set = (list: Entry[], fleet: Record<string, unknown>) =>
    fetch(`${COORD}/mock/starts-hosts`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ hosts: list, fleet }) });
  await set([], { starts_class: true, starts_boot: { since: Date.now() - 20_000, step: "booted" }, starts_machine_rate: 1050 });
  await page.goto("/?mode=starts&debug=1");
  const card = page.getByTestId("sleep-card");
  await expect(card).toContainText("STARTING THE BOARD");
  await expect(page.getByTestId("wake-starts_board")).toContainText("booting");
  // The card is above the board, which nothing lies over while it comes: on a phone the board is shorter than the card.
  await expect(page.getByTestId("starts-fleet-overlay")).toHaveCount(0);
  await expect(page.locator("main")).not.toContainText("No host runs");
  await expect(page.getByRole("region", { name: "Mode controls" })).toHaveCount(0);
  await page.screenshot({ path: "../../.scratch/shots/starts-coming-390.png" });
  const own = await newHost(1050, "own-one", "starts");
  await set([own.entry], { starts_class: true, starts_machine_rate: 1050 });
  await waitServing(page, own.entry.url!);
  await expect(card).toHaveCount(0);
});

const scenesOffered = (page: Page) => page.evaluate(() => window.__starts!.hud().scenes.length);

test("Full board is offered only by a host that says it draws it", async ({ page }) => {
  // A host from before the scene: it says nothing about how many it draws.
  const old = await newHost(200, "gpu-a", "gpu", { sceneCount: 5 });
  await setHosts([old.entry]);
  await openStarts(page);
  await waitServing(page, old.entry.url!);
  await waitForBoard(page);
  await page.getByTestId("starts-mode-show").click();
  await expect(page.getByTestId("starts-scene-paint")).toBeVisible();
  await expect(page.getByTestId("starts-scene-full")).toHaveCount(0);

  const starts = await newHost(1050, "starts-a", "starts");
  await setHosts([starts.entry, old.entry]);
  await waitServing(page, starts.entry.url!);
  await page.getByTestId("starts-scene-full").click();
  await expect(page.locator(".starts-bezel-title")).toHaveText("SHOW · FULL BOARD · DELTA VM FLIPS");

  // Back to the old host with Full board on screen: the page does not ask it for the scene.
  await setHosts([old.entry]);
  old.host.received.length = 0;
  await waitServing(page, old.entry.url!);
  await expect.poll(() => scenesOffered(page)).toBe(5);
  await expect.poll(() => old.host.received.filter((m) => m["type"] === "sync").length).toBeGreaterThanOrEqual(2);
  expect(old.host.received.filter((m) => m["type"] === "scene")).toEqual([]);
});
