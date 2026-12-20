// Each mode's explainer card (app/_wall/Explainer.tsx, core/explainer.ts) as a first-time visitor
// gets it, against a mock fleet that runs every mode (playwright.explainer.config.ts): in the
// server's HTML on the first visit, closed by its button and by Escape, remembered per mode in a
// cookie that page.tsx reads, so a reload's HTML has no card, and opened again from the top row.

import { expect, test, type Page, type Response } from "@playwright/test";
import { mkdirSync } from "node:fs";
import { admin, mockState } from "./helpers.ts";
import { EXPLAINER_MODES, EXPLAINERS, LEAD, REOPEN, explainedFrom, explainerCookieName, type ExplainerMode } from "../core/explainer.ts";

const href = (m: ExplainerMode) => (m === "wall" ? "/" : `/?mode=${m}`);
const card = (page: Page) => page.getByTestId("explainer");
const dialog = (page: Page) => page.getByRole("dialog", { name: /./ }).and(page.locator(".explainer-card"));

/** The HTML the server sends for a mode with the context's cookies, before any script runs. */
async function serverHtml(page: Page, m: ExplainerMode): Promise<string> {
  const r = await page.request.get(href(m));
  expect(r.ok()).toBe(true);
  return r.text();
}

/** The server's answer to Close, which sets the cookie with Set-Cookie (Safari keeps a script's cookie 7 days at most). */
const explainedPost = (page: Page): Promise<Response> =>
  page.waitForResponse((r) => new URL(r.url()).pathname === "/explained" && r.request().method() === "POST");

/**
 * The card is in the server's HTML before its script runs, so a key or a click on it can arrive
 * before hydration and be lost. The card takes focus when it mounts: wait for that before acting.
 */
const hydrated = (page: Page) => expect(dialog(page)).toBeFocused();

/** The modes the browser's cookies dismiss, as page.tsx reads them. */
async function dismissed(page: Page): Promise<ExplainerMode[]> {
  const jar = await page.context().cookies();
  return [...explainedFrom((name) => jar.find((c) => c.name === name)?.value)];
}

test("a first visit gets the card in the server's HTML, as a labelled dialog that takes focus", async ({ page }) => {
  const html = await serverHtml(page, "phones");
  expect(html).toContain('data-testid="explainer"');
  expect(html).toContain(EXPLAINERS.phones.body[0]!.replace(/'/g, "&#x27;"));
  await page.goto(href("phones"));
  await expect(dialog(page)).toBeVisible();
  await expect(page.getByRole("dialog", { name: EXPLAINERS.phones.title })).toBeVisible();
  await expect(dialog(page)).toHaveAttribute("aria-modal", "true");
  await expect(dialog(page)).toBeFocused();
  await expect(card(page)).toContainText(LEAD);
  for (const t of [...EXPLAINERS.phones.body, ...EXPLAINERS.phones.list]) await expect(card(page)).toContainText(t);
  // Tab stays in the card: its one button, then the button again.
  await page.keyboard.press("Tab");
  await expect(page.getByTestId("explainer-close")).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(page.getByTestId("explainer-close")).toBeFocused();
});

test("Close hides it and remembers it: a reload's HTML has no card", async ({ page }) => {
  await page.goto(href("minecraft"));
  await hydrated(page);
  await page.getByTestId("explainer-close").click();
  await expect(card(page)).toHaveCount(0);
  expect(await dismissed(page)).toEqual(["minecraft"]);
  const cookie = (await page.context().cookies()).find((x) => x.name === explainerCookieName("minecraft"))!;
  expect(cookie.path).toBe("/");
  expect(cookie.sameSite).toBe("Lax");
  expect(cookie.expires - Date.now() / 1000).toBeGreaterThan(364 * 24 * 3600);
  expect(await serverHtml(page, "minecraft")).not.toContain('data-testid="explainer"');
  // The page as loaded: no card at the first paint either, and none after hydration.
  await page.reload({ waitUntil: "commit" });
  await page.waitForLoadState("domcontentloaded");
  expect(await card(page).count()).toBe(0);
  await expect(page.getByTestId("explainer-open")).toBeVisible();
  expect(await card(page).count()).toBe(0);
});

test("the server sets the mode's dismissal cookie as well, for a year, and the other modes' stay", async ({ page }) => {
  await page.goto(href("phones"));
  await hydrated(page);
  let posted = explainedPost(page);
  await page.getByTestId("explainer-close").click();
  let r = await posted;
  expect(r.status()).toBe(204);
  expect(await r.headerValue("set-cookie")).toBe("fleet_explained_phones=1; Path=/; Max-Age=31536000; SameSite=Lax");
  await page.goto(href("windows"));
  await expect(dialog(page)).toBeFocused();
  posted = explainedPost(page);
  await page.keyboard.press("Escape");
  r = await posted;
  expect(await r.headerValue("set-cookie")).toBe("fleet_explained_windows=1; Path=/; Max-Age=31536000; SameSite=Lax");
  expect(await dismissed(page)).toEqual(["phones", "windows"]);
});

test("while the card is open nothing behind it takes focus or sees a key", async ({ page }) => {
  await page.goto(href("starts"));
  await expect(dialog(page)).toBeFocused();
  // A control behind the card refuses focus.
  const behind = page.locator('a[href*="mode="]').first();
  expect(await behind.evaluate((el) => { (el as HTMLElement).focus(); return document.activeElement === el; })).toBe(false);
  // With focus left on the page (browser chrome and back, a screen reader's cursor), Tab goes into the card.
  await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
  await page.keyboard.press("Tab");
  expect(await page.evaluate(() => document.activeElement?.closest(".explainer-card") != null)).toBe(true);
  // A key pressed there does not reach the demo's window listeners.
  await page.evaluate(() => {
    (document.activeElement as HTMLElement | null)?.blur();
    (window as unknown as { seen: string[] }).seen = [];
    window.addEventListener("keydown", (e) => (window as unknown as { seen: string[] }).seen.push(e.key));
  });
  await page.keyboard.press("p");
  await expect(dialog(page)).toBeVisible();
  expect(await page.evaluate(() => (window as unknown as { seen: string[] }).seen)).toEqual([]);
});

test("what the demo mounts while the card is open is behind it too: a sleeping fleet's Wake takes no focus and no Enter", { tag: "@webkit" }, async ({ page }) => {
  const power = async () => ((await mockState()).state as unknown as { fleet: { power: { state: string } } }).fleet.power.state;
  await page.goto(href("phones"));
  await hydrated(page);
  // The fleet falls asleep with the card open, so the sleep card and its Wake button mount after it.
  await admin("/mock/power", { sleep: true, hold: true });
  try {
    const wake = page.getByTestId("wake");
    await expect(wake).toBeAttached();
    await wake.evaluate((el) => {
      (window as unknown as { wakes: number }).wakes = 0;
      el.addEventListener("click", () => (window as unknown as { wakes: number }).wakes++);
    });
    expect(await wake.evaluate((el) => { (el as HTMLElement).focus(); return document.activeElement === el; })).toBe(false);
    // Enter's click, if the button had focus, fires while the key is handled, before press() returns.
    await page.keyboard.press("Enter");
    expect(await page.evaluate(() => (window as unknown as { wakes: number }).wakes)).toBe(0);
    await expect(dialog(page)).toBeVisible();
  } finally {
    await admin("/mock/power", { wake: true });
    await expect.poll(power, { timeout: 30_000 }).toBe("awake");
  }
});

test("closing a first-visit card leaves focus on a control where the row has no About icon", async ({ page }) => {
  // The wall's desktop row has no icon (its card opens from the About drawer), and nor has potato's row at 320 px.
  const cases: [ExplainerMode, { width: number; height: number } | null][] = [["wall", null], ["potato", { width: 320, height: 640 }]];
  for (const [m, size] of cases) {
    if (size) await page.setViewportSize(size);
    await page.goto(href(m));
    await hydrated(page);
    await page.keyboard.press("Escape");
    await expect(card(page)).toHaveCount(0);
    const at = await page.evaluate(() => {
      const a = document.activeElement as HTMLElement | null;
      return a && a !== document.body && a.getClientRects().length > 0 ? a.outerHTML.slice(0, 80) : null;
    });
    expect(at, `${m}: focus is on a visible control, not the page`).not.toBeNull();
  }
});

test("Escape closes it, focus goes to the top row's control, and nothing of the card is left over the demo", async ({ page }) => {
  await page.goto(href("potato"));
  await hydrated(page);
  await page.keyboard.press("Escape");
  await expect(card(page)).toHaveCount(0);
  expect(await dismissed(page)).toEqual(["potato"]);
  const open = page.getByTestId("explainer-open").filter({ visible: true }).first();
  await expect(open).toBeFocused();
  const atCentre = await page.evaluate(() => document.elementFromPoint(window.innerWidth / 2, window.innerHeight / 2)?.closest(".explainer") ?? null);
  expect(atCentre).toBeNull();
});

test("dismissing one mode leaves the other modes' cards", async ({ page }) => {
  await page.goto(href("phones"));
  await hydrated(page);
  await page.getByTestId("explainer-close").click();
  await expect(card(page)).toHaveCount(0);
  for (const m of EXPLAINER_MODES.filter((x) => x !== "phones")) {
    expect(await serverHtml(page, m), m).toContain('data-testid="explainer"');
  }
  await page.goto(href("minecraft"));
  await expect(page.getByRole("dialog", { name: EXPLAINERS.minecraft.title })).toBeVisible();
  await hydrated(page);
  await page.keyboard.press("Escape");
  expect(await dismissed(page)).toEqual(["phones", "minecraft"]);
  await page.goto(href("phones"));
  await expect(page.getByTestId("explainer-open").filter({ visible: true }).first()).toBeVisible();
  expect(await card(page).count()).toBe(0);
  await page.goto(href("potato"));
  await expect(page.getByRole("dialog", { name: EXPLAINERS.potato.title })).toBeVisible();
});

test("the top row's control opens a dismissed card again, and closing it returns focus there", async ({ page }) => {
  await page.goto(href("windows"));
  await hydrated(page);
  await page.getByTestId("explainer-close").click();
  await expect(card(page)).toHaveCount(0);
  const open = page.getByTestId("explainer-open").filter({ visible: true }).first();
  await expect(open).toHaveAttribute("aria-label", REOPEN);
  await expect(open).toHaveAttribute("aria-expanded", "false");
  await open.click();
  await expect(page.getByRole("dialog", { name: EXPLAINERS.windows.title })).toBeVisible();
  await expect(open).toHaveAttribute("aria-expanded", "true");
  await expect(dialog(page)).toBeFocused();
  // A press outside the card closes it too.
  await page.getByTestId("explainer-scrim").click({ position: { x: 5, y: 5 } });
  await expect(card(page)).toHaveCount(0);
  await expect(open).toBeFocused();
  expect(await dismissed(page)).toEqual(["windows"]);
});

test("every card fits the screen, scrolls nothing sideways and keeps its text and button readable", async ({ page }, info) => {
  // The pictures for the PR, as the other suites write theirs: only when FLEET_SCREENSHOT_DIR is set.
  const shots = process.env.FLEET_SCREENSHOT_DIR;
  if (shots) mkdirSync(shots, { recursive: true });
  for (const m of EXPLAINER_MODES) {
    await page.goto(href(m));
    await expect(dialog(page)).toBeVisible();
    const r = await page.evaluate(() => {
      const c = document.querySelector(".explainer-card") as HTMLElement;
      const b = c.getBoundingClientRect();
      const small = [...c.querySelectorAll("h2, h3, p, li, button")].filter((e) => parseFloat(getComputedStyle(e).fontSize) < 14).map((e) => e.textContent);
      const btn = c.querySelector("button")!.getBoundingClientRect();
      return { left: b.left, right: b.right, top: b.top, bottom: b.bottom, w: window.innerWidth, h: window.innerHeight, overflowX: c.scrollWidth > c.clientWidth, docX: document.documentElement.scrollWidth > window.innerWidth, small, btnH: btn.height, btnBottom: btn.bottom };
    });
    expect(r.left, m).toBeGreaterThanOrEqual(0);
    expect(r.right, m).toBeLessThanOrEqual(r.w);
    expect(r.top, m).toBeGreaterThanOrEqual(0);
    expect(r.bottom, m).toBeLessThanOrEqual(r.h + 0.5);
    expect(r.overflowX, m).toBe(false);
    expect(r.docX, m).toBe(false);
    expect(r.small, m).toEqual([]);
    expect(r.btnH, m).toBeGreaterThanOrEqual(44);
    // Close is on screen in full without scrolling the card, however long its text.
    expect(r.btnBottom, m).toBeLessThanOrEqual(Math.min(r.bottom, r.h) + 0.5);
    if (shots) {
      // A picture for review only, nothing asserted: the demo gets a moment to draw under the card.
      await page.waitForTimeout(4000);
      await page.screenshot({ path: `${shots}/explainer-${info.project.name}-${m}.jpg`, quality: 80 });
    }
  }
});

test("the wall's card opens again from its About panel, where its full top row has no room for the control", async ({ page }, info) => {
  await page.goto(href("wall"));
  await hydrated(page);
  await page.keyboard.press("Escape");
  await expect(card(page)).toHaveCount(0);
  if (info.project.name === "desktop") await expect(page.locator(".hud-top [data-testid=explainer-open]")).toHaveCount(0);
  await page.getByTestId("menu").filter({ visible: true }).first().click();
  const again = page.getByTestId("explainer-open-text");
  await expect(again).toHaveText(REOPEN);
  await again.click();
  await expect(page.getByRole("dialog", { name: EXPLAINERS.wall.title })).toBeVisible();
  await page.getByTestId("explainer-close").click();
  await expect(card(page)).toHaveCount(0);
  await expect(again).toBeFocused();
});

test("before the first snapshot the wall's dismissed card can still be opened again", async ({ page, baseURL }, info) => {
  await page.context().addCookies([{ name: explainerCookieName("wall"), value: "1", url: baseURL!, sameSite: "Lax" }]);
  // The coordinator's socket opens and sends nothing: no snapshot, so no Play panel and no About drawer.
  // The client opens it from an effect, which runs only once the page has hydrated: the icon is in
  // the server's HTML, and a click before hydration would reach no handler.
  let opened!: () => void;
  const live = new Promise<void>((resolve) => (opened = resolve));
  await page.routeWebSocket(/\/live$/, () => opened());
  await page.goto(href("wall"));
  await live;
  await expect(card(page)).toHaveCount(0);
  // A phone's row has no room for the icon: its card opens from What is this?
  if (info.project.name === "iphone") await page.getByTestId("landing-button").click();
  const again = page.getByRole("button", { name: REOPEN }).filter({ visible: true }).first();
  await expect(again).toBeVisible();
  await again.click();
  await expect(page.getByRole("dialog", { name: EXPLAINERS.wall.title })).toBeVisible();
});

test("a card opened by keyboard over Minecraft's open Join panel closes with one Escape", async ({ page }) => {
  await page.goto(href("minecraft"));
  await hydrated(page);
  await page.getByTestId("explainer-close").click();
  await expect(card(page)).toHaveCount(0);
  await page.getByTestId("mc-join").filter({ visible: true }).first().click();
  await expect(page.getByTestId("mc-join-panel")).toBeVisible();
  const open = page.getByTestId("explainer-open").filter({ visible: true }).first();
  await open.focus();
  await page.keyboard.press("Enter");
  await expect(dialog(page)).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(card(page)).toHaveCount(0);
  await expect(open).toBeFocused();
  await expect(page.getByTestId("mc-join-panel")).toHaveCount(0);
});

test("Join's Escape stands down under an inert ancestor: the panel stays open and the key goes on to the card", async ({ page }) => {
  await page.goto(href("minecraft"));
  await hydrated(page);
  await page.getByTestId("explainer-close").click();
  await expect(card(page)).toHaveCount(0);
  await page.getByTestId("mc-join").filter({ visible: true }).first().click();
  const panel = page.getByTestId("mc-join-panel");
  await expect(panel).toBeVisible();
  // Inert where the app sets it (Explainer.tsx's .explainer-page), without the card's context saying
  // so: the page is inert in the render before the effect
  // that closes the panel runs, and a key can arrive in that gap. A later listener, as the card's
  // is, must still get the key.
  await panel.evaluate((el) => {
    const w = window as unknown as { escapes: number };
    w.escapes = 0;
    document.addEventListener("keydown", (e) => { if (e.code === "Escape") w.escapes++; });
    el.closest(".explainer-page")!.setAttribute("inert", "");
    document.body.dispatchEvent(new KeyboardEvent("keydown", { code: "Escape", bubbles: true }));
  });
  expect(await page.evaluate(() => (window as unknown as { escapes: number }).escapes)).toBe(1);
  await expect(panel).toBeVisible();
  // Not inert, the panel takes the Escape and the key goes no further.
  await panel.evaluate((el) => {
    el.closest(".explainer-page")!.removeAttribute("inert");
    document.body.dispatchEvent(new KeyboardEvent("keydown", { code: "Escape", bubbles: true }));
  });
  await expect(panel).toHaveCount(0);
  expect(await page.evaluate(() => (window as unknown as { escapes: number }).escapes)).toBe(1);
});

test("at 320 px, where potato's row has no room for the control, its card opens from What is this?", async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 640 });
  await page.goto(href("potato"));
  await hydrated(page);
  await page.getByTestId("explainer-close").click();
  await expect(card(page)).toHaveCount(0);
  await expect(page.getByTestId("explainer-open")).toBeHidden();
  const what = page.getByTestId("landing-button");
  await what.click();
  const again = page.getByTestId("landing-panel").getByTestId("explainer-open-text");
  await expect(again).toHaveText(REOPEN);
  await again.click();
  await expect(page.getByTestId("landing-panel")).toHaveCount(0);
  await expect(page.getByRole("dialog", { name: EXPLAINERS.potato.title })).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(card(page)).toHaveCount(0);
  await expect(what).toBeFocused();
});

test("a document.cookie setter that throws still dismisses the card, and the server's cookie still gets set", async ({ page }) => {
  // Storage-blocking settings and sandboxed frames make the setter throw a SecurityError.
  await page.addInitScript(() => {
    Object.defineProperty(document, "cookie", {
      configurable: true,
      get: () => "",
      set: () => {
        throw new DOMException("cookies are blocked", "SecurityError");
      },
    });
  });
  await page.goto(href("phones"));
  await hydrated(page);
  const posted = explainedPost(page);
  await page.getByTestId("explainer-close").click();
  expect((await posted).ok()).toBe(true);
  await expect(card(page)).toHaveCount(0);
  expect(await dismissed(page)).toEqual(["phones"]);
});

test("Space on the About icon during a Minecraft take-over opens the card and sends no jump", async ({ page }, info) => {
  test.skip(info.project.name !== "desktop", "a take-over is driven from a keyboard: the phone's pad has no Space");
  const views: Record<string, unknown>[] = [];
  page.on("websocket", (ws) =>
    ws.on("framesent", (e) => {
      if (!ws.url().endsWith("/view") || typeof e.payload !== "string") return;
      views.push(JSON.parse(e.payload) as Record<string, unknown>);
    }),
  );
  try {
    await page.goto(`${href("minecraft")}&debug=1`);
    await hydrated(page);
    await page.getByTestId("explainer-close").click();
    await expect(card(page)).toHaveCount(0);
    await page.getByTestId("mc-take-mc-2").click();
    await expect(page.getByTestId("mc-panel")).toBeVisible();
    await expect.poll(() => page.evaluate(() => window.__minecraft!.view().panel?.driving === true)).toBe(true);
    const open = page.getByTestId("explainer-open").filter({ visible: true }).first();
    await open.focus();
    const before = views.length;
    await page.keyboard.press("Space");
    // The button's own activation is the definite later event.
    await expect(dialog(page)).toBeVisible();
    const jumps = views.slice(before).filter((m) => Array.isArray(m["keys"]) && (m["keys"] as string[]).includes("jump"));
    expect(jumps, "no frame carries a jump").toEqual([]);
  } finally {
    await admin("/mock/minecraft", { release_all: true });
  }
});

test("the explainer opening closes an open What is this? panel instead of leaving it live behind the card", async ({ page }) => {
  await page.goto(href("potato"));
  await hydrated(page);
  await page.getByTestId("explainer-close").click();
  await expect(card(page)).toHaveCount(0);
  await page.getByTestId("landing-button").click();
  await expect(page.getByTestId("landing-panel")).toBeVisible();
  const open = page.getByTestId("explainer-open").filter({ visible: true }).first();
  await open.focus();
  await page.keyboard.press("Enter");
  await expect(dialog(page)).toBeFocused();
  await expect(page.getByTestId("landing-panel")).toHaveCount(0);
  await page.keyboard.press("Escape");
  await expect(card(page)).toHaveCount(0);
  await expect(open).toBeFocused();
});

test("closing the wall's card before the first snapshot keeps focus on a control once the snapshot removes the temporary About icon", async ({ page }, info) => {
  test.skip(info.project.name !== "desktop", "only the desktop row has the temporary icon; a phone's has none at this width");
  // The coordinator's socket is held open with its first messages queued until the card is closed.
  const held: (string | Buffer)[] = [];
  let release = false;
  let toPage!: (m: string | Buffer) => void;
  let opened!: () => void;
  const live = new Promise<void>((resolve) => (opened = resolve));
  await page.routeWebSocket(/\/live$/, (ws) => {
    const server = ws.connectToServer();
    toPage = (m) => ws.send(m);
    ws.onMessage((m) => server.send(m));
    server.onMessage((m) => (release ? ws.send(m) : held.push(m)));
    opened();
  });
  await page.goto(href("wall"));
  await live;
  await hydrated(page);
  await page.keyboard.press("Escape");
  await expect(card(page)).toHaveCount(0);
  await expect(page.getByTestId("explainer-open").filter({ visible: true }).first()).toBeFocused();
  release = true;
  for (const m of held.splice(0)) toPage(m);
  // The snapshot's arrival is the definite event: the Play button comes with it, and the icon goes.
  await expect(page.getByTestId("play").filter({ visible: true }).first()).toBeVisible();
  await expect(page.getByTestId("explainer-open")).toHaveCount(0);
  const at = await page.evaluate(() => {
    const a = document.activeElement as HTMLElement | null;
    return a && a !== document.body && a.getClientRects().length > 0 ? a.getAttribute("data-testid") : null;
  });
  expect(at, "focus is on a visible control, not the page").not.toBeNull();
});

test("on a phone's wall before the first snapshot, closing the card focuses What is this?, not the menu that opens nothing", async ({ page }, info) => {
  test.skip(info.project.name !== "iphone", "the phone row has the menu and no About icon");
  let opened!: () => void;
  const live = new Promise<void>((resolve) => (opened = resolve));
  await page.routeWebSocket(/\/live$/, () => opened());
  await page.goto(href("wall"));
  await live;
  await hydrated(page);
  await page.keyboard.press("Escape");
  await expect(card(page)).toHaveCount(0);
  await expect(page.getByTestId("landing-button")).toBeFocused();
});
