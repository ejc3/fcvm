// Phones mode (`?mode=phones`) against the mock fleet with four phones
// (playwright.phones.config.ts): the seamless picture, the zoom every viewer shares, an opened
// phone, taking it over and its fixed actions. The wall at `/` keeps its own suite.

import { expect, test, type Browser, type Page } from "@playwright/test";
import { COORD, admin, mockState, expectLanding, expectStillTileLit, expectStoppedTileDimmed, wholeSnapshots } from "./helpers.ts";

const PHONES = 4;

const view = (page: Page) => page.evaluate(() => window.__phones!.view());
const bezels = (page: Page) => page.getByTestId("phone-bezel");

type MockPhones = { zoomed_out: boolean; tiles: { id: string; phase: string; borrowed: { session: string; viewer: string } | null; last_relaunch: { by: string; first_frame_at: number | null } }[] };
const mockPhones = async () => ((await mockState()).state as unknown as { phones: MockPhones }).phones;
const phoneActions = async () =>
  ((await (await fetch(`${COORD}/mock/phone-actions`)).json()) as { actions: { action: string; phone: string; session: string; x?: number; y?: number }[] }).actions;
const taps = async () => (await phoneActions()).filter((a) => a.action === "tap");

/** Open the phones page and wait until every phone draws at the common t. */
async function openPhones(page: Page, synced = PHONES): Promise<void> {
  await page.goto("/?mode=phones&debug=1");
  await page.waitForFunction(() => window.__phones !== undefined);
  await expect.poll(async () => page.evaluate(() => window.__phones!.client.bench?.tilesSynced ?? 0), { timeout: 30_000 }).toBeGreaterThanOrEqual(synced);
}

async function viewer(browser: Browser, width = 1024, height = 640): Promise<Page> {
  const page = await (await browser.newContext({ viewport: { width, height } })).newPage();
  await openPhones(page);
  return page;
}

test.describe.configure({ mode: "serial" });

test.beforeEach(async () => {
  await admin("/mock/phones", { release_all: true, zoomed_out: false });
  await expect.poll(async () => (await mockPhones()).tiles.every((t) => t.phase === "running"), { timeout: 15_000 }).toBe(true);
});

test("shows the four phones seamless: one picture, every phone drawn at the common t, no bezel", async ({ page }) => {
  await openPhones(page);
  const v = await view(page);
  expect(v.title).toBe("Phones");
  expect(v.plan.image).toBeNull();
  expect(v.plan.direct.map((d) => d.id)).toEqual(["d:phone:1", "d:phone:2", "d:phone:3", "d:phone:4"]);
  // Neighbours share edges: no gap between one phone's screen and the next.
  const boxes = v.layout!.phones.map((p) => p.box!);
  for (let i = 1; i < boxes.length; i++) expect(boxes[i]!.x).toBe(boxes[i - 1]!.x + boxes[i - 1]!.w);
  expect(boxes[0]!.x).toBe(v.layout!.image.x);
  await expect(bezels(page)).toHaveCount(0);
  await expect(page.getByTestId("phones-zoom")).toHaveText("Zoom out");
  // Each phone drew a frame at the same t, and the picture is not black.
  const shot = await page.evaluate(
    (bs) => window.__phones!.client.capture(bs.map((b) => ({ x: b.x + b.w / 2, y: b.y + b.h / 2 }))),
    boxes,
  );
  for (let i = 1; i <= PHONES; i++) expect(shot.shown[`d:phone:${i}`], `phone ${i}`).toMatch(/^(fade@)?sync@/);
  expect(shot.pixels.some((px) => px[0] + px[1] + px[2] > 60)).toBe(true);
});

test("the seamless phones are drawn at one t when one phone's frames arrive late", async ({ page }) => {
  await admin("/mock/fault", { cadence: { "phone-2": "late" } });
  try {
    await openPhones(page);
    await expect
      .poll(
        async () => {
          const shown = await page.evaluate(async () => Object.values((await window.__phones!.client.capture([])).shown));
          return shown.length === 4 && new Set(shown).size === 1 && shown[0]!.startsWith("sync@");
        },
        { timeout: 45_000, intervals: [100], message: "all four phones show one t" },
      )
      .toBe(true);
  } finally {
    await admin("/mock/fault", { cadence: { "phone-2": "moving" } });
  }
});

test("a phone whose screen stands still beside moving ones is drawn at full brightness", async ({ page }) => {
  // A standing phone repeats one stamped picture once a second (#2937).
  await openPhones(page);
  await expectStillTileLit(page, "__phones", "d:phone:2", "phone-2", "held");
});

test("a phone whose stream stops sending is dimmed, and lit again when it sends", async ({ page }) => {
  await openPhones(page);
  await expectStoppedTileDimmed(page, "__phones", "d:phone:2", "phone-2", (await view(page)).layout!.phones[1]!.box!);
});

test("the phones stream at lo first, then all at std once the link has carried lo, and none loses its picture on the way", async ({ page }) => {
  await openPhones(page);
  const asked = async () => (await view(page)).plan.direct.map((d) => new URL(d.url!).searchParams.get("q") ?? "std");
  expect(await asked()).toEqual(Array(PHONES).fill("lo"));
  await page.evaluate(() => window.__phones!.client.traceStart());
  const seen = new Set<string>();
  await expect
    .poll(
      async () => {
        const q = await asked();
        seen.add(q.join());
        return q;
      },
      { timeout: 60_000 },
    )
    .toEqual(Array(PHONES).fill("std"));
  // Never one phone at another quality than its neighbour.
  expect([...seen]).toEqual([Array(PHONES).fill("lo").join(), Array(PHONES).fill("std").join()]);
  // The new sockets deliver: the picture moves on, at one t for every phone.
  const t = await page.evaluate(() => window.__phones!.client.getState().frames!.T!);
  await expect.poll(async () => page.evaluate(() => window.__phones!.client.getState().frames!.T!), { timeout: 15_000 }).toBeGreaterThan(t + 1);
  await expect.poll(async () => page.evaluate(() => window.__phones!.client.bench?.tilesSynced ?? 0), { timeout: 15_000 }).toBe(PHONES);
  const trace = await page.evaluate(() => window.__phones!.client.traceStop());
  expect(trace.length).toBeGreaterThan(20);
  expect(trace.filter((x) => x.missing > 0)).toEqual([]);
});

test("asleep: the wall's sleep card with its Wake button, and a click wakes the fleet", async ({ page }) => {
  const power = async () => ((await mockState()).state as unknown as { fleet: { power: { state: string } } }).fleet.power.state;
  await openPhones(page);
  // Held asleep, as the coordinator holds a fleet nobody new has arrived at for an hour.
  await admin("/mock/power", { sleep: true, hold: true });
  try {
    const card = page.getByTestId("sleep-card");
    await expect(card).toContainText("Asleep.");
    await page.waitForTimeout(500);
    expect(await power()).toBe("asleep");
    await card.getByTestId("wake").click();
    await expect(card).toContainText(/WAKING (\d+ GPUs|THE GPUs)/);
    await expect.poll(power, { timeout: 20_000 }).toBe("awake");
    await expect(card).toHaveCount(0);
  } finally {
    await admin("/mock/power", { wake: true });
    await expect.poll(power, { timeout: 20_000 }).toBe("awake");
  }
});

test("the wall at / has no phones in it", async ({ page }) => {
  await page.goto("/?debug=1");
  await page.waitForFunction(() => window.__fleet !== undefined);
  await expect(page.getByTestId("stage")).toBeVisible();
  await expect(page.getByTestId("phones")).toHaveCount(0);
  await expect(page.getByTestId("phones-zoom")).toHaveCount(0);
  expect(await page.evaluate(() => window.__phones === undefined)).toBe(true);
  // The wall's tiles are the wall's: the phones are not among them.
  const ids = await page.evaluate(() => window.__fleet!.view().tiles.map((t) => t.id));
  expect(ids.some((id) => id.startsWith("phone"))).toBe(false);
  await page.goto("/?mode=other&debug=1");
  await page.waitForFunction(() => window.__fleet !== undefined);
});

test("both headers carry the Wall / Phones switch: each view is one click from the other, and the query is kept", async ({ page, browser }) => {
  await openPhones(page);
  await expect(page.getByTestId("mode-phones")).toHaveAttribute("aria-current", "page");
  await expect(page.getByTestId("mode-wall")).toHaveAttribute("href", "/?debug=1");
  await page.getByTestId("mode-wall").click();
  await page.waitForFunction(() => window.__fleet !== undefined);
  await expect(page).toHaveURL(/\/\?debug=1$/);
  await expect(page.getByTestId("mode-wall")).toHaveAttribute("aria-current", "page");
  await expect(page.getByTestId("mode-phones")).toBeInViewport();
  await page.getByTestId("mode-phones").click();
  await page.waitForFunction(() => window.__phones !== undefined);
  await expect(page).toHaveURL(/\/\?debug=1&mode=phones$/);
  await expect(page.getByTestId("phones")).toBeVisible();
  // On a phone-sized screen the switch is on screen in both views too.
  const small = await (await browser.newContext({ viewport: { width: 390, height: 844 } })).newPage();
  await small.goto("/?debug=1");
  await small.waitForFunction(() => window.__fleet !== undefined);
  await expect(small.getByTestId("mode-phones")).toBeInViewport();
  await small.getByTestId("mode-phones").click();
  await small.waitForFunction(() => window.__phones !== undefined);
  await expect(small.getByTestId("mode-wall")).toBeInViewport();
  await small.context().close();
});

test("Zoom out moves the phones apart into bezels, each labelled with its restore, and Zoom in puts them back", async ({ page }) => {
  await openPhones(page);
  await page.getByTestId("phones-zoom").click();
  await expect(bezels(page)).toHaveCount(PHONES);
  await expect(page.getByTestId("phones")).toHaveAttribute("data-progress", "1.000");
  await expect(page.getByTestId("phones-zoom")).toHaveText("Zoom in");
  expect((await mockPhones()).zoomed_out).toBe(true);
  const v = await view(page);
  const L = v.layout!;
  const bodies = L.phones.map((p) => p.bezel!);
  for (let i = 0; i < bodies.length; i++) {
    for (let j = i + 1; j < bodies.length; j++) {
      const a = bodies[i]!;
      const b = bodies[j]!;
      expect(a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h, `bodies ${i} and ${j} overlap`).toBe(false);
    }
  }
  // Each screen keeps its frame's aspect: the stream's own size (the mock rounds a width to an even number).
  const sizes = await page.evaluate(() => Object.fromEntries(Object.entries(window.__phones!.client.getState().frames!.tiles).map(([k, t]) => [k, t.width / t.height])));
  for (const p of L.phones) {
    expect(p.box!.w / p.box!.h).toBeCloseTo(sizes[`d:${p.id}`]!, 2);
    expect(p.box!.w / p.box!.h).toBeCloseTo(9 / 16, 1);
  }
  // The stream still draws in the moved box.
  await expect.poll(async () => page.evaluate(() => window.__phones!.client.bench?.tilesSynced ?? 0)).toBe(PHONES);
  await expect(page.getByTestId("phone-label-phone:2")).toContainText(/^Phone 2 · restored in \d+\.\d s$/);
  // The coordinator takes one zoom per viewer every 2 s (FLEET_MOCK_PHONE_ZOOM_GAP_MS).
  await page.waitForTimeout(2100);
  await page.getByTestId("phones-zoom").click();
  await expect(bezels(page)).toHaveCount(0);
  await expect(page.getByTestId("phones-zoom")).toHaveText("Zoom out");
});

/**
 * The zoomed-out page with two phones (this suite's mock runs four: the page is sent the first
 * two). `bare`: phone 2 has no restore to report, so its line is its name alone.
 */
async function twoPhones(browser: Browser, width: number, height: number, bare = false): Promise<Page> {
  await admin("/mock/phones", { zoomed_out: true });
  const page = await (await browser.newContext({ viewport: { width, height } })).newPage();
  await page.routeWebSocket(/\/live$/, (ws) => {
    wholeSnapshots(ws).onMessage((m) => {
      const msg = typeof m === "string" ? (JSON.parse(m) as { state?: { phones?: { tiles: { last_relaunch: unknown }[] } } }) : null;
      const phones = msg?.state?.phones;
      if (phones) phones.tiles = phones.tiles.slice(0, 2).map((t, i) => (bare && i === 1 ? { ...t, last_relaunch: null } : t));
      ws.send(msg === null ? m : JSON.stringify(msg));
    });
  });
  await openPhones(page, 2);
  await expect(page.getByTestId("phones")).toHaveAttribute("data-progress", "1.000");
  await expect(page.getByTestId("phone-label-phone:1")).toContainText(/restored in \d+\.\d s$/);
  return page;
}

/**
 * The line under each phone, after rewriting `from` to `to` in its text. `clipped` counts the
 * boxes that cut their text with nothing to show it (no ellipsis); `cut`, those that cut it at all.
 */
const labelLines = (page: Page, from: RegExp = /$^/, to = "") =>
  page.evaluate(
    ([source, to]) =>
      [...document.querySelectorAll('[data-testid^="phone-label-"] > span:not(.tap-note)')].map((line) => {
        const walker = document.createTreeWalker(line, NodeFilter.SHOW_TEXT);
        while (walker.nextNode()) walker.currentNode.nodeValue = walker.currentNode.nodeValue!.replace(new RegExp(source!), to!);
        const over = [line, ...line.querySelectorAll("*")].filter((e) => getComputedStyle(e).display !== "inline" && e.scrollWidth > e.clientWidth);
        const r = line.getBoundingClientRect();
        return {
          text: line.textContent,
          cut: over.length,
          clipped: over.filter((e) => getComputedStyle(e).textOverflow !== "ellipsis").length,
          height: r.height,
          inside: r.left >= 0 && r.right <= window.innerWidth,
        };
      }),
    [from.source, to] as const,
  );

// Portrait phones, a phone on its side, and a short wide window.
for (const [width, height] of [[390, 780], [360, 780], [667, 375], [1024, 400]] as const) {
  test(`at ${width}x${height} the line under each of two phones shows its whole restore time and keeps its size`, async ({ browser }) => {
    const page = await twoPhones(browser, width, height);
    const bodies = (await view(page)).layout!.phones.map((p) => p.bezel!);
    expect(bodies.map((b) => b.y)).toEqual([bodies[0]!.y, bodies[0]!.y]);
    const restored = await labelLines(page, /\d+\.\d s/, "12.4 s");
    expect(restored.map((l) => l.text)).toEqual([1, 2].map((i) => `Phone ${i} · restored in 12.4 s`));
    expect(restored.map(({ cut, clipped, inside }) => ({ cut, clipped, inside }))).toEqual(Array(2).fill({ cut: 0, clipped: 0, inside: true }));
    const restoring = await labelLines(page, /restored in 12\.4 s/, "Restoring");
    expect(restoring.map((l) => l.height)).toEqual(restored.map((l) => l.height));
    if (width < 400) {
      // Opened, the phone's label and the note under it end above the bottom sheet.
      await page.getByTestId("phone-hit-phone:2").click();
      const note = (await page.getByTestId("phone-tap-note").boundingBox())!;
      const sheet = (await page.getByTestId("phone-panel").boundingBox())!;
      expect(note.y + note.height).toBeLessThanOrEqual(sheet.y);
    }
    await page.context().close();
    // A name alone takes the same room as a name with its restore.
    const named = await twoPhones(browser, width, height, true);
    const lines = await labelLines(named);
    expect(lines[1]!.text).toBe("Phone 2");
    expect(lines[1]!.height).toBe(lines[0]!.height);
    await named.context().close();
  });
}

test("the zoom is every viewer's: a second page sees the bezels when the first zooms out, and the first sees them go", async ({ page, browser }) => {
  await openPhones(page);
  const other = await viewer(browser);
  await expect(bezels(other)).toHaveCount(0);
  await page.getByTestId("phones-zoom").click();
  await expect(bezels(page)).toHaveCount(PHONES);
  await expect(bezels(other)).toHaveCount(PHONES);
  await expect(other.getByTestId("phones-zoom")).toHaveText("Zoom in");
  await other.getByTestId("phones-zoom").click();
  await expect(bezels(other)).toHaveCount(0);
  await expect(bezels(page)).toHaveCount(0);
  await other.context().close();
});

test("a zoom sent twice in a row is refused with the coordinator's reason", async ({ page }) => {
  await openPhones(page);
  await page.evaluate(() => {
    const c = window.__phones!.client;
    c.send("phones_zoom", { out: true });
    c.send("phones_zoom", { out: false });
  });
  await expect(page.getByTestId("phone-notice")).toHaveText(/^one zoom every 2 s; wait \d+ ms$/);
  expect((await mockPhones()).zoomed_out).toBe(true);
});

test("opening a phone shows its restore time and details beside it, other phones stop streaming, Escape returns", async ({ page }) => {
  await openPhones(page);
  await page.getByTestId("phone-hit-phone:2").click();
  const panel = page.getByTestId("phone-panel");
  await expect(panel).toBeVisible();
  await expect(panel.getByRole("heading", { name: "Phone 2" })).toBeVisible();
  await expect(page.getByTestId("phone-state")).toHaveText(/^Phone restored in \d+\.\d s$/);
  await expect(page.getByTestId("phone-rows")).toContainText("fleet-phone-2");
  await expect(page.getByTestId("phone-rows")).toContainText("648");
  await expect(page.getByRole("meter", { name: "GPU utilisation" })).toBeVisible();
  await expect(page.getByRole("meter", { name: "CPU" })).toBeVisible();
  await expect(page.getByTestId("timeline")).toContainText("snapshot restored");
  await expect(bezels(page)).toHaveCount(1);
  const v = await view(page);
  expect(v.plan.direct.map((d) => d.id)).toEqual(["d:phone:2"]);
  // On the left of the stage, clear of the panel.
  const panelBox = (await panel.boundingBox())!;
  const open = v.layout!.phones.find((p) => p.id === "phone:2")!;
  expect(open.bezel!.x + open.bezel!.w).toBeLessThanOrEqual(panelBox.x);
  await expect.poll(async () => page.evaluate(() => window.__phones!.client.bench?.tilesSynced ?? 0), { timeout: 15_000 }).toBe(1);
  await page.keyboard.press("Escape");
  await expect(panel).toHaveCount(0);
  await expect.poll(async () => (await view(page)).plan.direct.length).toBe(PHONES);
  await expect(page.getByTestId("phone-hit-phone:2")).toBeFocused();
});

test("taking a phone over gives the ten fixed actions; Rotate reaches the phone, and a bad name is refused", async ({ page }) => {
  await openPhones(page);
  await page.getByTestId("phone-hit-phone:3").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "free");
  await page.getByTestId("phone-take").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
  await expect(page.getByTestId("phone-countdown")).toHaveText(/^Returns in \d+ s$/);
  const labels = await page.getByTestId("phone-borrow").getByRole("group", { name: "Actions" }).getByRole("button").allTextContents();
  expect(labels).toEqual(["Switch screen", "Rotate", "Dark mode", "Dance", "Wave", "GPU benchmark", "Restart app", "Open nvidia.com", "Robot Park", "Reboot phone"]);
  const session = (await mockPhones()).tiles[2]!.borrowed!.session;
  await page.getByTestId("phone-action-rotate").click();
  await expect.poll(async () => (await phoneActions()).map((a) => [a.action, a.phone, a.session])).toEqual([["rotate", "phone-3", session]]);
  // Only the enumerated names get through, whatever the page sends.
  await page.evaluate(() => window.__phones!.client.send("phone_action", { action: "adb shell rm -rf /" }));
  await expect(page.getByTestId("phone-notice")).toHaveText("args.action must be one of switch_screen, rotate, dark_mode, dance, wave, gpu_benchmark, restart_app, open_browser, open_app, reboot_phone, tap");
  expect(await phoneActions()).toHaveLength(1);
  await page.getByTestId("phone-give-back").click();
  await expect.poll(async () => (await mockPhones()).tiles[2]!.borrowed).toBeNull();
});

test("a phone taken over is given back from the top of its panel, in view however far the panel is scrolled", async ({ page }) => {
  await page.setViewportSize({ width: page.viewportSize()!.width, height: 640 });
  await openPhones(page);
  await page.getByTestId("phone-hit-phone:3").click();
  await page.getByTestId("phone-take").click();
  const back = page.getByTestId("phone-give-back");
  await expect(back).toBeInViewport({ ratio: 1 });
  await page.getByTestId("phone-restore-total").scrollIntoViewIfNeeded();
  await expect(back).toBeInViewport({ ratio: 1 });
  await expect(page.getByTestId("phone-countdown")).toBeInViewport({ ratio: 1 });
  await expect(page.getByTestId("phone-back")).toBeInViewport({ ratio: 1 });
  // the two buttons share a row
  const [give, leave] = [(await back.boundingBox())!, (await page.getByTestId("phone-back").boundingBox())!];
  expect(Math.abs(give.y - leave.y)).toBeLessThan(4);
  if (process.env.FLEET_SCREENSHOT_DIR) await page.screenshot({ path: `${process.env.FLEET_SCREENSHOT_DIR}/phone-back-${page.viewportSize()!.width}.png` });
  await back.click();
  await expect.poll(async () => (await mockPhones()).tiles[2]!.borrowed).toBeNull();
  await expect(back).toHaveCount(0);
  await expect(page.getByTestId("phone-back")).toBeFocused();
});

test("a claim that ends by itself, with one of the phone's buttons focused, leaves the focus in the panel", async ({ page }) => {
  await openPhones(page);
  await page.getByTestId("phone-hit-phone:3").click();
  await page.getByTestId("phone-take").click();
  await page.getByTestId("phone-action-open_browser").focus();
  await expect(page.getByTestId("phone-action-open_browser")).toBeFocused();
  const claim = (await mockPhones()).tiles[2]!.borrowed!.session;
  await page.evaluate((c) => void window.__phones!.client.act("release_phone", { claim: c }), claim);
  await expect(page.getByTestId("phone-give-back")).toHaveCount(0);
  await expect(page.getByTestId("phone-back")).toBeFocused();
});

test("Open nvidia.com and Robot Park reach the phone taken over, in order, as their own actions", async ({ page }) => {
  await openPhones(page);
  await page.getByTestId("phone-hit-phone:3").click();
  await page.getByTestId("phone-take").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
  const session = (await mockPhones()).tiles[2]!.borrowed!.session;
  await expect(page.getByTestId("phone-action-open_browser")).toHaveText("Open nvidia.com");
  // Robot Park is in front: its button would change nothing on the phone
  await expect(page.getByTestId("phone-action-open_app")).toBeDisabled();
  await expect(page.getByTestId("phone-action-open_app")).toHaveAttribute("title", "Robot Park is in front");
  await page.getByTestId("phone-action-open_browser").click();
  await expect.poll(async () => (await phoneActions()).map((a) => [a.action, a.phone, a.session])).toEqual([["open_browser", "phone-3", session]]);
  await expect(page.getByTestId("phone-action-open_app")).toBeEnabled();
  // the coordinator takes one action a second from a holder
  await page.waitForTimeout(1100);
  await page.getByTestId("phone-action-open_app").click();
  await expect.poll(async () => (await phoneActions()).map((a) => a.action)).toEqual(["open_browser", "open_app"]);
  await page.getByTestId("phone-give-back").click();
  await expect.poll(async () => (await mockPhones()).tiles[2]!.borrowed).toBeNull();
});

test("a phone taken over shows its video, its GPU mirror or both, each with its bandwidth; the mirror alone closes the video", async ({ page }) => {
  await openPhones(page);
  await page.getByTestId("phone-hit-phone:2").click();
  await page.getByTestId("phone-take").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
  const views = page.getByTestId("phone-views").getByRole("button");
  expect(await views.allTextContents()).toEqual(["Video", "GPU mirror", "Both"]);
  await expect(page.getByTestId("phone-view-video")).toHaveAttribute("aria-pressed", "true");
  // Video: its readout only, and the phone's stream in the plan.
  await expect(page.getByTestId("phone-readout-video")).toContainText(/\d Mbit\/s · \d+\.\d MB · \d+ fps/);
  await expect(page.getByTestId("phone-readout-mirror")).toHaveCount(0);
  await expect(page.getByTestId("phone-mirror")).toBeHidden();

  // GPU mirror alone: the page stops receiving the phone's video, draws the mirror in its place,
  // and reads out the mirror's bandwidth and the calls the phone's GPU answered.
  await page.getByTestId("phone-view-mirror").click();
  await expect(page.getByTestId("phone-mirror")).toBeVisible();
  await expect.poll(async () => (await view(page)).plan.direct.map((d) => d.id)).not.toContain("d:phone:2");
  await expect(page.getByTestId("phone-readout-video")).toHaveCount(0);
  await expect(page.getByTestId("phone-readout-mirror")).toContainText(/\d Mbit\/s · \d+\.\d MB · \d+ fps/, { timeout: 15_000 });
  await expect(page.getByTestId("phone-readout-mirror")).toContainText(/[1-9]\d* blocking calls a second answered by the phone's GPU/);
  // the wire is zstd, decoded in the worker, and the panel says what it costs
  await expect(page.getByTestId("phone-readout-mirror")).toContainText(/zstd, \d+\.\dx smaller than the commands, decoded in \d+\.\d% of a core/);
  // the mock phone clears to a colour of its frame number: the mirror drew it with WebGL2
  await expect.poll(async () => (await page.evaluate(() => window.__phones!.mirror()))?.pixel?.[2] ?? 0, { timeout: 15_000 }).toBe(200);
  await expect.poll(async () => (await page.evaluate(() => window.__phones!.mirror()))?.posts ?? 0, { timeout: 15_000 }).toBeGreaterThan(10);
  const st = (await page.evaluate(() => window.__phones!.mirror()))!;
  expect(st.posts).toBeGreaterThan(10);
  expect(st.skipped + st.failed).toBe(0);
  expect(st.fps).toBeGreaterThan(15);
  expect(st.decodeMsPerSec).toBeGreaterThan(0);
  // joining the copy restarts the app (until the join snapshot lands), once
  await expect.poll(async () => (await phoneActions()).map((a) => a.action)).toEqual(["restart_app"]);

  // Both: the video back beside the mirror, each with its readout.
  await page.getByTestId("phone-view-both").click();
  await expect.poll(async () => (await view(page)).plan.direct.map((d) => d.id)).toContain("d:phone:2");
  await expect(page.getByTestId("phone-readout-video")).toContainText(/Mbit\/s/);
  await expect(page.getByTestId("phone-readout-mirror")).toContainText(/Mbit\/s/);
  const v = await view(page);
  const video = v.layout!.phones.find((p) => p.id === "phone:2")!.box!;
  expect(v.mirror!.box.x).toBeGreaterThanOrEqual(video.x + video.w);
  expect(v.mirror!.box.w).toBe(video.w);

  // Video, then the mirror again: a fresh replay, so the app is restarted into it again
  await page.getByTestId("phone-view-video").click();
  await expect(page.getByTestId("phone-mirror")).toBeHidden();
  await page.getByTestId("phone-view-mirror").click();
  await expect.poll(async () => (await phoneActions()).map((a) => a.action), { timeout: 15_000 }).toEqual(["restart_app", "restart_app"]);

  await page.getByTestId("phone-give-back").click();
  await expect(page.getByTestId("phone-mirror")).toBeHidden();
});

test("on a host that lists only Reboot phone, the panel offers only that and the mirror joins without restarting the app", async ({ page }) => {
  // an empty list: the coordinator still offers Reboot phone
  await admin("/mock/fault", { phone_offers: { "phone-2": [] } });
  await openPhones(page);
  await page.getByTestId("phone-hit-phone:2").click();
  await page.getByTestId("phone-take").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
  const labels = await page.getByTestId("phone-borrow").getByRole("group", { name: "Actions" }).getByRole("button").allTextContents();
  expect(labels).toEqual(["Reboot phone"]);
  // the coordinator refuses an action the host does not list
  await page.evaluate(() => window.__phones!.client.send("phone_action", { action: "rotate" }));
  await expect(page.getByTestId("phone-notice")).toHaveText("phone-2's host does not support rotate");
  // the mirror still opens and draws, sends no restart, and its readout says what it draws
  await page.getByTestId("phone-view-mirror").click();
  await expect(page.getByTestId("phone-readout-mirror")).toContainText(/\d Mbit\/s · \d+\.\d MB · \d+ fps/, { timeout: 15_000 });
  await expect.poll(async () => (await page.evaluate(() => window.__phones!.mirror()))?.posts ?? 0, { timeout: 15_000 }).toBeGreaterThan(10);
  // past the one-action-a-second spacing, no restart was sent: the refusal of rotate is still the newest notice
  await page.waitForTimeout(1500);
  await expect(page.getByTestId("phone-notice")).toHaveText("phone-2's host does not support rotate");
  expect(await phoneActions()).toEqual([]);
  await expect(page.getByTestId("phone-readout-mirror")).toContainText("Draws only what the app creates from now on, so it can stay blank (Video shows the phone): this phone's host does not support restarting the app");
  await page.getByTestId("phone-give-back").click();
});

/** Take phone `n` over and wait until it is this viewer's. */
async function takeOver(page: Page, n: number): Promise<void> {
  await page.getByTestId(`phone-hit-phone:${n}`).click();
  await page.getByTestId("phone-take").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
}
const tapTarget = async (page: Page, name: "video" | "mirror") => (await view(page)).taps?.targets.find((t) => t.name === name) ?? null;
/** The tap target once its box has stopped changing: the same box on three reads 100 ms apart.
 *  The phone is fitted again whenever the panel beside it, the sheet under it or the window changes
 *  size, and the page maps a click through the box it draws at click time, so a box read before an
 *  earlier step is not where to aim (#2177). */
async function settledTarget(page: Page, name: "video" | "mirror") {
  type Target = NonNullable<Awaited<ReturnType<typeof tapTarget>>>;
  let last: Target | null = null;
  let equal = 0;
  await expect
    .poll(async () => {
      const now = await tapTarget(page, name);
      equal = now !== null && last !== null && JSON.stringify(now.box) === JSON.stringify(last.box) ? equal + 1 : 0;
      last = now;
      return equal;
    }, { intervals: [100] })
    .toBeGreaterThanOrEqual(2);
  return last!;
}
/** Click near the fraction (fx, fy) of the tap target as it is drawn now, on a whole pixel: a mouse
 *  event carries whole CSS pixels, and one pixel of the phone-sized layout's screen (about 150 px
 *  wide) is 0.0066 of its width. Returns the target and the fractions of the pixel clicked, which
 *  is what the phone must be sent (#2177: aiming at 0.75 and expecting 0.75 failed on a layout
 *  whose box put that point 0.9 px from a whole pixel). */
async function clickTarget(page: Page, name: "video" | "mirror", fx: number, fy: number) {
  const t = await settledTarget(page, name);
  const px = Math.round(t.box.x + fx * t.box.w);
  const py = Math.round(t.box.y + fy * t.box.h);
  await page.mouse.click(px, py);
  // a fit during the click would make the fractions below those of another box
  expect((await tapTarget(page, name))?.box, "the phone was fitted again during the click").toEqual(t.box);
  return { ...t, fx: (px - t.box.x) / t.box.w, fy: (py - t.box.y) / t.box.h };
}

// Two layouts: the panel beside the phone, and a phone-sized screen, where the panel is a sheet
// under it and the phone's screen is small.
const SCREENS = [
  { name: "", narrow: false },
  { name: " (phone-sized screen)", narrow: true },
];
/** The test's page, or one in a 390 x 780 viewport of its own context (the test closes it): the phones page, open. */
async function onScreen(narrow: boolean, page: Page, browser: Browser): Promise<Page> {
  if (narrow) return viewer(browser, 390, 780);
  await openPhones(page);
  return page;
}

for (const screen of SCREENS)
  test(`a click on the held phone's screen is a tap there, in the video and in the GPU mirror; a click on the bezel sends nothing${screen.name}`, async ({ page: wide, browser }) => {
  const page = await onScreen(screen.narrow, wide, browser);
  if (screen.narrow) await expect(page.getByTestId("phone-panel")).toHaveCount(0);
  await takeOver(page, 3);
  if (screen.narrow) await expect(page.getByTestId("phone-panel")).toHaveClass(/narrow/);
  const session = (await mockPhones()).tiles[2]!.borrowed!.session;
  await expect(page.getByTestId("phone-tap-video")).toBeVisible();
  expect(await page.getByTestId("phone-tap-video").evaluate((el) => getComputedStyle(el).cursor)).toBe("pointer");
  const t = await clickTarget(page, "video", 0.25, 0.6);
  // the target is the drawn screen, inside the bezel
  const card = (await view(page)).cards.find((c) => c.id === "phone:3")!;
  expect(t.box).toEqual(card.box);
  await expect.poll(async () => (await taps()).length).toBe(1);
  const [first] = await taps();
  expect([first!.phone, first!.session]).toEqual(["phone-3", session]);
  expect(first!.x).toBeCloseTo(t.fx, 3);
  expect(first!.y).toBeCloseTo(t.fy * t.yScale, 3);
  // the bezel: inside the body, outside the screen
  const b = card.bezel!;
  await page.mouse.click(b.x + card.pad.left / 2, b.y + b.h / 2);
  await page.mouse.click(b.x + b.w / 2, b.y + card.pad.top / 2);
  await page.waitForTimeout(400);
  expect(await taps()).toHaveLength(1);
  await expect(page.getByTestId("phone-notice")).toHaveCount(0);
  // where Robot Park draws its Info tab: the right half of the bar along the screen's bottom
  const bar = await clickTarget(page, "video", 0.75, 0.95);
  await expect.poll(async () => (await taps()).length).toBe(2);
  const info = (await taps())[1]!;
  expect(info.x).toBeCloseTo(bar.fx, 3);
  expect(info.y).toBeCloseTo(bar.fy * bar.yScale, 3);
  // the page drops a click sooner than 210 ms after the last tap it sent
  await page.waitForTimeout(300);
  // a smaller window fits the phone again: a click lands on the fraction of the screen as drawn now
  const size = page.viewportSize()!;
  await page.setViewportSize({ width: size.width - 40, height: size.height - 120 });
  await expect.poll(async () => (await tapTarget(page, "video"))?.box).not.toEqual(bar.box);
  const refit = await clickTarget(page, "video", 0.25, 0.9);
  expect(refit.box).not.toEqual(bar.box);
  await expect.poll(async () => (await taps()).length).toBe(3);
  const after = (await taps())[2]!;
  expect(after.x).toBeCloseTo(refit.fx, 3);
  expect(after.y).toBeCloseTo(refit.fy * refit.yScale, 3);
  await page.setViewportSize(size);
  await page.waitForTimeout(300);
  // the GPU mirror beside the video takes taps the same way
  await page.getByTestId("phone-view-both").click();
  await expect(page.getByTestId("phone-tap-mirror")).toBeVisible();
  const m = await clickTarget(page, "mirror", 0.75, 0.1);
  expect(m.box).toEqual((await view(page)).mirror!.box);
  await expect.poll(async () => (await taps()).length).toBe(4);
  const second = (await taps())[3]!;
  expect(second.x).toBeCloseTo(m.fx, 3);
  expect(second.y).toBeCloseTo(m.fy * m.yScale, 3);
  await expect(page.getByTestId("phone-notice")).toHaveCount(0);
  await page.getByTestId("phone-give-back").click();
  await expect(page.getByTestId("phone-tap-video")).toHaveCount(0);
  if (screen.narrow) await page.context().close();
});

for (const screen of SCREENS)
  test(`a click on the screen of an opened phone that is not held sends nothing: the line under it says to take the phone over, and the Take over button takes focus${screen.name}`, async ({ page: wide, browser }) => {
  const page = await onScreen(screen.narrow, wide, browser);
  // in the overview a phone is one button that opens it, and says so
  const hit = page.getByTestId("phone-hit-phone:2");
  await expect(hit).toHaveAttribute("title", "Open Phone 2");
  await expect(hit).toHaveAccessibleName(/^Open Phone 2: /);
  await hit.click();
  const note = page.getByTestId("phone-tap-note");
  await expect(note).toHaveText("Take over this phone to tap its screen.");
  await expect(note).not.toHaveClass(/asked/);
  const take = page.getByTestId("phone-take");
  await expect(take).not.toBeFocused();
  const lock = (await view(page)).taps!.locked!;
  expect(lock.box).toEqual((await view(page)).cards.find((c) => c.id === "phone:2")!.box);
  // where Robot Park draws its Info tab
  await page.mouse.click(lock.box.x + 0.75 * lock.box.w, lock.box.y + 0.95 * lock.box.h);
  await expect(note).toHaveClass(/asked/);
  await expect(take).toBeFocused();
  await expect(take).toHaveAttribute("data-asked", "true");
  await page.waitForTimeout(400);
  expect(await phoneActions()).toEqual([]);
  await expect(page.getByTestId("phone-notice")).toHaveCount(0);
  // the button's outline goes when focus leaves it; the line under the screen stays marked
  await take.blur();
  await expect(take).not.toHaveAttribute("data-asked");
  await expect(note).toHaveClass(/asked/);
  // taken over, the same click is a tap on the phone
  await take.click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
  await expect(page.getByTestId("phone-tap-locked")).toHaveCount(0);
  await expect(page.getByTestId("phone-tap-note")).toHaveCount(0);
  const t = (await tapTarget(page, "video"))!;
  await page.mouse.click(t.box.x + 0.75 * t.box.w, t.box.y + 0.95 * t.box.h);
  await expect.poll(async () => (await taps()).map((a) => a.phone)).toEqual(["phone-2"]);
  await page.getByTestId("phone-give-back").click();
  await expect(page.getByTestId("phone-borrow")).not.toHaveAttribute("data-kind", "yours");
  if (screen.narrow) await page.context().close();
});

test("on a host that does not list tap the screen takes no taps: a click sends nothing and shows no refusal", async ({ page }) => {
  await admin("/mock/fault", { phone_offers: { "phone-2": ["switch_screen", "rotate", "dance", "restart_app", "reboot_phone"] } });
  await openPhones(page);
  await takeOver(page, 2);
  await expect(page.getByTestId("phone-tap-video")).toHaveCount(0);
  await expect(page.getByTestId("phone-tap-note")).toHaveCount(0);
  const box = (await view(page)).cards.find((c) => c.id === "phone:2")!.box!;
  await page.mouse.click(box.x + box.w / 2, box.y + box.h / 2);
  await page.waitForTimeout(400);
  expect(await phoneActions()).toEqual([]);
  await expect(page.getByTestId("phone-notice")).toHaveCount(0);
  const labels = await page.getByTestId("phone-borrow").getByRole("group", { name: "Actions" }).getByRole("button").allTextContents();
  expect(labels).toEqual(["Switch screen", "Rotate", "Dance", "Restart app", "Reboot phone"]);
  await page.getByTestId("phone-give-back").click();
});

test("with the browser in front the screen takes no taps, and a line under it says taps reach the phone only in Robot Park", async ({ page }) => {
  await openPhones(page);
  await takeOver(page, 4);
  await expect(page.getByTestId("phone-tap-video")).toBeVisible();
  await page.getByTestId("phone-action-open_browser").click();
  await expect(page.getByTestId("phone-tap-note")).toHaveText("Taps reach the phone only in Robot Park.");
  await expect(page.getByTestId("phone-tap-video")).toHaveCount(0);
  const note = (await page.getByTestId("phone-tap-note").boundingBox())!;
  const box = (await view(page)).cards.find((c) => c.id === "phone:4")!;
  expect(note.y).toBeGreaterThanOrEqual(box.bezel!.y + box.bezel!.h);
  await page.mouse.click(box.box!.x + box.box!.w / 2, box.box!.y + box.box!.h / 2);
  await page.waitForTimeout(400);
  expect((await phoneActions()).map((a) => a.action)).toEqual(["open_browser"]);
  await expect(page.getByTestId("phone-notice")).toHaveCount(0);
  // Robot Park back in front: the screen takes taps again
  await page.waitForTimeout(1100);
  await page.getByTestId("phone-action-open_app").click();
  await expect(page.getByTestId("phone-tap-note")).toHaveCount(0);
  await expect(page.getByTestId("phone-tap-video")).toBeVisible();
  const t = (await tapTarget(page, "video"))!;
  await page.mouse.click(t.box.x + t.box.w / 2, t.box.y + t.box.h / 2);
  await expect.poll(async () => (await phoneActions()).map((a) => a.action)).toEqual(["open_browser", "open_app", "tap"]);
  await page.getByTestId("phone-give-back").click();
});

test("a mirror whose phone's copy overflowed says so and joins again", async ({ page }) => {
  await openPhones(page);
  await page.getByTestId("phone-hit-phone:2").click();
  await page.getByTestId("phone-take").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
  // the next mirror stream's tap overflows after ten frames (mock/mirror.ts)
  await admin("/mock/fault", { mirror_overflow: true });
  await page.getByTestId("phone-view-mirror").click();
  await expect(page.getByTestId("phone-readout-mirror")).toContainText("overflowed: join again", { timeout: 15_000 });
  // the page joins again (one rejoin every 10 s at most), restarts the app into the new copy, and draws
  await expect.poll(async () => (await phoneActions()).map((a) => a.action), { timeout: 20_000 }).toEqual(["restart_app", "restart_app"]);
  await expect(page.getByTestId("phone-readout-mirror")).toContainText(/\d Mbit\/s · \d+\.\d MB · \d+ fps/, { timeout: 15_000 });
  await expect.poll(async () => (await page.evaluate(() => window.__phones!.mirror()))?.posts ?? 0, { timeout: 15_000 }).toBeGreaterThan(10);
  await page.getByTestId("phone-give-back").click();
});

test("Reboot phone restores the phone: the panel says Restoring, the stream returns, and the restore time updates", async ({ page }) => {
  await openPhones(page);
  await page.getByTestId("phone-hit-phone:1").click();
  await page.getByTestId("phone-take").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
  const before = await page.getByTestId("phone-restore-total").textContent();
  expect(before).toMatch(/^\d+\.\d s$/);
  await page.getByTestId("phone-action-reboot_phone").click();
  await expect(page.getByTestId("phone-state")).toHaveText("Restoring");
  await expect(page.getByTestId("phone-action-rotate")).toBeDisabled();
  await expect(page.getByTestId("phone-state")).toHaveText(/^Phone restored in \d+\.\d s$/, { timeout: 15_000 });
  const after = await page.getByTestId("phone-restore-total").textContent();
  expect(after).not.toBe(before);
  // The mock restores in about 2 s.
  expect(Number(after!.replace(" s", ""))).toBeGreaterThan(1.5);
  expect(Number(after!.replace(" s", ""))).toBeLessThan(6);
  await expect(page.getByTestId("phone-action-rotate")).toBeEnabled();
  expect((await mockPhones()).tiles[0]!.last_relaunch.by).toMatch(/^reboot:phone-claim-\d+$/);
  // Its stream is back and drawing.
  await expect.poll(async () => page.evaluate(() => window.__phones!.client.bench?.tilesSynced ?? 0), { timeout: 15_000 }).toBe(1);
  await page.getByTestId("phone-give-back").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "free");
  await expect.poll(async () => (await mockPhones()).tiles[0]!.last_relaunch.by).toMatch(/^return:phone-claim-\d+$/);
});

test("a phone lent to another viewer shows no actions; giving it back returns it", async ({ page, browser }) => {
  await openPhones(page);
  const other = await viewer(browser);
  await page.getByTestId("phone-hit-phone:4").click();
  await page.getByTestId("phone-take").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
  await other.getByTestId("phone-hit-phone:4").click();
  await expect(other.getByTestId("phone-lent")).toHaveText(/^Borrowed by another viewer until \d\d:\d\d:\d\d UTC$/);
  await expect(other.getByTestId("phone-take")).toHaveCount(0);
  await expect(other.getByRole("group", { name: "Actions" })).toHaveCount(0);
  await page.getByTestId("phone-give-back").click();
  await expect(other.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "free", { timeout: 10_000 });
  await other.context().close();
});

test("a second borrow by the same viewer is refused with the coordinator's reason", async ({ page }) => {
  await openPhones(page);
  await page.getByTestId("phone-hit-phone:1").click();
  await page.getByTestId("phone-take").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
  await page.evaluate(() => window.__phones!.client.send("claim_phone", { phone: "phone-2" }));
  await expect(page.getByTestId("phone-notice")).toHaveText("one phone per client at a time");
  await page.getByTestId("phone-give-back").click();
});

test("on a phone screen the phones fit and an opened phone has a bottom sheet under it", async ({ browser }) => {
  const page = await viewer(browser, 390, 780);
  await page.getByTestId("phones-zoom").click();
  await expect(bezels(page)).toHaveCount(PHONES);
  await expect(page.getByTestId("phones")).toHaveAttribute("data-progress", "1.000");
  const v = await view(page);
  for (const p of v.layout!.phones) {
    expect(p.bezel!.x).toBeGreaterThanOrEqual(0);
    expect(p.bezel!.x + p.bezel!.w).toBeLessThanOrEqual(390);
  }
  await page.getByTestId("phone-hit-phone:2").click();
  const panel = page.getByTestId("phone-panel");
  await expect(panel).toHaveClass(/narrow/);
  const sheet = (await panel.boundingBox())!;
  const open = (await view(page)).layout!.phones.find((p) => p.id === "phone:2")!;
  expect(open.label!.y + open.label!.h).toBeLessThanOrEqual(sheet.y + 1);
  expect(sheet.x).toBe(0);
  expect(sheet.width).toBe(390);
  // A refusal while the sheet is open is read above it, not under it.
  await page.getByTestId("phone-take").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
  await page.evaluate(() => window.__phones!.client.send("claim_phone", { phone: "phone-1" }));
  const notice = page.getByTestId("phone-notice");
  await expect(notice).toHaveText("one phone per client at a time");
  const nb = (await notice.boundingBox())!;
  const top = await page.evaluate(([x, y]) => document.elementFromPoint(x!, y!)?.closest("[data-testid]")?.getAttribute("data-testid"), [nb.x + nb.width / 2, nb.y + nb.height / 2]);
  expect(top).toBe("phone-notice");
  await page.getByTestId("phone-give-back").click();
  await page.getByTestId("phone-back").click();
  await expect(panel).toHaveCount(0);
  await page.context().close();
});

// The pictures for the PR: written to FLEET_SCREENSHOT_DIR when set, else to the test's output folder.
test("pictures: seamless, zoomed out, and a phone taken over", async ({ page }) => {
  const shot = async (name: string) => {
    const dir = process.env.FLEET_SCREENSHOT_DIR ?? test.info().outputPath();
    await page.screenshot({ path: `${dir}/${name}.jpg`, type: "jpeg", quality: 86 });
  };
  await openPhones(page);
  await page.mouse.move(2, 2);
  await shot("phones-seamless");
  await page.getByTestId("phones-zoom").click();
  await expect(page.getByTestId("phones")).toHaveAttribute("data-progress", "1.000");
  await page.waitForTimeout(600);
  await shot("phones-zoomed-out");
  await page.getByTestId("phone-hit-phone:2").click();
  await page.getByTestId("phone-take").click();
  await expect(page.getByTestId("phone-borrow")).toHaveAttribute("data-kind", "yours");
  await page.getByTestId("phone-action-dance").click();
  await page.waitForTimeout(800);
  await shot("phones-taken-over");
  await page.getByTestId("phone-give-back").click();
});

test("phones: the line under the title and the What is this? control", async ({ page }) => {
  await openPhones(page);
  await expectLanding(page, { stage: "phones-stage", phone: false });
  await page.setViewportSize({ width: 360, height: 800 });
  await expectLanding(page, { stage: "phones-stage", phone: true });
});

test("phones: Escape closes the About panel and releases nothing under it", async ({ page }, info) => {
  // On a phone the line and its control step aside while something is held (the held view takes the room), so there is no panel to close then.
  test.skip(info.project.name === "phone", "the control is hidden while something is held on a phone");
  const sent: string[] = [];
  page.on("websocket", (ws) => ws.on("framesent", (e) => sent.push(String(e.payload))));
  await openPhones(page);
  await page.getByTestId("phone-hit-phone:2").click();
  await expect(page.getByTestId("phone-panel")).toBeVisible();
  await page.getByTestId("landing-button").focus();
  await page.keyboard.press("Enter");
  await expect(page.getByTestId("landing-panel")).toBeVisible();
  const before = sent.length;
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("landing-panel")).toHaveCount(0);
  await expect(page.getByTestId("phone-panel"), "the layer under it stays").toBeVisible();
  await page.waitForTimeout(500);
  expect(sent.slice(before).filter((t) => /release_|"close"/.test(t)), "no release or close intent was sent").toEqual([]);
});

test("phones: at 360 by 640 with the line at four lines, the page's main control is on screen", async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 640 });
  await openPhones(page);
  const b = (await page.getByTestId("phones-zoom").boundingBox())!;
  expect(b.y + b.height).toBeLessThanOrEqual(640);
  expect(b.x + b.width).toBeLessThanOrEqual(360);
});


test("a page with no live video says why over the dark phones, clear of the mode tabs", async ({ browser }) => {
  // 2026-12-16 on staging: a page whose network already held two direct streams showed the
  // phones' stage black (there is no broadcast of the phones), and on a phone the banner covered the mode tabs.
  await admin("/mock/broadcast", { url: "https://example.invalid/broadcast.m3u8", late: true });
  try {
    for (const [width, height] of [[1024, 640], [390, 664]] as const) {
      const page = await (await browser.newContext({ viewport: { width, height } })).newPage();
      await page.goto("/?mode=phones&debug=1");
      await expect(page.getByTestId("no-video")).toHaveText("All 500 places for live video are taken. It starts here by itself as soon as there is room.");
      const bar = (await page.locator(".top-bar").boundingBox())!;
      const card = (await page.getByTestId("no-video").boundingBox())!;
      expect(card.y, `${width}x${height}: the card starts under the top bar`).toBeGreaterThanOrEqual(bar.y + bar.height - 0.5);
      expect(card.x).toBeGreaterThanOrEqual(0);
      expect(card.x + card.width).toBeLessThanOrEqual(width);
      await page.context().close();
    }
  } finally {
    await admin("/mock/broadcast", { url: null });
  }
});
