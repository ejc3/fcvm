// Pages mode (`?mode=pages`) against the mock renders host (playwright.pages.config.ts), on a
// desktop screen and a Pixel 7: images on both halves, counts that rise, the overlay and the
// transforms through the coordinator's intents, a host that cannot be reached, a failing and a
// slow image, the recorded table, the mode's words, and a 360 px screen.

import { expect, test, type Page } from "@playwright/test";
import { NO_VIDEO_TILE } from "../core/novideo.ts";
import { referenceRows } from "../core/pages.ts";
import { isPageText, UNREACHABLE, WAITING } from "../core/pages-text.ts";
import { RENDERS_REFERENCE } from "../core/renders-reference.gen.ts";
import { admin, mockState } from "./helpers.ts";

type MockRenders = { pages: { id: string; url: string }[]; overlay?: { text?: string; transform?: string; chromium_only: boolean } };
const mockRenders = async () => ((await mockState()).state as unknown as { renders?: MockRenders }).renders;

async function openPages(page: Page): Promise<void> {
  await page.goto("/?mode=pages&debug=1");
  await page.waitForFunction(() => window.__pages !== undefined);
}

const tile = (page: Page, side: string, id: string) => page.locator(`[data-testid="pg-tile"][data-side="${side}"][data-page="${id}"]`);

test.describe.configure({ mode: "serial" });

test.beforeEach(async () => {
  await admin("/mock/renders", { reset: true });
});

test("one tile per page per side, each with its latest image, from the roster the host reports", async ({ page }) => {
  const r = (await mockRenders())!;
  await openPages(page);
  await expect(page.getByTestId("pg-tile")).toHaveCount(2 * r.pages.length);
  for (const side of ["fcvm", "kitesurf"]) {
    await expect(page.locator(`[data-testid="pg-tile"][data-side="${side}"] [data-testid="pg-img"]`).first()).toBeVisible({ timeout: 20_000 });
  }
  // every tile, image or not, shows something: an image or a state in words
  await expect
    .poll(async () => page.locator('[data-testid="pg-tile"]').evaluateAll((ts) => ts.filter((t) => !t.querySelector('[data-testid="pg-img"]') && !t.querySelector('[data-testid="pg-status"]')).length))
    .toBe(0);
  // each name links to its live site
  const first = r.pages[0]!;
  await expect(tile(page, "fcvm", first.id).locator("a.pg-name")).toHaveAttribute("href", first.url);
  await expect(tile(page, "fcvm", first.id).locator("a.pg-name")).toHaveAttribute("aria-label", `${first.id}: open the live site`);
});

test("a tile's count rises, from the host's figures", async ({ page }) => {
  const r = (await mockRenders())!;
  await openPages(page);
  const count = tile(page, "fcvm", r.pages[0]!.id).getByTestId("pg-count");
  await expect(count).toHaveText(/^VM \d/, { timeout: 15_000 });
  const n = (s: string) => Number(s.replace(/[^\d]/g, ""));
  const before = n(await count.innerText());
  await expect.poll(async () => n(await count.innerText()), { timeout: 15_000 }).toBeGreaterThan(before);
  await expect(tile(page, "kitesurf", r.pages[0]!.id).getByTestId("pg-count")).toHaveText(/^render \d/);
});

test("a press on a tile zooms in on its VM: the picture at full size, following the tile; Escape gives the focus back", async ({ page }) => {
  const r = (await mockRenders())!;
  await openPages(page);
  const t = tile(page, "fcvm", r.pages[0]!.id);
  await expect(t.getByTestId("pg-img")).toBeVisible({ timeout: 20_000 });
  await expect(t.getByTestId("pg-ms")).toHaveText(/^[\d,]+ ms$/);
  const small = (await t.getByTestId("pg-img").boundingBox())!;
  await t.getByTestId("pg-open").click();
  const zoom = page.getByTestId("pg-zoom");
  const img = zoom.getByTestId("pg-zoom-img");
  await expect(img).toBeVisible();
  const [large, screen] = [(await img.boundingBox())!, page.viewportSize()!];
  expect(large.width).toBeGreaterThan(small.width * 1.8);
  expect(large.x).toBeGreaterThanOrEqual(0);
  expect(large.x + large.width).toBeLessThanOrEqual(screen.width);
  expect(large.y + large.height).toBeLessThanOrEqual(screen.height);
  await expect(zoom.getByTestId("pg-zoom-rows")).toContainText("VM");
  await expect(zoom.getByTestId("pg-zoom-rows")).toContainText("Same page on Kitesurf");
  for (const s of await zoom.locator("[data-pt]").allInnerTexts()) expect(isPageText(s), s).toBe(true);
  // the pages change while it is open: the picture of a VM that drew the new page replaces it
  const first = await img.getAttribute("src");
  await page.evaluate(() => void window.__pages!.client.act("renders_overlay", { text: "zoomed" }));
  await expect.poll(async () => img.getAttribute("src"), { timeout: 20_000 }).not.toBe(first);
  await page.keyboard.press("Escape");
  await expect(zoom).toHaveCount(0);
  await expect(t.getByTestId("pg-open")).toBeFocused();
  // the ground around the panel closes it too, and a name still opens the live site, not the zoom
  await tile(page, "kitesurf", r.pages[0]!.id).getByTestId("pg-open").click();
  await expect(zoom.getByTestId("pg-zoom-rows")).toContainText("Render");
  await page.mouse.click(4, 4);
  await expect(zoom).toHaveCount(0);
  if (process.env.FLEET_SCREENSHOT_DIR) {
    await t.getByTestId("pg-open").click();
    await expect(img).toBeVisible();
    await page.screenshot({ path: `${process.env.FLEET_SCREENSHOT_DIR}/zoom-${screen.width}.png` });
    await page.keyboard.press("Escape");
    await page.screenshot({ path: `${process.env.FLEET_SCREENSHOT_DIR}/pages-${screen.width}.png` });
  }
});

test("the zoom closes on a press beside its panel, not on a drag that begins inside it", async ({ page }) => {
  const r = (await mockRenders())!;
  await openPages(page);
  const t = tile(page, "fcvm", r.pages[0]!.id);
  await expect(t.getByTestId("pg-img")).toBeVisible({ timeout: 20_000 });
  await t.getByTestId("pg-open").click();
  const zoom = page.getByTestId("pg-zoom");
  const note = (await zoom.locator(".pg-zoom-note").boundingBox())!;
  await page.mouse.move(note.x + 20, note.y + note.height / 2);
  await page.mouse.down();
  await page.mouse.move(3, 3);
  await page.mouse.up();
  await expect(zoom).toBeVisible();
  await page.mouse.click(3, 3);
  await expect(zoom).toHaveCount(0);
});

test("on a phone held sideways the zoomed picture is beside its figures, larger than the tile, and all of it is on the screen", async ({ page }) => {
  for (const [width, height] of [[844, 390], [568, 320]] as const) {
    await page.setViewportSize({ width, height });
    const r = (await mockRenders())!;
    await openPages(page);
    const t = tile(page, "fcvm", r.pages[0]!.id);
    await expect(t.getByTestId("pg-img")).toBeVisible({ timeout: 20_000 });
    const small = (await t.getByTestId("pg-img").boundingBox())!;
    await t.getByTestId("pg-open").click();
    const zoom = page.getByTestId("pg-zoom");
    await expect(zoom.getByTestId("pg-zoom-img")).toBeVisible();
    const [img, rows] = [(await zoom.getByTestId("pg-zoom-img").boundingBox())!, (await zoom.getByTestId("pg-zoom-rows").boundingBox())!];
    expect(img.width).toBeGreaterThan(small.width * 1.2);
    expect(rows.x).toBeGreaterThan(img.x + img.width);
    expect(rows.x + rows.width).toBeLessThanOrEqual(width - 8);
    if (width === 844) expect(await zoom.evaluate((el) => el.scrollHeight - el.clientHeight)).toBeLessThanOrEqual(0);
    if (process.env.FLEET_SCREENSHOT_DIR) await page.screenshot({ path: `${process.env.FLEET_SCREENSHOT_DIR}/zoom-sideways-${width}.png` });
    await page.keyboard.press("Escape");
  }
});

test("the overlay: set a text, see the receipt in the band and in the images, then clear it", async ({ page }) => {
  const r = (await mockRenders())!;
  await openPages(page);
  const img = tile(page, "fcvm", r.pages[0]!.id).getByTestId("pg-img");
  await expect(img).toBeVisible({ timeout: 20_000 });
  const before = await img.getAttribute("src");
  await page.getByTestId("pg-text").fill("hello pages");
  await page.getByTestId("pg-add").click();
  await expect(page.getByTestId("pg-band")).toHaveText(/^On every page: "hello pages" · \d+ s left$/);
  expect((await mockRenders())!.overlay?.text).toBe("hello pages");
  // the controls wait out this viewer's interval, and say so
  await expect(page.getByTestId("pg-note")).toHaveText(/^One change per visitor every 2 s\. You can change the pages again in [12] s\.$/);
  await expect(page.getByTestId("pg-transform-mirror")).toBeDisabled();
  // the pages are rendered with the text: the image changes
  await expect.poll(async () => img.getAttribute("src"), { timeout: 20_000 }).not.toBe(before);
  // another change locks the controls again; Clear works while the countdown shows
  await expect(page.getByTestId("pg-transform-mirror")).toBeEnabled({ timeout: 5000 });
  await page.getByTestId("pg-transform-mirror").click();
  await expect(page.getByTestId("pg-note")).toBeVisible();
  await page.getByTestId("pg-clear").click();
  await expect(page.getByTestId("pg-band")).toHaveCount(0);
  expect((await mockRenders())!.overlay).toBeUndefined();
  expect(await page.evaluate(() => window.__pages!.client.getState().pending.length)).toBe(0);
});

test("a transform from each group; a Chromium-only one leaves Kitesurf's half uncompared", async ({ page }) => {
  await openPages(page);
  await expect(page.getByTestId("pg-sooner")).toBeVisible({ timeout: 20_000 });
  await page.getByTestId("pg-transform-mirror").click();
  await expect(page.getByTestId("pg-band")).toHaveText(/^On every page: Mirror · \d+ s left$/);
  await expect(page.getByTestId("pg-transform-mirror")).toHaveAttribute("aria-pressed", "true");
  await expect(page.getByTestId("pg-not-applied")).toHaveCount(0);
  await expect(page.getByTestId("pg-transform-tilt")).toBeEnabled({ timeout: 5000 });
  await page.getByTestId("pg-transform-tilt").click();
  await expect(page.getByTestId("pg-band")).toHaveText(/^On every page: Tilt · \d+ s left$/);
  await expect(page.getByTestId("pg-not-applied")).toHaveText("Tilt: not applied here.");
  await expect(page.getByTestId("pg-half-kitesurf").getByTestId("pg-not-applied")).toBeVisible();
  await expect(page.getByTestId("pg-sooner")).toHaveCount(0);
  await expect(page.getByTestId("pg-rate")).toHaveCount(0);
  await expect(page.locator(".pg-time.filled")).toHaveCount(0);
  expect((await mockRenders())!.overlay).toMatchObject({ transform: "tilt", chromium_only: true });
});

test("a refused change says why", async ({ page }) => {
  await openPages(page);
  await expect(page.getByTestId("pg-controls")).toBeVisible();
  // two changes inside this viewer's interval: the second is refused by the coordinator
  await page.evaluate(() => {
    window.__pages!.client.act("renders_transform", { name: "flip" });
    window.__pages!.client.act("renders_transform", { name: "skew" });
  });
  // the countdown says it, and no second line beside it
  await expect(page.getByTestId("pg-note")).toHaveText(/^One change per visitor every 2 s\. You can change the pages again in [12] s\.$/);
  await expect(page.getByTestId("pg-refused")).toHaveCount(0);
});

test("a host that cannot be reached: every tile and the centre say so, with the last numbers", async ({ page }) => {
  await openPages(page);
  await expect(page.locator('[data-testid="pg-tile"] [data-testid="pg-img"]').first()).toBeVisible({ timeout: 20_000 });
  await admin("/mock/renders", { down: true });
  const tiles = page.getByTestId("pg-tile");
  const total = 2 * (await mockRenders())!.pages.length;
  await expect(tiles).toHaveCount(total);
  await expect(page.locator(`[data-testid="pg-tile"][data-status="${UNREACHABLE}"]`)).toHaveCount(total, { timeout: 20_000 });
  await expect(page.getByTestId("pg-centre-status")).toContainText(UNREACHABLE);
  // the last report's numbers stay, with the images last seen dimmed under the words
  await expect(tiles.first().getByTestId("pg-count")).toHaveText(/\d/);
  await admin("/mock/renders", { down: false });
  await expect(page.locator(`[data-testid="pg-tile"][data-status="${UNREACHABLE}"]`)).toHaveCount(0, { timeout: 30_000 });
});

test("a draining host (state.renders.draining): every tile says so while its socket is still trying, before any name has failed", async ({ page }) => {
  // the host holds every handshake unanswered: the first name's attempt lasts its 5 s deadline
  const r = (await mockRenders())!;
  await admin("/mock/renders", { draining: true, hang: true });
  await openPages(page);
  // every tile is there before any is counted
  await expect(page.getByTestId("pg-tile")).toHaveCount(2 * r.pages.length);
  await expect(page.locator(`[data-testid="pg-tile"][data-status="${UNREACHABLE}"]`)).toHaveCount(2 * r.pages.length, { timeout: 3000 });
  expect(await page.evaluate(() => window.__pages!.frames.getState().link)).toMatchObject({ phase: "connecting", round: 0, family: "v6" });
  await admin("/mock/renders", { reset: true });
});

test("a host that refuses this viewer's admission reads as unreachable, and shows no picture", async ({ page }) => {
  const r = (await mockRenders())!;
  await admin("/mock/renders", { refuse_admission: true });
  await openPages(page);
  await expect(page.locator(`[data-testid="pg-tile"][data-status="${UNREACHABLE}"]`)).toHaveCount(2 * r.pages.length, { timeout: 30_000 });
  await expect(page.getByTestId("pg-img")).toHaveCount(0);
  await admin("/mock/renders", { refuse_admission: false });
  await expect(page.getByTestId("pg-img").first()).toBeVisible({ timeout: 30_000 });
});

test("a full house: the page says why it is dark and opens no socket, then one press moves the seat from this browser's other tab", async ({ browser }) => {
  await admin("/mock/seats", { seats: 1 });
  const mine = await browser.newContext();
  const stranger = await browser.newContext();
  const images = (p: Page) => p.getByTestId("pg-img").count();
  const saying = (p: Page, words: string) => p.locator(`[data-testid="pg-tile"][data-status="${words}"]`).count();
  try {
    const total = 2 * (await mockRenders())!.pages.length;
    const first = await mine.newPage();
    await openPages(first);
    await expect.poll(() => images(first), { timeout: 20_000 }).toBeGreaterThan(0);

    const late = await stranger.newPage();
    await openPages(late);
    await expect(late.getByTestId("no-video")).toHaveText("1 pages on your network are showing live video, the most one network may have. It starts here by itself as soon as there is room.");
    await expect(late.getByTestId("watch-here")).toHaveCount(0);
    await expect.poll(() => saying(late, NO_VIDEO_TILE)).toBe(total);
    expect(await late.evaluate(() => window.__pages!.frames.opens)).toEqual([]);

    const second = await mine.newPage();
    await openPages(second);
    await second.getByRole("button", { name: "Watch here instead" }).click();
    await expect.poll(() => images(second), { timeout: 20_000 }).toBeGreaterThan(0);
    await expect(second.getByTestId("no-video")).toHaveCount(0);
    // The tab it moved from keeps its last images under the words, and tries nothing.
    await expect(first.getByTestId("no-video")).toContainText("You moved the live video to another tab.");
    await expect.poll(() => saying(first, NO_VIDEO_TILE)).toBe(total);
    expect(await saying(first, UNREACHABLE)).toBe(0);
    expect(await first.evaluate(() => window.__pages!.frames.getState().link.phase)).toBe("none");
  } finally {
    await mine.close();
    await stranger.close();
    await admin("/mock/seats", { seats: null });
  }
});

test("with no IPv6 the IPv4 name is used", async ({ page }) => {
  await admin("/mock/renders", { ipv6_down: true });
  await openPages(page);
  await expect(page.locator('[data-testid="pg-tile"] [data-testid="pg-img"]').first()).toBeVisible({ timeout: 20_000 });
  const opens = await page.evaluate(() => window.__pages!.frames.opens);
  expect(opens[0]!.family).toBe("v6");
  expect(opens.at(-1)!.family).toBe("v4");
});

test("an image that does not load says so; a slow one waits with the clock", async ({ page }) => {
  const r = (await mockRenders())!;
  const id = r.pages[1]!.id;
  await admin("/mock/renders", { shots_fail: `fcvm/${id}`, shots_slow_ms: 2500 });
  await openPages(page);
  const other = tile(page, "kitesurf", id);
  await expect(other).toHaveAttribute("data-status", WAITING, { timeout: 10_000 });
  await expect(other.locator(".pg-status .clock")).toHaveText(/^\d+:\d\d$/);
  await expect(tile(page, "fcvm", id)).toHaveAttribute("data-status", UNREACHABLE, { timeout: 20_000 });
  await expect(other.getByTestId("pg-img")).toBeVisible({ timeout: 20_000 });
  await admin("/mock/renders", { shots_ok: `fcvm/${id}`, shots_slow_ms: 0 });
  await expect(tile(page, "fcvm", id).getByTestId("pg-img")).toBeVisible({ timeout: 20_000 });
  await expect(tile(page, "fcvm", id)).toHaveAttribute("data-status", "");
});

test("a render out for two seconds says so, over the image it has and over a tile with none", async ({ page }) => {
  const r = (await mockRenders())!;
  const id = r.pages[0]!.id;
  const slow = tile(page, "fcvm", id);
  await openPages(page);
  await expect(slow.getByTestId("pg-img")).toBeVisible({ timeout: 20_000 });
  await admin("/mock/renders", { slow: `fcvm/${id}` });
  await expect(slow.getByTestId("pg-rendering")).toHaveText(/^rendering \d+ s$/, { timeout: 20_000 });
  await expect(slow).toHaveAttribute("data-status", "");
  // a page opened now is told too, and its image is slow to come
  await admin("/mock/renders", { shots_slow_ms: 20_000 });
  await openPages(page);
  await expect(slow).toHaveAttribute("data-status", /^rendering \d+ s$/, { timeout: 20_000 });
  await expect(slow.locator(".pg-status .clock")).toHaveCount(0);
  await admin("/mock/renders", { reset: true });
  await expect(slow).toHaveAttribute("data-status", "", { timeout: 20_000 });
  await expect(slow.getByTestId("pg-rendering")).toHaveCount(0);
});

test("the strip's tall start is as wide as the restore", async ({ page }) => {
  const r = (await mockRenders())!;
  await openPages(page);
  // the mock's restore: 90 ms of the strip's 10 s, on a strip 100 wide
  const widths = () => tile(page, "fcvm", r.pages[0]!.id).locator(".pg-strip .peg").evaluateAll((xs) => xs.map((x) => Number(x.getAttribute("width")).toFixed(2)));
  await expect.poll(widths, { timeout: 20_000 }).toContain("0.90");
});

test("the recorded table: RENDERS_REFERENCE's held regime, and the one line under it", async ({ page }) => {
  await openPages(page);
  const ref = page.getByTestId("pg-reference");
  await expect(ref.locator("h2")).toHaveText("Recorded runs");
  await expect(page.getByTestId("pg-not-live")).toHaveText("Not live. From the benchmark report.");
  await expect(page.getByTestId("pg-not-live").locator("a")).toHaveAttribute("href", "https://ejc3.github.io/fcvm/shared-nothing-renders.html");
  await expect(ref.locator("caption .cap")).toHaveText("This setup, on the replay");
  await expect(page.getByTestId("pg-table-sub")).toHaveText(`${RENDERS_REFERENCE.campaign}, ${RENDERS_REFERENCE.date}, ${RENDERS_REFERENCE.instanceType}, kernel ${RENDERS_REFERENCE.kernel}; both sides running at their limit.`);
  const rows = await page.getByTestId("pg-table-row").evaluateAll((trs) => trs.map((tr) => [...tr.children].map((c) => c.textContent)));
  expect(rows).toEqual(referenceRows()!.map((r) => [r.label, ...r.values]));
  await expect(ref.locator(".pg-hosted")).toHaveText("Cloudflare's hosted Browser Run on the live sites: see the benchmark report.");
  await expect(ref.locator(".pg-hosted a")).toHaveText("benchmark report");
  await expect(ref.locator(".pg-build")).toHaveText("fcvm runs our Chromium build.");
  await expect(ref.locator(".pg-build a")).toHaveAttribute("href", "https://github.com/ejc3/fcvm/tree/main/bench/chromium-min");
});

for (const side of ["fcvm", "kitesurf"] as const)
  test(`every word on the page is one of the mode's, ${side}'s Setup open`, async ({ page }) => {
    await openPages(page);
    await expect(page.locator('[data-testid="pg-tile"] [data-testid="pg-img"]').first()).toBeVisible({ timeout: 20_000 });
    await page.getByTestId(`pg-setup-${side}`).click();
    await expect(page.getByTestId(`pg-setup-list-${side}`)).toBeVisible();
    await expect(page.getByTestId("pg-fast")).toHaveCount(side === "fcvm" ? 1 : 0);
    await page.getByTestId("pg-what").click();
    await expect(page.getByTestId("pg-what-is")).toBeVisible();
    const found = await page.evaluate(() => {
      const root = document.querySelector('[data-testid="pages"]')!;
      const pt = [...root.querySelectorAll("[data-pt]")].map((e) => (e.textContent ?? "").trim());
      // text that sits in no marked element: there must be none
      const stray: string[] = [];
      const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      for (let n = walker.nextNode(); n; n = walker.nextNode()) {
        const t = (n.textContent ?? "").trim();
        if (t === "") continue;
        if (!n.parentElement!.closest("[data-pt], [data-data], [data-shared]")) stray.push(t);
      }
      const attrs = [...root.querySelectorAll("[aria-label], [placeholder]")].filter((e) => !e.closest("[data-shared]")).flatMap((e) => [e.getAttribute("aria-label"), e.getAttribute("placeholder")]).filter((x): x is string => x !== null);
      return { pt, stray, attrs };
    });
    expect(found.pt.length).toBeGreaterThan(50);
    expect(found.stray).toEqual([]);
    expect([...found.pt, ...found.attrs].filter((s) => !isPageText(s))).toEqual([]);
  });

test("a phone asks the host for less", async ({ page }, info) => {
  await openPages(page);
  await expect(page.locator('[data-testid="pg-tile"] [data-testid="pg-img"]').first()).toBeVisible({ timeout: 20_000 });
  const r = await fetch(`http://localhost:${process.env.FLEET_E2E_COORD_PORT}/mock/renders`, { method: "POST", body: "{}" });
  const { wants } = (await r.json()) as { wants: number[] };
  expect(wants).toEqual([info.project.name === "phone" ? 2000 : 500]);
});

test("at 360 px wide: no sideways scroll, the short landing line, both tiles of a page side by side", async ({ browser }) => {
  const ctx = await browser.newContext({ viewport: { width: 360, height: 780 }, deviceScaleFactor: 2, isMobile: true, hasTouch: true });
  const page = await ctx.newPage();
  await openPages(page);
  await expect(page.locator('[data-testid="pg-tile"] [data-testid="pg-img"]').first()).toBeVisible({ timeout: 20_000 });
  const widths = await page.evaluate(() => {
    const p = document.querySelector(".pages-page")!;
    return { scroll: p.scrollWidth, client: p.clientWidth, doc: document.documentElement.scrollWidth, win: window.innerWidth };
  });
  expect(widths.scroll).toBeLessThanOrEqual(widths.client);
  expect(widths.doc).toBeLessThanOrEqual(widths.win);
  await expect(page.locator(".pages-landing .narrow")).toBeVisible();
  await expect(page.locator(".pages-landing .wide")).toBeHidden();
  const r = (await mockRenders())!;
  const a = await tile(page, "fcvm", r.pages[0]!.id).boundingBox();
  const b = await tile(page, "kitesurf", r.pages[0]!.id).boundingBox();
  expect(Math.abs(a!.y - b!.y)).toBeLessThan(2);
  expect(a!.x).toBeLessThan(b!.x);
  expect(b!.x + b!.width).toBeLessThanOrEqual(360);
  await ctx.close();
});
