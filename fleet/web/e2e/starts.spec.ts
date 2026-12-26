import { expect, test, type Locator, type Page } from "@playwright/test";
import { mkdirSync, readFileSync } from "node:fs";

test("starts mode renders 1,000/s verified split-flap stream across Ping, Remember, and Show", async ({ page }) => {
  const errors: string[] = [];
  page.on("pageerror", (e) => errors.push(`pageerror: ${e.message}`));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(`console.error: ${msg.text()}`);
  });

  const shots = process.env.FLEET_STARTS_SHOTS;
  if (shots) mkdirSync(shots, { recursive: true });

  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto("/?mode=starts&debug=1");
  await expect(page.getByTestId("starts-page")).toBeVisible();
  await expect(page.getByTestId("starts-board")).toBeVisible();
  await expect(page.getByTestId("starts-provenance")).toContainText("Simulated feed");

  // The board's default, for a viewer who arrives alone: Show, on the Christmas scene.
  await expect(page.getByTestId("starts-mode-show")).toHaveAttribute("aria-pressed", "true");
  await expect(page.getByTestId("starts-scene-christmas")).toHaveAttribute("aria-pressed", "true");
  // The rate below is Ping's: every flap a start.
  await page.getByTestId("starts-mode-ping").click();

  // Wait for binary stream + playout delay + 1 Hz FNV-64 summary to verify live 1,000/s stream.
  await expect
    .poll(
      async () =>
        page.evaluate(() => {
          const h = window.__starts?.hud();
          return h ? { total: h.totalVerified, rate: h.verifiedPerSec, matched: h.digestsMatched, mismatch: h.digestsMismatched } : null;
        }),
      { timeout: 15_000 },
    )
    .toMatchObject({ mismatch: 0 });

  await expect
    .poll(
      async () =>
        page.evaluate(() => {
          const h = window.__starts?.hud();
          return h ? h.totalVerified >= 400 && h.verifiedPerSec >= 500 && h.digestsMatched >= 1 : false;
        }),
      { timeout: 15_000 },
    )
    .toBe(true);

  // Full board must fit completely above the fold on 1440x900.
  const boxBefore = await page.getByTestId("starts-board").boundingBox();
  expect(boxBefore).not.toBeNull();
  expect(boxBefore!.y + boxBefore!.height).toBeLessThanOrEqual(860);

  if (shots) await page.screenshot({ path: `${shots}/starts-ping.png` });

  // Tap a card near the middle of the Solari board and verify the pinned VM Receipt Inspector opens
  // with ZERO board layout jump and stays immutable while live flips continue.
  await page.mouse.click(boxBefore!.x + boxBefore!.width * 0.25, boxBefore!.y + boxBefore!.height * 0.25);
  await expect(page.getByTestId("starts-inspector")).toBeVisible();
  await expect(page.getByTestId("starts-inspector")).toContainText("PONG MAC VERIFIED");
  const boxAfter = await page.getByTestId("starts-board").boundingBox();
  expect(Math.abs(boxAfter!.width - boxBefore!.width)).toBeLessThanOrEqual(1);
  expect(Math.abs(boxAfter!.height - boxBefore!.height)).toBeLessThanOrEqual(1);

  const pinnedTitle = await page.locator(".starts-inspector-title").textContent();
  await page.waitForTimeout(1100);
  const pinnedTitleLater = await page.locator(".starts-inspector-title").textContent();
  expect(pinnedTitleLater).toBe(pinnedTitle);

  if (shots) await page.screenshot({ path: `${shots}/starts-inspector.png` });

  // One click on the audit gives the second's verified records, as a file.
  // A mock held up for more than a second closes one with nothing in it.
  await page.waitForFunction(() => (window.__starts!.client.state.lastSummary?.verifiedCount ?? 0) > 10);
  const [download] = await Promise.all([page.waitForEvent("download"), page.getByRole("button", { name: "Audit NDJSON" }).first().click()]);
  expect(download.suggestedFilename()).toMatch(/^starts-audit-\d+\.ndjson$/);
  const auditLines = readFileSync((await download.path())!, "utf8").trim().split("\n").filter(Boolean);
  expect(auditLines.length).toBeGreaterThan(10);
  expect(JSON.parse(auditLines[0]!)).toHaveProperty("tile");

  // Two clicks before the page draws again are one file; a second with no receipts, and one that
  // cannot be fetched, save none and say so.
  const files: string[] = [];
  page.on("download", (d) => files.push(d.suggestedFilename()));
  const audit = page.getByTestId("starts-inspector").getByTestId("starts-audit");
  // As above: the last second closed must have receipts.
  await page.waitForFunction(() => (window.__starts!.client.state.lastSummary?.verifiedCount ?? 0) > 10);
  await Promise.all([page.waitForEvent("download"), audit.evaluate((b) => { (b as HTMLButtonElement).click(); (b as HTMLButtonElement).click(); })]);
  await expect(audit).toHaveText("Audit NDJSON");
  await expect(audit).toBeEnabled();
  for (const [status, said] of [[200, "No receipts"], [401, "Audit failed"]] as const) {
    await page.route("**/starts/audit", (r) => r.fulfill({ status, body: "", headers: { "access-control-allow-origin": "*", "access-control-allow-headers": "authorization" } }));
    await audit.click();
    await expect(audit).toHaveText(said);
    await page.unroute("**/starts/audit");
    await expect(audit).toHaveText("Audit NDJSON");
  }
  // A click soon after a failure gets its own 1.8 s: the first one's timer no longer runs. The page's
  // timers are held, so what is left to run is exact.
  await page.evaluate(() => {
    const real = window.setTimeout.bind(window), clear = window.clearTimeout.bind(window);
    const held = new Map<number, () => void>();
    let n = 1e9;
    window.setTimeout = ((f: () => void, ms?: number, ...rest: unknown[]) => (ms === 1800 ? (held.set(++n, f), n) : real(f, ms, ...rest))) as typeof window.setTimeout;
    window.clearTimeout = ((id?: number) => void (held.delete(id ?? -1) || clear(id))) as typeof window.clearTimeout;
    (window as unknown as { __held: Map<number, () => void> }).__held = held;
  });
  await page.route("**/starts/audit", (r) => r.fulfill({ status: 200, body: "", headers: { "access-control-allow-origin": "*", "access-control-allow-headers": "authorization" } }));
  for (let click = 0; click < 2; click++) {
    const asked = page.waitForResponse("**/starts/audit");
    await audit.click();
    await asked;
    await expect(audit).toHaveText("No receipts");
    await expect(audit).toBeEnabled();
  }
  expect(await page.evaluate(() => (window as unknown as { __held: Map<number, () => void> }).__held.size)).toBe(1);
  await page.unroute("**/starts/audit");
  expect(files.length).toBe(1);
  // The browser's own line for the 401 above, and no other.
  expect(errors.splice(0)).toEqual(["console.error: Failed to load resource: the server responded with a status of 401 (Unauthorized)"]);

  await page.getByTestId("starts-inspector-close").click();
  await expect(page.getByTestId("starts-inspector")).toHaveCount(0);

  // Mode 2: Remember (6x6 stateful SHA-256 restore -> GET -> SET -> snapshot loop).
  await page.getByTestId("starts-mode-remember").click();
  await expect(page.getByTestId("starts-ram-disk")).toBeVisible();
  // Tapping a Remember card opens its receipt; a colour can be given to it from then on.
  await expect(page.getByTestId("starts-color-0")).toBeDisabled();
  const remBox = await page.getByTestId("starts-board").boundingBox();
  await page.mouse.click(remBox!.x + remBox!.width * 0.25, remBox!.y + remBox!.height * 0.25);
  await expect(page.getByTestId("starts-inspector")).toBeVisible();
  await expect(page.getByTestId("starts-color-0")).toBeEnabled();
  await page.getByTestId("starts-inspector-close").click();
  if (shots) await page.screenshot({ path: `${shots}/starts-remember.png` });

  // Mode 3: Show (delta-driven Solari split-flap images & animations).
  await page.getByTestId("starts-mode-show").click();
  await expect(page.getByTestId("starts-scenes")).toBeVisible();
  await page.waitForTimeout(1200);
  if (shots) await page.screenshot({ path: `${shots}/starts-show-departures.png` });

  await page.getByTestId("starts-scene-christmas").click();
  await expect(page.getByTestId("starts-music-sync")).toBeVisible();
  await page.getByTestId("starts-music-sync").click();
  await expect(page.getByTestId("starts-beat-err")).toBeVisible();
  await page.waitForTimeout(1200);
  if (shots) await page.screenshot({ path: `${shots}/starts-show-christmas.png` });

  await page.getByTestId("starts-scene-firecracker").click();
  await page.waitForTimeout(1200);
  if (shots) await page.screenshot({ path: `${shots}/starts-show-firecracker.png` });

  // Paint scene: click a tile and verify touch-action switches to none in Paint mode.
  await page.getByTestId("starts-scene-paint").click();
  await expect(page.getByTestId("starts-paint-clear")).toBeVisible();
  const paintTouch = await page.getByTestId("starts-board").evaluate((el) => getComputedStyle(el).touchAction);
  expect(paintTouch).toBe("none");
  const paintBox = await page.getByTestId("starts-board").boundingBox();
  await page.mouse.click(paintBox!.x + paintBox!.width * 0.5, paintBox!.y + paintBox!.height * 0.5);

  // Verify Starts fits cleanly above the fold on 1280x720 and preserves its scroll container.
  await page.getByTestId("starts-mode-ping").click();
  await page.setViewportSize({ width: 1280, height: 720 });
  const box720 = await page.getByTestId("starts-board").boundingBox();
  expect(box720!.y + box720!.height).toBeLessThanOrEqual(700);
  const scrollMetrics = await page.getByTestId("starts-page").evaluate((el) => {
    const cs = getComputedStyle(el);
    el.scrollTop = el.scrollHeight;
    return { overflowY: cs.overflowY, scrollTop: el.scrollTop, scrollable: el.scrollHeight > el.clientHeight };
  });
  expect(scrollMetrics.overflowY).toBe("auto");
  if (scrollMetrics.scrollable) {
    expect(scrollMetrics.scrollTop).toBeGreaterThan(0);
  }

  // Mobile portrait (390x844): board stays upright (width > height), touch-action permits pan-y,
  // and all 6 Show scene buttons fit inside 390px without clipping or sideways page scroll.
  await page.setViewportSize({ width: 390, height: 844 });
  await page.getByTestId("starts-mode-show").click();
  await page.getByTestId("starts-scene-christmas").click();
  const mobileReport = await page.evaluate(() => {
    const board = document.querySelector('[data-testid="starts-board"]') as HTMLElement;
    const br = board.getBoundingClientRect();
    const touchAction = getComputedStyle(board).touchAction;
    const sceneButtons = Array.from(document.querySelectorAll('[data-testid="starts-scenes"] button'));
    const clipped = sceneButtons
      .map((b) => ({ text: b.textContent?.trim(), r: b.getBoundingClientRect() }))
      .filter(({ r }) => r.left < -0.5 || r.right > window.innerWidth + 0.5);
    return {
      width: br.width,
      height: br.height,
      touchAction,
      sceneCount: sceneButtons.length,
      clippedCount: clipped.length,
      scrollOverflow: document.documentElement.scrollWidth > window.innerWidth,
    };
  });
  expect(mobileReport.width).toBeGreaterThan(mobileReport.height);
  expect(mobileReport.touchAction).toContain("pan-y");
  expect(mobileReport.sceneCount).toBe(6);
  expect(mobileReport.clippedCount).toBe(0);
  expect(mobileReport.scrollOverflow).toBe(false);

  expect(errors).toEqual([]);
});

test("on Full board every one of the 1,000 flaps keeps flipping, and the card says why", async ({ page }) => {
  await page.goto("/?mode=starts&debug=1");
  await page.getByTestId("starts-mode-show").click();
  // Paint flips nothing of its own, so what flips after it is the Full board's.
  await page.getByTestId("starts-scene-paint").click();
  await page.getByTestId("starts-scene-full").click();
  await expect.poll(() => page.evaluate(() => window.__starts!.hud().sceneId)).toBe(5);
  await expect(page.getByTestId("starts-page")).toContainText("full start rate");

  const last = () =>
    page.evaluate(() => window.__starts!.client.state.tiles.map((t) => t.lastReceipt?.vmSeq ?? 0));
  for (let round = 0; round < 3; round++) {
    const since = Math.max(...(await last()));
    await expect.poll(async () => (await last()).filter((seq) => seq > since).length, { timeout: 30_000 }).toBe(1000);
  }
});

/** The page's card at grid place `i` of the 6 by 6, and what the host says its lineage holds. */
const card = (page: Page) =>
  page.evaluate(() => {
    const st = window.__starts!.client.state;
    const l = st.selectedTile === null ? undefined : st.lineages.get(st.selectedTile);
    return l ? { rgb: [l.r, l.g, l.b].join(), gen: l.gen, chosen: (l.flags & 4) !== 0 } : null;
  });

for (const [name, width, touch] of [
  ["a mouse", 1440, false],
  ["a phone", 412, true],
  ["the keyboard", 1440, false],
] as const) {
  test(`with ${name}, a Remember card keeps the colour it is given across restarts`, async ({ browser }) => {
    const context = await browser.newContext({ viewport: { width, height: 900 }, hasTouch: touch, isMobile: touch });
    const page = await context.newPage();
    const sent: string[] = [];
    page.on("websocket", (ws) => ws.on("framesent", (f) => sent.push(String(f.payload))));
    await page.goto("/?mode=starts&debug=1");
    await page.getByTestId("starts-mode-remember").click();
    const swatch = page.getByTestId("starts-color-3");
    await expect(swatch).toBeDisabled();
    await expect(page.getByTestId("starts-page")).toContainText("Pick a card, then a color for it to remember");
    await swatch.click({ force: true });

    const board = page.getByTestId("starts-board");
    const box = (await board.boundingBox())!;
    const at = { x: box.width * 0.25, y: box.height * 0.25 };
    if (name === "the keyboard") {
      await board.focus();
      await page.keyboard.press("ArrowRight");
      await expect(swatch).toBeEnabled();
      await swatch.focus();
      await page.keyboard.press("Enter");
    } else {
      expect(sent.filter((f) => f.includes("inject_color"))).toEqual([]);
      if (touch) await board.tap({ position: at });
      else await board.click({ position: at });
      await expect(page.getByTestId("starts-page")).toContainText(/Color for card \(\d+, \d+\)/);
      if (touch) await swatch.tap();
      else await swatch.click();
    }

    const tile = await page.evaluate(() => window.__starts!.client.state.selectedTile);
    const injects = sent.filter((f) => f.includes("inject_color")).map((f) => JSON.parse(f) as { tile?: number });
    expect(injects.map((m) => m.tile)).toEqual([tile]);
    await expect.poll(() => card(page)).toMatchObject({ rgb: "46,196,134", chosen: true });
    const first = (await card(page))!.gen;
    await expect.poll(async () => (await card(page))!.gen, { timeout: 30_000 }).toBeGreaterThanOrEqual(first + 3);
    expect(await card(page)).toMatchObject({ rgb: "46,196,134", chosen: true });
    await expect(page.getByTestId("starts-kept")).toHaveText(/^Kept through ([3-9]|\d\d+) restarts$/);
    await context.close();
  });
}

const WHOLE = { cut: false, clear: true, inside: true };

/** Whether the board's heading shows all its text, ends before Pause, and leaves Pause on screen. */
const headingBesidePause = (title: Locator) =>
  title.evaluate(async (t) => {
    await document.fonts.ready; // the mono the heading is set in, not its stand-in
    const title = t.getBoundingClientRect();
    const pause = document.querySelector('[data-testid="starts-pause"]')!.getBoundingClientRect();
    // The text's own box: an overflow under a pixel draws an ellipsis, and scrollWidth rounds it away.
    const range = document.createRange();
    range.selectNodeContents(t);
    const text = range.getBoundingClientRect();
    return { cut: text.right > title.right + 0.01 || text.bottom > title.bottom + 2, clear: title.right <= pause.left, inside: pause.right <= window.innerWidth };
  });

for (const width of [360, 390]) {
  test(`at ${width} px the board's heading is whole beside Pause in every mode`, async ({ browser }) => {
    // A touch screen: its Pause button is the large one a phone gets.
    const context = await browser.newContext({ viewport: { width, height: 844 }, hasTouch: true, isMobile: true });
    const page = await context.newPage();
    await page.goto("/?mode=starts&debug=1");
    await expect(page.getByTestId("starts-pause")).toBeVisible();
    for (const [mode, heading] of [["ping", /1,000 CARDS$/], ["remember", /36 CHECKPOINTS$/], ["show", /DELTA VM FLIPS$/]] as const) {
      await page.getByTestId(`starts-mode-${mode}`).click();
      const title = page.locator(".starts-bezel-title");
      await expect(title).toHaveText(heading);
      expect(await headingBesidePause(title), mode).toEqual(WHOLE);
    }
    // Still in Show: every scene's label, the longest among them, then a label that is one long word.
    for (const scene of await page.getByTestId("starts-scenes").getByRole("button").all()) {
      await scene.click();
      await expect(scene).toHaveAttribute("aria-pressed", "true");
      const label = (await scene.textContent())!.trim().toUpperCase();
      const title = page.locator(".starts-bezel-title");
      await expect(title).toHaveText(`SHOW · ${label} · DELTA VM FLIPS`);
      expect(await headingBesidePause(title), label).toEqual(WHOLE);
    }
    const long = page.locator(".starts-bezel-title");
    await long.evaluate((t) => (t.textContent = `SHOW · ${"W".repeat(40)} · DELTA VM FLIPS`));
    expect(await headingBesidePause(long), "one long word").toEqual(WHOLE);
    await context.close();
  });
}

for (const width of [390, 1024, 1280, 1728]) {
  test(`at ${width} px a recent VM's duration stays on one line, up to five digits before the point, and moves nothing`, async ({ browser }) => {
    const phone = width < 700;
    const context = await browser.newContext({ viewport: { width, height: 900 }, hasTouch: phone, isMobile: phone });
    const page = await context.newPage();
    await page.goto("/?mode=starts&debug=1");
    // The mode is the shared board's: ask for Ping, whatever an earlier test left up (Paint makes no receipts).
    await page.getByTestId("starts-mode-ping").click();
    await expect(page.locator(".starts-wf-row")).toHaveCount(10, { timeout: 30_000 });
    // In one turn, so that no new receipt replaces a row between the values.
    const seen = await page.evaluate(() => {
      const row = document.querySelector<HTMLElement>(".starts-wf-row")!;
      const ms = row.querySelector<HTMLElement>(".starts-wf-ms")!;
      const track = row.querySelector<HTMLElement>(".starts-wf-track")!;
      return ["35.0 ms", "999.9 ms", "2641.3 ms", "99999.9 ms", "100.0 s", "99999.9 s"].map((value) => {
        ms.textContent = value;
        const text = document.createRange();
        text.selectNodeContents(ms);
        return { value, lines: text.getClientRects().length, cut: ms.scrollWidth > ms.clientWidth, row: row.getBoundingClientRect().height, track: track.getBoundingClientRect().width };
      });
    });
    const first = seen[0]!;
    expect(seen).toEqual(seen.map(({ value }) => ({ value, lines: 1, cut: false, row: first.row, track: first.track })));
    await context.close();
  });
}

test.describe("a finger on the mode buttons", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });

  test("counts when it lifts, with no click after it, and once when a click follows", async ({ page }) => {
    await page.goto("/?mode=starts&debug=1");
    const mode = (m: string) => page.getByTestId(`starts-mode-${m}`);
    await expect(mode("show")).toHaveAttribute("aria-pressed", "true");
    await expect(page.getByTestId("starts-provenance")).toContainText("Simulated feed");
    // As Safari leaves a quick tap: the finger's own events, and no click.
    const lift = (m: string, off = 0) =>
      mode(m).evaluate((b, dx) => {
        const r = b.getBoundingClientRect();
        b.dispatchEvent(new PointerEvent("pointerup", { bubbles: true, pointerType: "touch", clientX: r.right + dx - (dx === 0 ? r.width / 2 : 0), clientY: r.top + r.height / 2 }));
        return new Promise((done) => requestAnimationFrame(() => done(null)));
      }, off);
    await lift("ping");
    await expect(mode("ping")).toHaveAttribute("aria-pressed", "true");
    // A finger that slid off the button first presses nothing.
    await lift("remember", 40);
    await expect(mode("ping")).toHaveAttribute("aria-pressed", "true");
    await expect(mode("remember")).toHaveAttribute("aria-pressed", "false");
    await page.evaluate(() => {
      const w = window as unknown as { chose: number };
      const c = window.__starts!.client;
      const choose = c.choose.bind(c);
      w.chose = 0;
      c.choose = (pick) => {
        w.chose += 1;
        choose(pick);
      };
    });
    await mode("show").tap();
    await expect(mode("show")).toHaveAttribute("aria-pressed", "true");
    await expect(mode("remember")).toHaveAttribute("aria-pressed", "false");
    await expect.poll(() => page.evaluate(() => window.__starts!.client.state.mode)).toBe("show");
    expect(await page.evaluate(() => (window as unknown as { chose: number }).chose), "one press").toBe(1);
  });
});
