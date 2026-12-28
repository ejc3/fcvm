// Minecraft mode (`?mode=minecraft`) against the mock fleet with four servers
// (playwright.minecraft.config.ts), on a desktop screen and on a phone: each tile draws its world
// from its own view socket, what each tile and the header say, reset, fork, taking a server over
// and driving its bot from the keyboard (or the on-screen buttons on a phone) with the time to the
// first change, and giving it back.

import { expect, test, type Browser, type Page, type TestInfo } from "@playwright/test";
import { COORD, admin, mockState, expectLanding } from "./helpers.ts";

const SLOTS = ["mc-1", "mc-2", "mc-3", "mc-4"];
const SERVER = "Pumpkin 3ea7d281 (Java Edition 26.3)";

type MockTile = { id: string; slot: string; phase: string; forked_from: string | null; borrowed: { session: string; viewer: string } | null; last_relaunch: { by: string; clicked_at: number; first_frame_at: number | null } };
type MockMc = { last_fork: { from: string; to: string } | null; tiles: MockTile[] };
const mockMc = async () => ((await mockState()).state as unknown as { minecraft: MockMc }).minecraft;
const record = async () =>
  (await (await fetch(`${COORD}/mock/minecraft-record`)).json()) as {
    intents: { name: string; outcome: string; args: Record<string, unknown> }[];
    drives: { slot: string; viewer: string; msg: Record<string, unknown>; ok: boolean; reason: string | null }[];
    /** The server of every handshake the hang fault has held, in the order they came. */
    held: string[];
  };
const seconds = (text: string | null) => Number(/(\d+\.\d+) s/.exec(text ?? "")![1]);
const view = (page: Page) => page.evaluate(() => window.__minecraft!.view());
const tilesNow = (page: Page) => page.evaluate(() => window.__minecraft!.tiles.debug());

/** Open the page and wait until every running server's world has come over its view socket. */
async function openMinecraft(page: Page, maps = SLOTS.length): Promise<void> {
  await page.goto("/?mode=minecraft&debug=1");
  await page.waitForFunction(() => window.__minecraft !== undefined);
  await expect
    .poll(async () => Object.values(await tilesNow(page)).filter((t) => t.open && t.worldSeq !== null).length, { timeout: 20_000 })
    .toBeGreaterThanOrEqual(maps);
}

async function viewer(browser: Browser): Promise<Page> {
  const page = await (await browser.newContext({ viewport: { width: 1024, height: 640 } })).newPage();
  await openMinecraft(page);
  return page;
}

/**
 * How much of a tile's picture is not the page's background (#06080b), and how many colours it
 * holds: its rectangle of the 3D view's one WebGL canvas, or its own canvas with the flat map.
 * The rectangle is copied onto the background colour, so a pixel nothing was drawn on (outside
 * the source, or never painted) reads as background, and a transparent pixel is never a drawn one.
 * Only the background's exact colour counts as not drawn: leaves in the shade are within a few
 * steps of it, and a camera under a tree has more than a tenth of its picture in them.
 * Two sources are the helper's own checks: `nothing` reads where nothing is drawn (beside the WebGL
 * canvas's bitmap, or a canvas of the tile's size that nobody painted), and must read as no
 * picture; `shade` reads a canvas of the tile's size painted in such a leaf's colour.
 */
async function drawnShare(page: Page, slot: string, from: "tile" | "nothing" | "shade" = "tile"): Promise<{ share: number; colours: number }> {
  return page.getByTestId(`mc-canvas-${slot}`).evaluate((c: HTMLCanvasElement, from: "tile" | "nothing" | "shade") => {
    const gl = document.querySelector<HTMLCanvasElement>('[data-renderer="3d"] [data-testid="mc-gl"]');
    const copy = document.createElement("canvas");
    let src: HTMLCanvasElement = c;
    let sx = 0;
    let sy = 0;
    if (gl) {
      // with ?debug=1 the WebGL canvas keeps its drawing buffer, so it can be copied out
      const r = c.getBoundingClientRect();
      const g = gl.getBoundingClientRect();
      const k = gl.width / g.width;
      copy.width = Math.max(1, Math.round(r.width * k));
      copy.height = Math.max(1, Math.round(r.height * k));
      src = gl;
      sx = from === "nothing" ? gl.width + 16 : Math.round((r.left - g.left) * k);
      sy = Math.round((r.top - g.top) * k);
    } else {
      copy.width = c.width;
      copy.height = c.height;
      if (from === "nothing") src = Object.assign(document.createElement("canvas"), { width: c.width, height: c.height });
    }
    if (from === "shade") {
      src = Object.assign(document.createElement("canvas"), { width: copy.width, height: copy.height });
      sx = sy = 0;
      const shade = src.getContext("2d")!;
      shade.fillStyle = "rgb(7, 13, 9)";
      shade.fillRect(0, 0, src.width, src.height);
    }
    const ctx = copy.getContext("2d")!;
    ctx.fillStyle = "#06080b";
    ctx.fillRect(0, 0, copy.width, copy.height);
    ctx.drawImage(src, sx, sy, copy.width, copy.height, 0, 0, copy.width, copy.height);
    const d = ctx.getImageData(0, 0, copy.width, copy.height).data;
    let drawn = 0;
    const colours = new Set<number>();
    for (let i = 0; i < d.length; i += 4) {
      if (d[i + 3] !== 0 && (d[i] !== 6 || d[i + 1] !== 8 || d[i + 2] !== 11)) drawn++;
      if (i % 64 === 0) colours.add((d[i]! << 16) | (d[i + 1]! << 8) | d[i + 2]!);
    }
    return { share: drawn / (d.length / 4), colours: colours.size };
  }, from);
}

const stageNow = (page: Page) => page.evaluate(() => window.__minecraft!.stage());
const renderer = (page: Page) => page.getByTestId("mc-layer").getAttribute("data-renderer");

/** The driven bot on a tile, as the page's own view socket last heard it. */
async function drivenBot(page: Page, id: string): Promise<{ x: number; z: number; yaw: number } | null> {
  const t = (await tilesNow(page))[id];
  return t?.players.find((p) => p.driven) ?? null;
}

const isPhone = (info: TestInfo) => info.project.name === "phone";

test.describe.configure({ mode: "serial" });

test.beforeEach(async () => {
  await admin("/mock/minecraft", { release_all: true });
  await expect.poll(async () => (await mockMc()).tiles.every((t) => t.phase === "running" && t.borrowed === null), { timeout: 15_000 }).toBe(true);
});

test("each tile draws its world from its own view socket, and says its slot, ticks per second and time to first chunk", async ({ page }, info) => {
  await openMinecraft(page);
  const v = await view(page);
  expect(v.title).toBe("Minecraft");
  // where nothing is drawn the sampling reads no picture, so a share below is a picture's
  expect(await drawnShare(page, SLOTS[0]!, "nothing")).toEqual({ share: 0, colours: 1 });
  // and a picture as dark as leaves in the shade is a picture
  expect(await drawnShare(page, SLOTS[0]!, "shade")).toEqual({ share: 1, colours: 1 });
  for (const slot of SLOTS) {
    // the world is drawn, in many colours, over nearly the whole tile
    await expect.poll(async () => (await drawnShare(page, slot)).share, { message: slot }).toBeGreaterThan(0.9);
    expect((await drawnShare(page, slot)).colours, slot).toBeGreaterThan(8);
    await expect(page.getByTestId(`mc-slot-${slot}`)).toHaveText(slot);
    await expect(page.getByTestId(`mc-tps-${slot}`)).toHaveText(/^\d+\.\d TPS$/);
    await expect(page.getByTestId(`mc-up-in-${slot}`)).toHaveText(/^Up in \d+\.\d\d s$/);
    await expect(page.getByTestId(`mc-tile-${slot}`)).toBeInViewport();
    for (const b of ["reset", "fork", "take"]) await expect(page.getByTestId(`mc-${b}-${slot}`)).toBeEnabled();
  }
  // each square, and the page does not scroll sideways
  for (const c of v.cards) expect(c.box!.w).toBeCloseTo(c.box!.h, 5);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  // three bots on every tile
  for (const t of Object.values(await tilesNow(page))) expect(t.players.filter((p) => p.name.startsWith("fcvm_bot"))).toHaveLength(3);
  // the header
  await expect(page.getByTestId("mc-up")).toHaveText("4 of 4 up");
  await expect(page.getByTestId("mc-median")).toHaveText(/^median restore \d+\.\d\d s$/);
  await expect(page.getByTestId("mc-slowest")).toHaveText(/^slowest \d+\.\d\d s$/);
  // nothing happened: nothing is said
  await expect(page.getByTestId("mc-event")).toHaveCount(0);
  await expect(page.getByTestId("mc-stats")).not.toContainText("not used yet");
  // Join, in the row: the version, one server's address to copy, and the server software; Escape and a press elsewhere close it
  await expect(page.getByTestId("mc-join-panel")).toHaveCount(0);
  await page.getByTestId("mc-join").click();
  await expect(page.getByTestId("mc-join-address")).toHaveText("mc-1.mc.example.test:25565");
  await expect(page.getByTestId("mc-join-panel")).toContainText("Join with Java Edition 26.3:");
  await expect(page.getByTestId("mc-server")).toHaveText(SERVER);
  await expect(page.getByTestId("mc-join-panel")).toBeInViewport({ ratio: 1 });
  // and all of it is on top: a press on it is not one on a server. The desktop window is narrowed so the tiles
  // reach under it; on a phone the machine line keeps them below it.
  const size = page.viewportSize()!;
  if (!isPhone(info)) await page.setViewportSize({ width: 720, height: 900 });
  await page.waitForTimeout(200);
  const over = await page.getByTestId("mc-join-panel").evaluate((el) => {
    const r = el.getBoundingClientRect();
    const tiles = [...document.querySelectorAll(".mc-tile")].map((t) => t.getBoundingClientRect());
    const at = [0.05, 0.35, 0.65, 0.95].flatMap((x) => [0.1, 0.5, 0.9].map((y) => [r.x + x * r.width, r.y + y * r.height] as const));
    return { tile: at.some(([x, y]) => tiles.some((t) => x > t.left && x < t.right && y > t.top && y < t.bottom)), covered: at.filter(([x, y]) => !el.contains(document.elementFromPoint(x, y))).length };
  });
  expect(over.covered).toBe(0);
  if (!isPhone(info)) expect(over.tile).toBe(true);
  await page.setViewportSize(size);
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("mc-join-panel")).toHaveCount(0);
  await expect(page.getByTestId("mc-join")).toBeFocused();
  await page.getByTestId("mc-join").click();
  await page.locator("footer h1").click({ force: true });
  await expect(page.getByTestId("mc-join-panel")).toHaveCount(0);
  // a server's own address is said where it is the one looked at, not under every tile
  await expect(page.getByTestId("mc-join-mc-2")).toHaveCount(0);
  // a tile's buttons: under the pointer or the keyboard's focus, and always for a finger
  const shown = () => page.getByTestId("mc-actions-mc-2").evaluate((el) => getComputedStyle(el).opacity);
  if (isPhone(info)) expect(await shown()).toBe("1");
  else {
    await page.mouse.move(2, 2);
    await expect.poll(shown).toBe("0");
    await page.getByTestId("mc-canvas-mc-2").hover();
    await expect.poll(shown).toBe("1");
    await page.mouse.move(2, 2);
    await expect.poll(shown).toBe("0");
    await page.getByTestId("mc-canvas-mc-2").focus();
    await page.keyboard.press("Tab");
    await expect(page.getByTestId("mc-reset-mc-2")).toBeFocused();
    await expect.poll(shown).toBe("1");
  }
  // the tab says which mode it is, and a mode that is not one keeps the wall's title
  await expect(page).toHaveTitle("Minecraft");
  const other = await page.context().newPage();
  await other.goto("/?mode=constructor");
  await expect(other).toHaveTitle("Every GPU, live");
  await other.close();
  await expect(page.getByTestId("mc-panel")).toHaveCount(0);
  const dir = process.env.FLEET_SCREENSHOT_DIR;
  if (dir) await page.screenshot({ path: `${dir}/minecraft-${isPhone(info) ? "phone" : "desktop"}.png` });
});

test("the wall has no servers in it, and the mode switch reaches Minecraft and back", async ({ page }) => {
  await page.goto("/?debug=1");
  await page.waitForFunction(() => window.__fleet !== undefined);
  await expect(page.getByTestId("minecraft")).toHaveCount(0);
  const ids = await page.evaluate(() => window.__fleet!.view().tiles.map((t) => t.id));
  expect(ids.some((id) => id.startsWith("mc"))).toBe(false);
  await expect(page.getByTestId("mode-minecraft")).toHaveAttribute("href", "/?debug=1&mode=minecraft");
  await page.getByTestId("mode-minecraft").click();
  await page.waitForFunction(() => window.__minecraft !== undefined);
  await expect(page.getByTestId("mode-minecraft")).toHaveAttribute("aria-current", "page");
  await page.getByTestId("mode-wall").click();
  await page.waitForFunction(() => window.__fleet !== undefined);
  await expect(page).toHaveURL(/\/\?debug=1$/);
});

test("Reset throws a server away: dark with a running timer, then back with a new Up in and its world drawn again", async ({ page }) => {
  await openMinecraft(page);
  await page.getByTestId("mc-reset-mc-2").click();
  await expect(page.getByTestId("mc-dark-mc-2")).toBeVisible();
  await expect(page.getByTestId("mc-timer-mc-2")).toHaveText(/^Restoring \d+\.\d s$/);
  await expect(page.getByTestId("mc-tps-mc-2")).toHaveText("-- TPS");
  await expect(page.getByTestId("mc-dark-mc-1")).toHaveCount(0);
  expect((await mockMc()).tiles[1]!.last_relaunch.by).toMatch(/^viewer:/);
  await expect(page.getByTestId("mc-tile-mc-2")).toHaveAttribute("data-phase", "live", { timeout: 15_000 });
  expect(seconds(await page.getByTestId("mc-up-in-mc-2").textContent())).toBeGreaterThanOrEqual(1.9);
  // the page opened a new socket to the new launch and drew its world
  await expect.poll(async () => (await tilesNow(page))["mc:2"]?.worldSeq ?? null, { timeout: 10_000 }).not.toBeNull();
  await expect.poll(async () => (await drawnShare(page, "mc-2")).share).toBeGreaterThan(0.9);
  await expect(page.getByTestId("mc-tps-mc-2")).toHaveText(/^\d+\.\d TPS$/);
  // a second reset at once is refused with the coordinator's reason
  await page.getByTestId("mc-reset-mc-3").click();
  await page.getByTestId("mc-reset-mc-4").click();
  await expect(page.getByTestId("mc-notice")).toHaveText("one reset per 2 s per client");
  await expect(page.getByTestId("mc-tile-mc-3")).toHaveAttribute("data-phase", "live", { timeout: 15_000 });
});

test("Fork copies a running server into the next one: the copy says Forked from, and the line of facts gives the fork's times for a while", async ({ page }) => {
  await openMinecraft(page);
  await page.getByTestId("mc-fork-mc-3").click();
  await expect(page.getByTestId("mc-timer-mc-4")).toHaveText(/^Forking \d+\.\d s$/);
  // the source keeps running
  await expect(page.getByTestId("mc-dark-mc-3")).toHaveCount(0);
  await expect(page.getByTestId("mc-tile-mc-4")).toHaveAttribute("data-phase", "live", { timeout: 15_000 });
  await expect(page.getByTestId("mc-forked-mc-4")).toHaveText(/^Forked from mc-3 in \d+\.\d\d s/);
  expect(seconds(await page.getByTestId("mc-forked-mc-4").textContent())).toBeGreaterThanOrEqual(2.5);
  await expect(page.getByTestId("mc-event")).toHaveText(/^mc-3 forked to mc-4 in \d+\.\d\d s \(snapshot 0\.60 s, restore \d+\.\d\d s\)$/);
  expect((await mockMc()).tiles[3]).toMatchObject({ forked_from: "mc-3", last_relaunch: { by: "fork:mc-3" } });
  await expect.poll(async () => (await drawnShare(page, "mc-4")).share, { timeout: 10_000 }).toBeGreaterThan(0.9);
  // one fork per 10 s per client
  await page.getByTestId("mc-fork-mc-1").click();
  await expect(page.getByTestId("mc-notice")).toHaveText("one fork per 10 s per client");
  // an event, not a record: the line goes, and the copy keeps its label
  await expect(page.getByTestId("mc-event")).toHaveCount(0, { timeout: 20_000 });
  await expect(page.getByTestId("mc-forked-mc-4")).toBeVisible();
});

test("taking a server over drives its first bot: a key moves it, the panel times the first change, and giving it back resets the server", async ({ page }, info) => {
  await openMinecraft(page);
  await page.getByTestId("mc-take-mc-2").click();
  const panel = page.getByTestId("mc-panel");
  await expect(panel).toBeVisible();
  await expect(page.getByTestId("mc-panel-title")).toHaveText("mc-2");
  await expect(page.getByTestId("mc-countdown")).toHaveText(/^Returns in \d+ s$/);
  await expect(page.getByTestId("mc-first-change")).toHaveText(/^Press a key/);
  await expect(page.getByTestId("mc-caption-mc-2")).toHaveAttribute("data-mine", "true");
  await expect(page.getByTestId("mc-waiting")).toHaveCount(0);
  const session = (await mockMc()).tiles[1]!.borrowed!.session;
  // the page's view socket marks the driven bot once the tile has a driver
  await expect.poll(async () => drivenBot(page, "mc:2")).not.toBeNull();
  const start = (await drivenBot(page, "mc:2"))!;
  if (isPhone(info)) {
    // a touch layout drives from the on-screen buttons: hold Forward
    await expect(page.getByTestId("mc-pad")).toBeVisible();
    const fwd = page.getByTestId("mc-pad-forward");
    await fwd.dispatchEvent("pointerdown", { pointerId: 1, pointerType: "touch", isPrimary: true });
    await expect.poll(async () => { const b = await drivenBot(page, "mc:2"); return Math.hypot(b!.x - start.x, b!.z - start.z); }, { timeout: 5000 }).toBeGreaterThan(1);
    await fwd.dispatchEvent("pointerup", { pointerId: 1, pointerType: "touch", isPrimary: true });
  } else {
    await expect(page.getByTestId("mc-pad")).toHaveCount(0);
    await page.keyboard.down("KeyW");
    await expect.poll(async () => { const b = await drivenBot(page, "mc:2"); return Math.hypot(b!.x - start.x, b!.z - start.z); }, { timeout: 5000 }).toBeGreaterThan(1);
    await page.keyboard.up("KeyW");
  }
  await expect(page.getByTestId("mc-first-change")).toHaveText(/^Key to first change: last \d+ ms, median \d+ ms \(1 key\)$/);
  const dir = process.env.FLEET_SCREENSHOT_DIR;
  if (dir) await page.screenshot({ path: `${dir}/minecraft-take-over-${isPhone(info) ? "phone" : "desktop"}.png` });
  const ms = Number(/last (\d+) ms/.exec((await page.getByTestId("mc-first-change").textContent())!)![1]);
  expect(ms).toBeGreaterThan(0);
  expect(ms).toBeLessThan(2000);
  // the bot stops when the key is up
  await page.waitForTimeout(300);
  const stopped = (await drivenBot(page, "mc:2"))!;
  await page.waitForTimeout(400);
  const still = (await drivenBot(page, "mc:2"))!;
  expect([still.x, still.z]).toEqual([stopped.x, stopped.z]);
  // turning: the arrows on a keyboard, the turn button on a phone
  if (isPhone(info)) {
    const turn = page.getByTestId("mc-pad-turn_right");
    await turn.dispatchEvent("pointerdown", { pointerId: 2, pointerType: "touch", isPrimary: true });
    await expect.poll(async () => Math.abs((await drivenBot(page, "mc:2"))!.yaw - still.yaw), { timeout: 5000 }).toBeGreaterThan(10);
    await turn.dispatchEvent("pointerup", { pointerId: 2, pointerType: "touch", isPrimary: true });
  } else {
    await page.keyboard.down("ArrowRight");
    await expect.poll(async () => Math.abs((await drivenBot(page, "mc:2"))!.yaw - still.yaw), { timeout: 5000 }).toBeGreaterThan(10);
    await page.keyboard.up("ArrowRight");
  }
  // every drive message reached mc-2 from this viewer and was accepted, with only the contract's fields
  const drives = (await record()).drives;
  expect(drives.length).toBeGreaterThan(2);
  for (const d of drives) {
    expect(d, JSON.stringify(d)).toMatchObject({ slot: "mc-2", ok: true });
    expect(Object.keys(d.msg).sort()).toEqual(["action", "keys", "pitch", "seq", "type", "yaw"]);
  }
  const seqs = drives.map((d) => d.msg["seq"] as number);
  expect(seqs).toEqual([...seqs].sort((a, b) => a - b));
  // give it back: Escape on a keyboard, the button (above the part of the panel that scrolls) on a phone
  await expect(panel.locator(".win-sheet-body").getByTestId("mc-give-back")).toHaveCount(0);
  await expect(page.getByTestId("mc-give-back")).toBeInViewport({ ratio: 1 });
  if (process.env.FLEET_SCREENSHOT_DIR) await page.screenshot({ path: `${process.env.FLEET_SCREENSHOT_DIR}/mc-back-${page.viewportSize()!.width}.png` });
  if (isPhone(info)) await page.getByTestId("mc-give-back").click();
  else await page.keyboard.press("Escape");
  await expect(panel).toHaveCount(0);
  await expect.poll(async () => (await mockMc()).tiles[1]!.borrowed).toBeNull();
  expect((await mockMc()).tiles[1]!.last_relaunch.by).toBe(`return:${session}`);
  await expect(page.getByTestId("mc-tile-mc-2")).toHaveAttribute("data-phase", "live", { timeout: 15_000 });
});

test("a viewer with no IPv6 reaches every server over its IPv4 name: the worlds draw and a take-over drives; with IPv6, the tile's own name", async ({ page }) => {
  const family = () => page.evaluate(() => window.__minecraft!.client.getState().net.family);
  const hosts = async () => new Set(Object.values(await tilesNow(page)).map((t) => new URL(t.url).hostname));
  await admin("/mock/fault", { ipv6_down: true });
  try {
    await openMinecraft(page);
    expect(await family()).toBe("v4");
    expect(await hosts()).toEqual(new Set(["127.0.0.1"]));
    for (const slot of SLOTS) {
      await expect.poll(async () => (await drawnShare(page, slot)).share, { message: slot }).toBeGreaterThan(0.9);
      await expect(page.getByTestId(`mc-tps-${slot}`)).toHaveText(/^\d+\.\d TPS$/);
    }
    await page.getByTestId("mc-take-mc-3").click();
    await expect(page.getByTestId("mc-panel")).toBeVisible();
    await expect.poll(async () => drivenBot(page, "mc:3")).not.toBeNull();
    const start = (await drivenBot(page, "mc:3"))!;
    if (await page.getByTestId("mc-pad").count()) {
      const fwd = page.getByTestId("mc-pad-forward");
      await fwd.dispatchEvent("pointerdown", { pointerId: 1, pointerType: "touch", isPrimary: true });
      await expect.poll(async () => { const b = await drivenBot(page, "mc:3"); return Math.hypot(b!.x - start.x, b!.z - start.z); }, { timeout: 5000 }).toBeGreaterThan(1);
      await fwd.dispatchEvent("pointerup", { pointerId: 1, pointerType: "touch", isPrimary: true });
    } else {
      await page.keyboard.down("KeyW");
      await expect.poll(async () => { const b = await drivenBot(page, "mc:3"); return Math.hypot(b!.x - start.x, b!.z - start.z); }, { timeout: 5000 }).toBeGreaterThan(1);
      await page.keyboard.up("KeyW");
    }
    await expect(page.getByTestId("mc-first-change")).toHaveText(/^Key to first change: last \d+ ms, median \d+ ms \(1 key\)$/);
    await page.getByTestId("mc-give-back").click();
    await expect(page.getByTestId("mc-panel")).toHaveCount(0);
  } finally {
    await admin("/mock/fault", { ipv6_down: false });
  }
  // A new page load probes again: IPv6 works now, so every server is reached by its own name.
  await openMinecraft(page);
  expect(await family()).toBe("v6");
  expect(await hosts()).toEqual(new Set(["localhost"]));
});

test("a server whose view cannot be reached says so on its tile with a Retry, cannot be taken over, and draws once it can be reached", async ({ page }) => {
  await admin("/mock/fault", { minecraft_down: true });
  try {
    await page.goto("/?mode=minecraft&debug=1");
    await page.waitForFunction(() => window.__minecraft !== undefined);
    for (const slot of SLOTS) {
      await expect(page.getByTestId(`mc-stream-${slot}`)).toContainText(`Cannot reach ${slot}'s view. Trying again.`, { timeout: 10_000 });
      await expect(page.getByTestId(`mc-stream-retry-${slot}`)).toBeVisible();

      await expect(page.getByTestId(`mc-take-${slot}`)).toBeDisabled();
    }
    // The browser's own accessibility tree holds each Retry and each message: inside an element
    // with role img they would be presentational, and a screen reader would hear only the label.
    const cdp = await page.context().newCDPSession(page);
    const { nodes } = (await cdp.send("Accessibility.getFullAXTree")) as { nodes: { ignored: boolean; role?: { value: string }; name?: { value: string } }[] };
    const exposed = nodes.filter((n) => !n.ignored);
    expect(exposed.filter((n) => n.role?.value === "button" && n.name?.value === "Retry")).toHaveLength(SLOTS.length);
    for (const slot of SLOTS) expect(exposed.some((n) => n.role?.value === "StaticText" && n.name?.value === `Cannot reach ${slot}'s view. Trying again.`), slot).toBe(true);
  } finally {
    await admin("/mock/fault", { minecraft_down: false });
  }
  // The view is back by Retry or by the page's own next try, whichever comes first. The page's
  // try takes the Retry button away, and a click that had found the button then waited for it
  // until the test's own deadline: so Retry is clicked only while it is there, in short tries.
  await expect(async () => {
    const retry = page.getByTestId("mc-stream-retry-mc-1");
    if ((await retry.count()) > 0) await retry.click({ timeout: 1000 });
    await expect(page.getByTestId("mc-stream-mc-1")).toHaveCount(0, { timeout: 1000 });
  }).toPass({ timeout: 15_000 });
  await expect.poll(async () => (await drawnShare(page, "mc-1")).share, { timeout: 10_000 }).toBeGreaterThan(0.9);
  await expect(page.getByTestId("mc-take-mc-1")).toBeEnabled();
});

test("a handshake that never answers is given up after the deadline, and Retry starts a fresh one at once", async ({ page }) => {
  // Every view socket the page constructs, by server: what the page controls. When the browser
  // sends a socket's handshake is its own business. Chromium sends one at a time to an address
  // and port, and after failed connects holds a new one back: 21 ms after 8 failures, 313 ms
  // after 12, and 1 to 5 s past 16 (measured), which is as long as the page's own deadline.
  await page.addInitScript(() => {
    const made: string[] = [];
    (window as unknown as { __viewSockets: string[] }).__viewSockets = made;
    const Real = window.WebSocket;
    window.WebSocket = class extends Real {
      constructor(url: string | URL, protocols?: string | string[]) {
        super(url, protocols);
        const m = /\/(mc-\d+)\/view/.exec(String(url));
        if (m) made.push(m[1]!);
      }
    };
  });
  const made = (slot?: string) => page.evaluate((s) => (window as unknown as { __viewSockets: string[] }).__viewSockets.filter((w) => s === undefined || w === s).length, slot);
  // The page comes up with every view connected, so the fault's failures are the tiles' own
  // and few. (Loaded under the fault, the page's address-family probe alone fails 18 connects
  // before the first tile tries, and Chromium's hold-back then decides the test.)
  await openMinecraft(page);
  const healthy = await made();
  await admin("/mock/fault", { minecraft_hang: true });
  try {
    // the open sockets are dropped, and every handshake after that is left unanswered
    await admin("/mock/fault", { minecraft_down: true });
    await admin("/mock/fault", { minecraft_down: false });
    // given up at the connect deadline, not left connecting for ever
    await expect(page.getByTestId("mc-stream-mc-1")).toContainText("Cannot reach mc-1's view. Trying again.", { timeout: 15_000 });
    // Retry starts a fresh attempt at once: a new socket is constructed there and then, and the
    // tile says it is connecting again, without Retry
    const before = await made("mc-1");
    const heldBefore = (await record()).held.filter((s) => s === "mc-1").length;
    await page.getByTestId("mc-stream-retry-mc-1").click();
    await expect.poll(() => made("mc-1"), { timeout: 1000, intervals: [20] }).toBe(before + 1);
    await expect(page.getByTestId("mc-stream-mc-1")).toContainText("Connecting to mc-1.", { timeout: 1000 });
    await expect(page.getByTestId("mc-stream-retry-mc-1")).toHaveCount(0);
    // The fault is lifted only once the server holds that fresh handshake, so every run lifts it
    // in the same state: one attempt of mc-1 in flight and unanswered.
    await expect.poll(async () => (await record()).held.filter((s) => s === "mc-1").length).toBe(heldBefore + 1);
    // Each tile has failed once and is on its second try: at most nine failed connects, the
    // test's shape and not its speed, where the browser's hold-back is tens of milliseconds.
    expect((await made()) - healthy).toBeLessThanOrEqual(9);
  } finally {
    await admin("/mock/fault", { minecraft_hang: false });
  }
  // Lifting the fault ends the handshake it held, so the page tries again (0.5 s later) and is
  // answered: the view is back well inside 2 s. A handshake left held would keep it away until
  // the page's 5 s deadline.
  await expect(page.getByTestId("mc-stream-mc-1")).toHaveCount(0, { timeout: 2000 });
  await expect.poll(async () => (await drawnShare(page, "mc-1")).share, { timeout: 5000 }).toBeGreaterThan(0.9);
});

test("the held server is the large view, with the others off the stage, and Give back closes the panel at once", async ({ page }, info) => {
  await openMinecraft(page);
  const small = (await page.getByTestId("mc-tile-mc-2").boundingBox())!;
  await page.getByTestId("mc-take-mc-2").click();
  await expect(page.getByTestId("mc-panel")).toBeVisible();
  const big = (await page.getByTestId("mc-tile-mc-2").boundingBox())!;
  // on a desktop it fills the room beside the panel; on a phone the half of the screen above it
  expect(big.width).toBeGreaterThan((isPhone(info) ? 1.05 : 1.3) * small.width);
  for (const slot of ["mc-1", "mc-3", "mc-4"]) await expect(page.getByTestId(`mc-tile-${slot}`)).toHaveCount(0);
  // the panel does not cover the held view
  const sheet = (await page.getByTestId("mc-panel").boundingBox())!;
  const overlap = !(big.x + big.width <= sheet.x || sheet.x + sheet.width <= big.x || big.y + big.height <= sheet.y || sheet.y + sheet.height <= big.y);
  expect(overlap).toBe(false);
  await page.getByTestId("mc-give-back").click();
  await expect(page.getByTestId("mc-panel")).toHaveCount(0, { timeout: 150 });
  for (const slot of SLOTS) await expect(page.getByTestId(`mc-tile-${slot}`)).toHaveCount(1);
});

test("a place and a dig change the world on the tile, timed to the delta that shows them", async ({ page }, info) => {
  await openMinecraft(page);
  await page.getByTestId("mc-take-mc-1").click();
  await expect(page.getByTestId("mc-panel")).toBeVisible();
  await expect.poll(async () => drivenBot(page, "mc:1")).not.toBeNull();
  // the keyboard's E and Q, or a phone's Place and Break buttons
  const act = async (key: string, input: string) => {
    if (!isPhone(info)) return page.keyboard.press(key);
    const b = page.getByTestId(`mc-pad-${input}`);
    await b.dispatchEvent("pointerdown", { pointerId: 3, pointerType: "touch", isPrimary: true });
    await b.dispatchEvent("pointerup", { pointerId: 3, pointerType: "touch", isPrimary: true });
  };
  await expect.poll(async () => (await drawnShare(page, "mc-1")).share).toBeGreaterThan(0.9);
  await act("KeyE", "place");
  await expect(page.getByTestId("mc-first-change")).toHaveText(/^Key to first change: last \d+ ms, median \d+ ms \(1 key\)$/, { timeout: 5000 });
  await expect.poll(async () => (await drawnShare(page, "mc-1")).share).toBeGreaterThan(0.9);
  await act("KeyQ", "dig");
  await expect(page.getByTestId("mc-first-change")).toHaveText(/\(2 keys\)$/, { timeout: 5000 });
  const actions = (await record()).drives.map((d) => d.msg["action"]).filter((a) => a !== null);
  expect(actions).toEqual(["place", "dig"]);
  await page.getByTestId("mc-give-back").click();
  await expect(page.getByTestId("mc-panel")).toHaveCount(0);
});

test("at reduced detail the view keeps the driving pace while its viewer acts, and a place with nothing in reach says so", async ({ page }, info) => {
  await openMinecraft(page);
  await page.getByTestId("mc-take-mc-1").click();
  await expect(page.getByTestId("mc-panel")).toBeVisible();
  await expect.poll(async () => drivenBot(page, "mc:1")).not.toBeNull();
  const st = (await stageNow(page))!;
  test.skip(!st.software, "this renderer is not the slow one");
  // the last level: one picture a second, one column for sixteen
  await expect.poll(async () => { const s = (await stageNow(page))!; return [s.step, s.everyMs]; }).toEqual([4, 1000]);
  const act = async (key: string, input: string) => {
    if (!isPhone(info)) return page.keyboard.press(key);
    const b = page.getByTestId(`mc-pad-${input}`);
    await b.dispatchEvent("pointerdown", { pointerId: 3, pointerType: "touch", isPrimary: true });
    await b.dispatchEvent("pointerup", { pointerId: 3, pointerType: "touch", isPrimary: true });
  };
  const dir = process.env.FLEET_SCREENSHOT_DIR;
  const shot = async (name: string) => { if (dir) await page.screenshot({ path: `${dir}/minecraft-${name}-${isPhone(info) ? "phone" : "desktop"}.png` }); };
  await shot("before-place");
  await act("KeyE", "place");
  await expect.poll(async () => (await stageNow(page))!.everyMs, { intervals: [20] }).toBe(100);
  await expect(page.getByTestId("mc-first-change")).toHaveText(/\(1 key\)$/);
  await expect(page.getByTestId("mc-missed")).toHaveCount(0);
  // and back to the slow pace once the viewer rests
  await expect.poll(async () => (await stageNow(page))!.everyMs).toBe(1000);
  await shot("placed");
  await admin("/mock/minecraft", { out_of_reach: true });
  try {
    await act("KeyQ", "dig");
    await expect(page.getByTestId("mc-missed")).toHaveText("Nothing in reach to break.");
    await expect(page.getByTestId("mc-first-change")).toHaveText(/\(1 key\)$/);
    await shot("missed");
    // the next key, whatever it is, clears it (sprint is not timed, so the dig below is)
    await act("ShiftLeft", "sprint");
    await expect(page.getByTestId("mc-missed")).toHaveCount(0);
  } finally {
    await admin("/mock/minecraft", { out_of_reach: false });
  }
  await act("KeyQ", "dig");
  await expect(page.getByTestId("mc-missed")).toHaveCount(0);
  await expect(page.getByTestId("mc-first-change")).toHaveText(/\(2 keys\)$/);
});

test("a server lent to another viewer shows no panel and cannot be reset, forked into or taken", async ({ page, browser }) => {
  await openMinecraft(page);
  const other = await viewer(browser);
  await page.getByTestId("mc-take-mc-4").click();
  await expect(page.getByTestId("mc-panel")).toBeVisible();
  await expect(other.getByTestId("mc-panel")).toHaveCount(0);
  await expect(other.getByTestId("mc-lent-mc-4")).toHaveText(/^Lent until \d\d:\d\d:\d\d UTC$/);
  await expect(other.getByTestId("mc-take-mc-4")).toBeDisabled();
  await expect(other.getByTestId("mc-reset-mc-4")).toBeDisabled();
  await expect(other.getByTestId("mc-take-mc-1")).toBeEnabled();
  // the other viewer's keys go nowhere: it holds nothing, so its page sends no drive message
  await other.keyboard.down("KeyW");
  await other.waitForTimeout(400);
  await other.keyboard.up("KeyW");
  expect((await record()).drives.filter((d) => d.ok === false)).toEqual([]);
  await page.getByTestId("mc-give-back").click();
  await expect(other.getByTestId("mc-lent-mc-4")).toHaveCount(0);
  await expect(other.getByTestId("mc-take-mc-4")).toBeEnabled({ timeout: 15_000 });
  await other.context().close();
});

test("the page sends only the four intents and, on a view socket, its admission and drive messages", async ({ page }) => {
  const intents: string[] = [];
  const onView: Record<string, unknown>[] = [];
  page.on("websocket", (ws) =>
    ws.on("framesent", (f) => {
      if (typeof f.payload !== "string") return;
      const m = JSON.parse(f.payload) as Record<string, unknown>;
      if (ws.url().endsWith("/view")) onView.push(m);
      else if (m["type"] === "intent") intents.push(m["name"] as string);
    }),
  );
  await openMinecraft(page);
  await page.getByTestId("mc-take-mc-3").click();
  await expect(page.getByTestId("mc-panel")).toBeVisible();
  await expect.poll(async () => drivenBot(page, "mc:3")).not.toBeNull();
  await page.keyboard.type("say hello");
  await page.keyboard.press("Enter");
  await page.keyboard.press("KeyD");
  await page.getByTestId("mc-give-back").click();
  await expect(page.getByTestId("mc-panel")).toHaveCount(0);
  await page.waitForTimeout(500);
  expect(intents).toEqual(["claim_minecraft", "release_minecraft"]);
  for (const m of onView) {
    const keys = Object.keys(m).sort();
    if (keys.includes("admit")) expect(keys).toEqual(["admit", "blocks"]);
    else {
      expect(keys).toEqual(["action", "keys", "pitch", "seq", "type", "yaw"]);
      for (const k of m["keys"] as string[]) expect(["forward", "back", "left", "right", "jump", "sprint"]).toContain(k);
    }
  }
  expect(onView.filter((m) => "admit" in m).length).toBeGreaterThanOrEqual(4);
  expect((await record()).intents.map((i) => [i.name, i.outcome])).toEqual([["claim_minecraft", "committed"], ["release_minecraft", "committed"]]);
});

test("minecraft: the line under the title and the What is this? control", async ({ page }) => {
  await openMinecraft(page);
  await expectLanding(page, { stage: "mc-stage", phone: false });
  await page.setViewportSize({ width: 360, height: 800 });
  await expectLanding(page, { stage: "mc-stage", phone: true });
});

test("minecraft: Escape closes the About panel and releases nothing under it", async ({ page }, info) => {
  // On a phone the line and its control step aside while something is held (the held view takes the room), so there is no panel to close then.
  test.skip(info.project.name === "phone", "the control is hidden while something is held on a phone");
  const sent: string[] = [];
  page.on("websocket", (ws) => ws.on("framesent", (e) => sent.push(String(e.payload))));
  await openMinecraft(page);
  await page.getByTestId("mc-take-mc-2").click();
  await expect(page.getByTestId("mc-panel")).toBeVisible();
  await page.getByTestId("landing-button").focus();
  await page.keyboard.press("Enter");
  await expect(page.getByTestId("landing-panel")).toBeVisible();
  const before = sent.length;
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("landing-panel")).toHaveCount(0);
  await expect(page.getByTestId("mc-panel"), "the layer under it stays").toBeVisible();
  await page.waitForTimeout(500);
  expect(sent.slice(before).filter((t) => /release_|"close"/.test(t)), "no release or close intent was sent").toEqual([]);
});

test("minecraft: Space on the About panel's Close button closes it and sends no drive input", async ({ page }, info) => {
  test.skip(info.project.name === "phone", "the control is hidden while something is held on a phone");
  const views: Record<string, unknown>[] = [];
  page.on("websocket", (ws) =>
    ws.on("framesent", (e) => {
      if (!ws.url().endsWith("/view") || typeof e.payload !== "string") return;
      views.push(JSON.parse(e.payload) as Record<string, unknown>);
    }),
  );
  await openMinecraft(page);
  await page.getByTestId("mc-take-mc-2").click();
  await expect(page.getByTestId("mc-panel")).toBeVisible();
  await expect.poll(async () => drivenBot(page, "mc:2")).not.toBeNull();
  await page.getByTestId("landing-button").focus();
  await page.keyboard.press("Enter");
  await expect(page.getByTestId("landing-panel")).toBeVisible();
  await page.getByTestId("landing-close").focus();
  const before = views.length;
  await page.keyboard.press("Space");
  await expect(page.getByTestId("landing-panel")).toHaveCount(0);
  // a movement key on the panel goes nowhere either
  await page.getByTestId("landing-button").focus();
  await page.keyboard.press("Enter");
  await expect(page.getByTestId("landing-panel")).toBeVisible();
  await page.keyboard.press("KeyW");
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("landing-panel")).toHaveCount(0);
  await expect(page.getByTestId("mc-panel"), "the held server stays held").toBeVisible();
  const driven = views.slice(before).filter((m) => Array.isArray(m["keys"]) && (m["keys"] as string[]).length > 0);
  expect(driven, "no key reached the game").toEqual([]);
});

test("minecraft: a key held when the About panel opens is let go, and its keyup inside the panel is not needed", async ({ page }, info) => {
  test.skip(info.project.name === "phone", "the control is hidden while something is held on a phone");
  const views: Record<string, unknown>[] = [];
  page.on("websocket", (ws) =>
    ws.on("framesent", (e) => {
      if (!ws.url().endsWith("/view") || typeof e.payload !== "string") return;
      views.push(JSON.parse(e.payload) as Record<string, unknown>);
    }),
  );
  const held = () => page.evaluate(() => window.__minecraft!.driver()?.keys ?? null);
  await openMinecraft(page);
  await page.getByTestId("mc-take-mc-2").click();
  await expect(page.getByTestId("mc-panel")).toBeVisible();
  await expect.poll(async () => drivenBot(page, "mc:2")).not.toBeNull();
  await page.keyboard.down("KeyW");
  await expect.poll(held).toContain("forward");
  await page.getByTestId("landing-button").click();
  await expect(page.getByTestId("landing-panel")).toBeVisible();
  // the page lets go as the panel takes the focus: nothing waits for a keyup it will not get
  await expect.poll(held, { message: "the held set after the panel opened" }).toEqual([]);
  const opened = views.length;
  await page.keyboard.up("KeyW");
  await page.getByTestId("landing-close").click();
  await expect(page.getByTestId("landing-panel")).toHaveCount(0);
  // a later key frame is a definite point after the close: it carries nothing held (the focus returned to the
  // control, which keeps its keys, so it is taken off first for the game to hear E)
  await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
  await page.keyboard.press("KeyE");
  await expect.poll(() => views.slice(opened).some((m) => Array.isArray(m["keys"]) && m["action"] === "place")).toBe(true);
  expect(views.slice(opened).filter((m) => Array.isArray(m["keys"]) && (m["keys"] as string[]).includes("forward")), "no frame after the release carries the key").toEqual([]);
  expect(await held()).toEqual([]);
});

test("minecraft: a key held when the focus moves to the About control is let go", async ({ page }, info) => {
  test.skip(info.project.name === "phone", "the control is hidden while something is held on a phone");
  const held = () => page.evaluate(() => window.__minecraft!.driver()?.keys ?? null);
  await openMinecraft(page);
  await page.getByTestId("mc-take-mc-2").click();
  await expect(page.getByTestId("mc-panel")).toBeVisible();
  await expect.poll(async () => drivenBot(page, "mc:2")).not.toBeNull();
  await page.keyboard.down("KeyW");
  await expect.poll(held).toContain("forward");
  await page.getByTestId("landing-button").focus();
  await expect.poll(held, { message: "the held set after the focus moved to the control" }).toEqual([]);
  await page.keyboard.up("KeyW");
  expect(await held()).toEqual([]);
});

test("minecraft: a tap on the held view with the About panel open only closes the panel", async ({ page }, info) => {
  // On a phone the bottom sheet covers the held view and the pad; the Wall test covers the backdrop there.
  test.skip(isPhone(info), "the sheet covers the held view on a phone");
  await openMinecraft(page);
  await page.getByTestId("mc-take-mc-2").click();
  await expect(page.getByTestId("mc-panel")).toBeVisible();
  const view = page.getByTestId("mc-canvas-mc-2");
  await expect(view).toBeVisible();
  // count the pointer sequence that reaches the held view
  await view.evaluate((el) => {
    const w = window as unknown as { __seen: string[] };
    w.__seen = [];
    for (const t of ["pointerdown", "pointerup", "click"]) el.addEventListener(t, () => w.__seen.push(t));
  });
  const seen = () => page.evaluate(() => (window as unknown as { __seen: string[] }).__seen.length);
  const box = (await view.boundingBox())!;
  const at = { x: box.x + box.width * 0.5, y: box.y + box.height * 0.5 };
  await page.mouse.click(at.x, at.y);
  expect(await seen(), "the control: a click reaches the held view").toBeGreaterThan(0);
  const before = await seen();
  await page.getByTestId("landing-button").focus();
  await page.keyboard.press("Enter");
  await expect(page.getByTestId("landing-panel")).toBeVisible();
  await page.mouse.click(at.x, at.y);
  await expect(page.getByTestId("landing-panel")).toHaveCount(0);
  await page.waitForTimeout(300);
  expect(await seen(), "none of the sequence reached the held view").toBe(before);
});

test("the worlds are drawn in 3D on one WebGL canvas, each tile from its own moving camera, with the bots named", async ({ page }) => {
  await openMinecraft(page);
  expect(await renderer(page)).toBe("3d");
  await expect(page.getByTestId("mc-gl")).toHaveCount(1);
  await expect.poll(async () => (await stageNow(page))!.held).toBe(SLOTS.length);
  const st = (await stageNow(page))!;
  // a renderer that draws on the CPU starts at the guard's last level, and every tile's description says the view is reduced
  if (st.software) {
    expect(st.level).toBeGreaterThan(0);
    for (const slot of SLOTS) await expect(page.getByTestId(`mc-desc-${slot}`)).toHaveText(/, reduced detail$/);
  }
  // a world is its sky, figures and shadows, and up to three draws for each of its sections that show
  // (16 of them, and the one round a driven bot)
  expect(st.calls).toBeGreaterThanOrEqual(SLOTS.length * 4);
  expect(st.calls).toBeLessThanOrEqual(SLOTS.length * (3 + 17 * 3));
  // no two tiles look from the same place
  const eyes = Object.values(st.shots).map((s) => s.eye.map((v) => v.toFixed(1)).join());
  expect(new Set(eyes).size).toBe(SLOTS.length);
  // the camera flies: with the frame-time guard off (this renderer is software), a tile's eye moves
  await page.evaluate(() => window.__minecraft!.setBudget(false));
  await expect(page.getByTestId("mc-note")).toHaveCount(0);
  const eye = async () => (await stageNow(page))!.shots["mc:1"]!.eye.join();
  const first = await eye();
  await expect.poll(eye).not.toBe(first);
  await page.evaluate(() => window.__minecraft!.setBudget(true));
  // a bot that shows is named on its tile's own canvas, over the picture
  await expect
    .poll(
      async () => {
        let named = 0;
        for (const slot of SLOTS) {
          named += await page.getByTestId(`mc-canvas-${slot}`).evaluate((c: HTMLCanvasElement) => {
            const d = c.getContext("2d")!.getImageData(0, 0, c.width, c.height).data;
            for (let i = 3; i < d.length; i += 4) if (d[i]! > 0) return 1;
            return 0;
          });
        }
        return named;
      },
      { timeout: 30_000 },
    )
    .toBeGreaterThan(0);
  // a hidden tab holds nothing on the GPU, and gets it back when it is shown again
  const show = (state: string) =>
    page.evaluate((v) => {
      Object.defineProperty(document, "visibilityState", { configurable: true, get: () => v });
      document.dispatchEvent(new Event("visibilitychange"));
    }, state);
  await show("hidden");
  await expect.poll(async () => (await stageNow(page))!.held).toBe(0);
  await show("visible");
  await expect.poll(async () => (await stageNow(page))!.held).toBe(SLOTS.length);
  const dir = process.env.FLEET_SCREENSHOT_DIR;
  if (dir) await page.screenshot({ path: `${dir}/minecraft-3d-${test.info().project.name}.png` });
});

test("a tile asks for its server's blocks and draws them, and draws a server from before them from its top blocks", async ({ page }) => {
  const firsts = async () => ((await (await fetch(`${COORD}/mock/minecraft-record`)).json()) as { firsts: Record<string, unknown>[] }).firsts;
  try {
    for (const old of [false, true]) {
      await admin("/mock/minecraft", { release_all: true, blocks_off: old });
      await openMinecraft(page);
      expect(await renderer(page)).toBe("3d");
      expect((await firsts()).length).toBeGreaterThanOrEqual(SLOTS.length);
      for (const m of await firsts()) expect(m["blocks"]).toBe(true);
      expect(Object.values(await tilesNow(page)).map((t) => t.blocks)).toEqual(SLOTS.map(() => !old));
      for (const slot of SLOTS) {
        await expect.poll(async () => (await drawnShare(page, slot)).share, { message: `${slot} old ${old}` }).toBeGreaterThan(0.9);
        expect((await drawnShare(page, slot)).colours, slot).toBeGreaterThan(8);
      }
      // and what the bots build goes on arriving, in either form
      const seq = (await tilesNow(page))["mc:1"]!.worldSeq!;
      await expect.poll(async () => (await tilesNow(page))["mc:1"]!.worldSeq!, { timeout: 30_000 }).toBeGreaterThan(seq);
      expect(Object.values(await tilesNow(page)).map((t) => t.errors)).toEqual(SLOTS.map(() => 0));
    }
  } finally {
    await admin("/mock/minecraft", { blocks_off: false });
  }
});

test("a new level of detail is taken by one tile a frame, not by all of them in one", async ({ page }) => {
  await openMinecraft(page);
  await expect.poll(async () => Object.keys((await stageNow(page))?.steps ?? {}).length).toBe(SLOTS.length);
  const [seen, start] = await page.evaluate(async () => {
    const m = window.__minecraft!;
    const steps = () => Object.values(m.stage()!.steps);
    const start = steps()[0]!;
    // the guard off is full detail: every world is meshed again
    m.setBudget(false);
    const seen: { frames: number; done: number }[] = [];
    return new Promise<[{ frames: number; done: number }[], number]>((resolve) => {
      const look = () => {
        const s = m.stage()!;
        const done = steps().filter((x) => x === 1).length;
        if (seen.at(-1)?.frames !== s.frames) seen.push({ frames: s.frames, done });
        if (done === steps().length) resolve([seen, start]);
        else requestAnimationFrame(look);
      };
      look();
    });
  });
  // this renderer is software: it starts at the coarsest step
  expect(start).toBe(4);
  for (const [i, s] of seen.entries()) {
    const was = i === 0 ? { frames: s.frames, done: 0 } : seen[i - 1]!;
    expect(s.done - was.done, JSON.stringify(seen)).toBeLessThanOrEqual(s.frames - was.frames);
  }
  expect(seen.at(-1)!.done).toBe(SLOTS.length);
  await page.evaluate(() => window.__minecraft!.setBudget(true));
});

test("a fork's picture in flight takes a new level of detail before it lands", async ({ page }) => {
  await openMinecraft(page);
  await expect.poll(async () => Object.keys((await stageNow(page))?.steps ?? {}).length).toBe(SLOTS.length);
  await page.getByTestId("mc-fork-mc-3").click();
  // the page itself watches it: the flight lasts under 3 s
  const seen = await page.evaluate(async () => {
    const m = window.__minecraft!;
    const flying = () => Object.entries(m.stage()!.steps).find(([id]) => id.includes(">"))?.[1] ?? null;
    return new Promise<(number | null)[]>((resolve) => {
      const seen: (number | null)[] = [];
      const look = () => {
        const step = flying();
        if (step !== null && seen.length === 0) m.setBudget(false);
        if (seen.length > 0 || step !== null) if (seen.at(-1) !== step || seen.length === 0) seen.push(step);
        if (seen.length > 0 && step === null) resolve(seen);
        else requestAnimationFrame(look);
      };
      look();
    });
  });
  // the coarsest step (this renderer is software), full detail, landed
  expect(seen).toEqual([4, 1, null]);
  await page.evaluate(() => window.__minecraft!.setBudget(true));
});

test("a browser that cannot build the shaders gets the flat map, and its console says what it had against them", async ({ browser }) => {
  const context = await browser.newContext();
  await context.addInitScript(() => {
    WebGL2RenderingContext.prototype.getShaderParameter = () => false;
    WebGL2RenderingContext.prototype.getShaderInfoLog = () => "ERROR: 0:7: no such thing";
  });
  const page = await context.newPage();
  const said: string[] = [];
  page.on("console", (m) => m.type() === "error" && said.push(m.text()));
  await openMinecraft(page);
  expect(await renderer(page)).toBe("flat");
  expect(said.filter((t) => t.includes("Minecraft 3D view"))).toEqual(["Minecraft 3D view: shader: ERROR: 0:7: no such thing"]);
  await context.close();
});

test("a browser with no WebGL2 gets the flat map, and the page says so", async ({ browser }, info) => {
  const context = await browser.newContext(info.project.use);
  await context.addInitScript(() => {
    const real = HTMLCanvasElement.prototype.getContext;
    HTMLCanvasElement.prototype.getContext = function (this: HTMLCanvasElement, kind: string, ...rest: unknown[]) {
      return kind === "webgl2" ? null : (real as (...a: unknown[]) => unknown).call(this, kind, ...rest);
    } as typeof real;
  });
  const page = await context.newPage();
  await openMinecraft(page);
  expect(await renderer(page)).toBe("flat");
  await expect(page.getByTestId("mc-gl")).toHaveCount(0);
  expect(await stageNow(page)).toBeNull();
  // a map from above needs no blocks, and does not ask for them
  expect(Object.values(await tilesNow(page)).map((t) => t.blocks)).toEqual(SLOTS.map(() => false));
  await expect(page.getByTestId("mc-note")).toHaveText("Flat map: no WebGL2 in this browser.");
  expect(await drawnShare(page, SLOTS[0]!, "nothing")).toEqual({ share: 0, colours: 1 });
  for (const slot of SLOTS) {
    await expect(page.getByTestId(`mc-desc-${slot}`)).toHaveText(new RegExp(`^${slot}, running.*, flat map$`));
    // the canvas is a button that says what it does; what it shows is its description
    await expect(page.getByTestId(`mc-canvas-${slot}`)).toHaveAttribute("aria-label", `Open ${slot}`);
    await expect(page.getByTestId(`mc-canvas-${slot}`)).toHaveAttribute("aria-describedby", `mc-desc-${slot}`);
    await expect.poll(async () => (await drawnShare(page, slot)).share, { message: slot }).toBeGreaterThan(0.9);
    expect((await drawnShare(page, slot)).colours, slot).toBeGreaterThan(8);
  }
  await context.close();
});

test("with reduced motion every tile is a still 3D view from behind a bot, drawn again only when its world changes", async ({ browser }, info) => {
  const context = await browser.newContext({ ...info.project.use, reducedMotion: "reduce" });
  const page = await context.newPage();
  await openMinecraft(page);
  expect(await renderer(page)).toBe("3d");
  await expect.poll(async () => Object.keys((await stageNow(page))!.shots).length).toBe(SLOTS.length);
  // the stage's count of frames drawn, with the page's own clock at that moment
  const drawn = () => page.evaluate(() => ({ st: window.__minecraft!.stage()!, at: performance.now() }));
  const { st: a, at: aAt } = await drawn();
  expect(Object.values(a.shots).map((s) => s.kind)).toEqual(SLOTS.map(() => "chase"));
  // every place each tile's camera stands in, at each of the page's ticks
  await page.evaluate(() => {
    const seen: Record<string, string[]> = {};
    (window as unknown as { __eyes: typeof seen }).__eyes = seen;
    const look = () => {
      for (const [id, s] of Object.entries(window.__minecraft!.stage()!.shots)) {
        const at = (seen[id] ??= []);
        if (at.at(-1) !== s.eye.join()) at.push(s.eye.join());
      }
      requestAnimationFrame(look);
    };
    look();
  });
  // the bots move and the page draws them again
  const where = async () => JSON.stringify((await tilesNow(page))["mc:1"]!.players.map((p) => [p.x, p.z]));
  const before = await where();
  await expect.poll(where, { timeout: 30_000 }).not.toBe(before);
  await expect.poll(async () => (await stageNow(page))!.frames).toBeGreaterThan(a.frames);
  // long enough to count frames against time
  await expect.poll(async () => (await drawn()).at - aAt, { timeout: 10_000 }).toBeGreaterThan(3000);
  const { st: b, at: bAt } = await drawn();
  // the camera does not move with its bot: it stands still, for 4 s at least, until the bot has left the picture
  const eyes = await page.evaluate(() => (window as unknown as { __eyes: Record<string, string[]> }).__eyes);
  const most = 2 + Math.floor((bAt - aAt) / 4000);
  for (const id of Object.keys(a.shots)) expect(eyes[id]!.length, id).toBeLessThanOrEqual(most);
  // never more than four frames a second: the frames drawn over the page's own elapsed time
  // (the pacer lets a frame go 4 ms early, so 246 ms apart; one more for a frame at either end)
  expect(b.frames - a.frames).toBeLessThanOrEqual(Math.ceil((bAt - aAt) / 246) + 1);
  expect(b.frames - a.frames).toBeGreaterThan(0);
  for (const slot of SLOTS) expect((await drawnShare(page, slot)).share, slot).toBeGreaterThan(0.9);
  await context.close();
});

test("a fork's picture flies from its source to the copy's tile, and the copy then counts the columns that differ", async ({ page }) => {
  await openMinecraft(page);
  const src = (await page.getByTestId("mc-tile-mc-1").boundingBox())!;
  const dst = (await page.getByTestId("mc-tile-mc-2").boundingBox())!;
  await page.getByTestId("mc-fork-mc-1").click();
  const flight = page.getByTestId("mc-flight-mc-2");
  // the flight lasts as long as the fork (under 3 s here), so the page itself watches it
  const seen = await page.evaluate(async () => {
    const out: { x: number; w: number; text: string; flights: string[] }[] = [];
    const t0 = performance.now();
    while (performance.now() - t0 < 12_000) {
      const el = document.querySelector('[data-testid="mc-flight-mc-2"]');
      if (el) {
        const r = el.getBoundingClientRect();
        out.push({ x: r.x, w: r.width, text: el.textContent ?? "", flights: window.__minecraft!.stage()!.flights });
      } else if (out.length > 0) break;
      await new Promise((r) => setTimeout(r, 50));
    }
    return out;
  });
  expect(seen.length).toBeGreaterThan(3);
  expect(seen.some((f) => f.text.includes("copy of mc-1") && /Forking \d+\.\d s/.test(f.text))).toBe(true);
  expect(seen.every((f) => f.flights.join() === "mc:2")).toBe(true);
  // on its way: it left the source, is smaller than a tile in mid flight, and moves towards the copy's tile
  expect(seen.some((f) => f.x > src.x + 4 && f.x < dst.x && f.w < src.width * 0.95)).toBe(true);
  expect(seen.at(-1)!.x).toBeGreaterThan(seen[0]!.x);
  await expect(page.getByTestId("mc-tile-mc-2")).toHaveAttribute("data-phase", "live", { timeout: 15_000 });
  await expect(flight).toHaveCount(0);
  expect((await stageNow(page))!.flights).toEqual([]);
  // the copy starts as its source and the two then diverge as their bots build
  await expect(page.getByTestId("mc-diff-mc-2")).toHaveText(/^(same so far|\d+ columns? differs?)$/);
  await expect(page.getByTestId("mc-diff-mc-2")).toHaveText(/^\d+ columns? differs?$/, { timeout: 60_000 });
  await expect(page.getByTestId("mc-desc-mc-2")).toHaveText(/copy of mc-1, \d+ columns? differs?/);
  // resetting the source ends the comparison: it is another world now
  await page.getByTestId("mc-reset-mc-1").click();
  await expect(page.getByTestId("mc-diff-mc-2")).toHaveCount(0);
});

test("a click or Enter opens one server to the whole stage, and Escape or All servers brings the wall back", async ({ page }) => {
  await openMinecraft(page);
  const small = (await page.getByTestId("mc-tile-mc-3").boundingBox())!;
  await page.getByTestId("mc-canvas-mc-3").click();
  await expect(page.getByTestId("mc-close")).toBeVisible();
  // focus goes with the view: to All servers, and back to the tile when the wall returns
  await expect(page.getByTestId("mc-close")).toBeFocused();
  // the opened server says its own address
  await expect(page.getByTestId("mc-join-mc-3")).toHaveText("mc-3.mc.example.test:25565");
  for (const slot of ["mc-1", "mc-2", "mc-4"]) await expect(page.getByTestId(`mc-tile-${slot}`)).toHaveCount(0);
  const big = (await page.getByTestId("mc-tile-mc-3").boundingBox())!;
  expect(big.width).toBeGreaterThan(1.05 * small.width);
  await expect.poll(async () => (await drawnShare(page, "mc-3")).share).toBeGreaterThan(0.9);
  // only the opened world is on the GPU; the others keep their sockets
  await expect.poll(async () => (await stageNow(page))!.held).toBe(1);
  expect(Object.values(await tilesNow(page)).filter((t) => t.open)).toHaveLength(SLOTS.length);
  await page.keyboard.press("Escape");
  for (const slot of SLOTS) await expect(page.getByTestId(`mc-tile-${slot}`)).toHaveCount(1);
  await expect(page.getByTestId("mc-canvas-mc-3")).toBeFocused();
  // A tile that cannot take the focus back (its server is restoring, so its picture is no
  // button) passes it to the first tile that can: it is never left on the page's body.
  await page.keyboard.press("Enter");
  await expect(page.getByTestId("mc-close")).toBeFocused();
  await page.getByTestId("mc-reset-mc-3").click();
  await expect(page.getByTestId("mc-tile-mc-3")).toHaveAttribute("data-phase", "dark");
  await page.getByTestId("mc-close").focus();
  await page.keyboard.press("Enter");
  for (const slot of SLOTS) await expect(page.getByTestId(`mc-tile-${slot}`)).toHaveCount(1);
  await expect(page.getByTestId("mc-tile-mc-3")).toHaveAttribute("data-phase", "dark");
  await expect(page.getByTestId("mc-canvas-mc-1")).toBeFocused();
  await expect(page.getByTestId("mc-tile-mc-3")).toHaveAttribute("data-phase", "live", { timeout: 15_000 });
  await page.getByTestId("mc-canvas-mc-2").focus();
  await page.keyboard.press("Enter");
  await expect(page.getByTestId("mc-tile-mc-1")).toHaveCount(0);
  await page.getByTestId("mc-close").click();
  for (const slot of SLOTS) await expect(page.getByTestId(`mc-tile-${slot}`)).toHaveCount(1);
});

test("a fork in flight ends when its tiles leave the stage or the copy fails, and the tile shows its own timer when nothing flies", async ({ page }) => {
  await openMinecraft(page);
  await page.getByTestId("mc-fork-mc-3").click();
  // while the picture flies, the tile taking the copy shows the flight, not a second timer
  await expect(page.getByTestId("mc-flight-mc-4")).toBeVisible();
  await expect(page.getByTestId("mc-tile-mc-4")).toHaveClass(/\btaking\b/);
  // opening another server takes both tiles off the stage: no frame is left over it
  await page.getByTestId("mc-canvas-mc-1").click();
  await expect(page.getByTestId("mc-close")).toBeVisible();
  await expect(page.locator(".mc-flight")).toHaveCount(0);
  expect((await stageNow(page))!.flights).toEqual([]);
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("mc-tile-mc-4")).toHaveAttribute("data-phase", "live", { timeout: 15_000 });
  await expect(page.locator(".mc-flight")).toHaveCount(0);
});

test("a lost WebGL context gives the flat map and says the 3D view was lost; a restored one brings the 3D view back", async ({ page }) => {
  await openMinecraft(page);
  expect(await renderer(page)).toBe("3d");
  // lose it mid-fork: the flight's frame goes with the view
  await page.getByTestId("mc-fork-mc-1").click();
  await expect(page.getByTestId("mc-flight-mc-2")).toBeVisible();
  await page.getByTestId("mc-gl").evaluate((c: HTMLCanvasElement) => {
    (window as unknown as { __lose: WEBGL_lose_context }).__lose = c.getContext("webgl2")!.getExtension("WEBGL_lose_context")!;
    (window as unknown as { __lose: WEBGL_lose_context }).__lose.loseContext();
  });
  await expect.poll(() => renderer(page)).toBe("flat");
  await expect(page.locator(".mc-flight")).toHaveCount(0);
  await expect(page.getByTestId("mc-note")).toHaveText("3D view lost; showing the flat map.");
  await expect.poll(async () => (await drawnShare(page, "mc-1")).share).toBeGreaterThan(0.9);
  // the tile taking the copy shows its own timer, or the world once it runs: never nothing
  await expect(page.getByTestId("mc-tile-mc-2")).not.toHaveClass(/\btaking\b/);
  // a server reset while the view is lost: its new socket asks for the blocks the view will draw
  expect((await tilesNow(page))["mc:3"]!.worldSeq).not.toBeNull();
  await page.getByTestId("mc-reset-mc-3").click();
  await expect.poll(async () => (await tilesNow(page))["mc:3"]?.worldSeq ?? null).toBeNull();
  await expect.poll(async () => (await tilesNow(page))["mc:3"]?.worldSeq ?? null, { timeout: 15_000 }).not.toBeNull();
  await page.evaluate(() => (window as unknown as { __lose: WEBGL_lose_context }).__lose.restoreContext());
  await expect.poll(() => renderer(page), { timeout: 15_000 }).toBe("3d");
  await expect.poll(async () => (await stageNow(page))?.held ?? 0, { timeout: 15_000 }).toBeGreaterThan(0);
  await expect(page.getByText("3D view lost; showing the flat map.")).toHaveCount(0);
  await expect.poll(async () => (await drawnShare(page, "mc-1")).share).toBeGreaterThan(0.9);
  expect(Object.values(await tilesNow(page)).map((t) => t.blocks)).toEqual(SLOTS.map(() => true));
});

// ---- a fleet of hundreds: the field ----------------------------------------------------------

test.describe("a fleet of hundreds of servers · 1 host", () => {
  /** What a cell's readout says of its picture: how old it is, never that it is live. */
  const PICTURE = "(?:picture not read yet|picture \\d+ s old(?:, \\d+ columns? changed)?)";
  const fieldNow = (page: Page) => page.evaluate(() => window.__minecraft!.view().field);
  const resize = async (servers: number, perHost: number) => {
    await admin("/mock/minecraft", { servers, per_host: perHost, status_off: false });
    await expect.poll(async () => (await mockMc()).tiles.every((t) => t.phase === "running"), { timeout: 15_000 }).toBe(true);
  };
  const openField = async (page: Page, servers: number) => {
    await page.goto("/?mode=minecraft&debug=1");
    await page.waitForFunction(() => window.__minecraft !== undefined);
    await expect(page.getByTestId("mc-field-servers")).toHaveText(`${servers} servers · 1 host`, { timeout: 20_000 });
    await expect(page.getByTestId("mc-field-states")).toHaveText(`${servers} of ${servers} up`, { timeout: 20_000 });
  };

  test.beforeAll(() => resize(512, 512));
  test.afterAll(() => resize(4, 8));

  test("512 servers are 512 cells with real state, six of them drawn in 3D, and only those six hold a view socket open", async ({ page }, info) => {
    await openField(page, 512);
    // the headline: the count, and the density from the host's own readings
    await expect(page.getByTestId("mc-field-density")).toHaveText(/^\d+\.\d\d CPU per server$/);
    await expect(page.getByTestId("mc-field-density")).toHaveAttribute("title", /^\d+\.\d\d CPU per server \(\d+\.\d of 192 CPUs busy\)$/);
    await expect(page.getByTestId("mc-field-density-mem")).toHaveText(/^\d+ MiB per server$/);
    // the count is the largest thing said on the page, and the words fit their room: no line is cut off or laid over another
    const text = await page.locator(".mc-head").evaluate((el) => ({ room: el.clientHeight, need: el.scrollHeight, cut: [...el.querySelectorAll("p")].filter((p) => p.scrollWidth > p.clientWidth + 1).length }));
    expect(text.need).toBeLessThanOrEqual(text.room);
    expect(text.cut).toBe(0);
    const sizes = await page.evaluate(() => {
      const px = (el: Element) => Number.parseFloat(getComputedStyle(el).fontSize);
      return { count: px(document.querySelector('[data-testid="mc-field-servers"]')!), rest: Math.max(...[...document.querySelectorAll("main h1, main p, main a, main button, .mc-field p, .mc-tile *, .mc-caption *")].map(px)) };
    });
    expect(sizes.count).toBeGreaterThan(1.5 * sizes.rest);
    const f = (await fieldNow(page))!;
    expect(f.cells).toHaveLength(512);
    expect(f.cells.every((c) => c.phase === "running" && c.tps !== null && c.tps >= 19.9 && c.players === 3 && c.ageS !== null)).toBe(true);
    // six 3D tiles, each a different server, ringed in the field; six sockets and six worlds on the GPU, not 512
    expect(f.shown).toHaveLength(6);
    await expect(page.locator(".mc-tile")).toHaveCount(6);
    await expect.poll(async () => Object.values(await tilesNow(page)).filter((t) => t.open).length, { timeout: 20_000 }).toBe(6);
    expect(Object.keys(await tilesNow(page))).toHaveLength(6);
    await expect.poll(async () => (await stageNow(page))?.held ?? 0, { timeout: 20_000 }).toBe(6);
    // the field and the tiles share the stage without overlapping, inside the viewport, and the page does not scroll sideways
    // (read in one go: the tiles cut to other servers every few seconds)
    const boxes = await page.evaluate(() => {
      const box = (el: Element) => {
        const r = el.getBoundingClientRect();
        return { x: r.x, y: r.y, w: r.width, h: r.height };
      };
      return { field: box(document.querySelector('[data-testid="mc-field"]')!), tiles: [...document.querySelectorAll(".mc-tile")].map(box) };
    });
    const vp = page.viewportSize()!;
    expect(boxes.tiles).toHaveLength(6);
    expect(boxes.field.x).toBeGreaterThanOrEqual(0);
    expect(boxes.field.x + boxes.field.w).toBeLessThanOrEqual(vp.width + 0.5);
    for (const t of boxes.tiles) {
      expect(t.x >= boxes.field.x + boxes.field.w || t.y >= boxes.field.y + boxes.field.h, JSON.stringify(t)).toBe(true);
      expect(t.x + t.w).toBeLessThanOrEqual(vp.width + 0.5);
      expect(t.w).toBeGreaterThan(60);
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
    // the field is the larger part of the stage, and its cells fill it
    if (!isPhone(info)) {
      expect(boxes.field.w).toBeGreaterThan(0.5 * vp.width);
      expect(f.layout!.cols * f.layout!.rows, "every row is full").toBe(512);
      expect(Math.min(f.layout!.cellW, f.layout!.cellH)).toBeGreaterThan(14);
    }
    // on a laptop every cell is on screen at once; on a phone a cell is never smaller than a finger can pick, and the field scrolls when they do not all fit
    const scroller = page.locator(".mc-field-scroll");
    expect(Math.min(f.layout!.cellW, f.layout!.cellH)).toBeGreaterThanOrEqual(9);
    if (!isPhone(info)) expect(f.layout!.scrolls).toBe(false);
    expect(await scroller.evaluate((el) => el.scrollHeight > el.clientHeight + 1)).toBe(f.layout!.scrolls);
    // the field's own rows fit under the cells: the stepper with what one cell is, and what the marks mean
    const under = await page.evaluate(() => {
      const r = (id: string) => document.querySelector(`[data-testid="${id}"]`)!.getBoundingClientRect();
      const field = r("mc-field");
      return { fieldBottom: field.bottom, legendBottom: r("mc-field-legend").bottom, legendTop: r("mc-field-legend").top, readoutBottom: r("mc-cell-readout").bottom, scrollBottom: document.querySelector(".mc-field-scroll")!.getBoundingClientRect().bottom };
    });
    expect(under.legendBottom).toBeLessThanOrEqual(under.fieldBottom + 0.5);
    expect(under.readoutBottom).toBeLessThanOrEqual(under.legendTop + 0.5);
    expect(under.scrollBottom).toBeLessThanOrEqual(under.legendTop + 0.5);
    await expect(page.getByTestId("mc-field-legend")).toHaveText("slowerwaitingrestoringforkingfailedno reportringed: in 3Dglowing: just up");
    // every word of it is inside its room: none cut at the right edge or pushed below
    const legend = await page.getByTestId("mc-field-legend").evaluate((el) => {
      const box = el.getBoundingClientRect();
      return [...el.children].map((c) => c.getBoundingClientRect()).every((r) => r.left >= box.left - 0.5 && r.right <= box.right + 0.5 && r.bottom <= box.bottom + 0.5);
    });
    expect(legend).toBe(true);
    // one canvas for every cell: a paint draws all 512, and only when something changed
    await expect(page.locator(".mc-field canvas")).toHaveCount(1);
    const a = await page.evaluate(() => window.__minecraft!.field());
    expect(a.cells).toBe(512);
    await expect.poll(async () => (await page.evaluate(() => window.__minecraft!.field())).paints).toBeGreaterThan(a.paints);
    const frames = await page.evaluate(
      () =>
        new Promise<{ paints: number; frames: number }>((done) => {
          const from = window.__minecraft!.field().paints;
          let n = 0;
          const tick = () => (++n < 120 ? requestAnimationFrame(tick) : done({ paints: window.__minecraft!.field().paints - from, frames: n }));
          requestAnimationFrame(tick);
        }),
    );
    // 120 animation frames, a handful of paints (the rows come once a second)
    expect(frames.paints).toBeLessThan(30);
    const dir = process.env.FLEET_SCREENSHOT_DIR;
    if (dir) await page.screenshot({ path: `${dir}/minecraft-field-512-${info.project.name}.png` });
  });

  test("a 3D tile's buttons and caption are whole or not drawn, on a short phone too", async ({ page }, info) => {
    // 2026-12-16, staging at 390x664: every tile was 58 px wide, its buttons read "R", "F", "Ta"
    // over the picture and the caption's third line was cut off.
    const sizes = isPhone(info) ? [page.viewportSize()!, { width: 390, height: 664 }] : [page.viewportSize()!, { width: 720, height: 640 }];
    for (const size of sizes) {
      await page.setViewportSize(size);
      await openField(page, 512);
      await expect(page.locator(".mc-tile")).toHaveCount(6);
      await expect.poll(async () => Object.values(await tilesNow(page)).filter((t) => t.open).length, { timeout: 20_000 }).toBe(6);
      const cut = await page.evaluate(() => {
        const bad: string[] = [];
        for (const tile of document.querySelectorAll<HTMLElement>(".mc-tile")) {
          const box = tile.getBoundingClientRect();
          for (const b of tile.querySelectorAll<HTMLElement>(".buttons .btn")) {
            const r = b.getBoundingClientRect();
            if (b.scrollWidth > b.clientWidth + 1 || r.left < box.left - 0.5 || r.right > box.right + 0.5) bad.push(`${tile.dataset.testid} button "${b.textContent}" is ${Math.round(b.clientWidth)} of ${b.scrollWidth} px`);
          }
        }
        for (const cap of document.querySelectorAll<HTMLElement>(".mc-caption")) {
          const box = cap.getBoundingClientRect();
          for (const c of cap.children) {
            const r = c.getBoundingClientRect();
            if (r.bottom > box.bottom + 0.5 || r.right > box.right + 0.5) bad.push(`${cap.dataset.testid} "${c.textContent}" is outside its caption, ${Math.round(box.width)}x${Math.round(box.height)} px`);
          }
        }
        return bad;
      });
      expect(cut, `${size.width}x${size.height}`).toEqual([]);
      const dir = process.env.FLEET_SCREENSHOT_DIR;
      if (dir) await page.screenshot({ path: `${dir}/minecraft-field-tiles-${size.width}x${size.height}.png` });
    }
  });

  test("a 3D tile's message while its view is not there fits inside the tile, on a short phone too", async ({ page }, info) => {
    // 2026-12-19, staging at 390 px wide: a 58 px tile read "onnectin" over "to mc-35.", both
    // ends of each line cut off by the tile's edge. At 360x600 the tiles are 47 px.
    test.setTimeout(600_000);
    const sizes = isPhone(info)
      ? [page.viewportSize()!, { width: 390, height: 664 }, { width: 360, height: 600 }]
      : [page.viewportSize()!, { width: 720, height: 640 }];
    // What each tile shows: the words a viewer sees (the short form in a small tile, drawn as
    // generated content) and every box of them or of Retry that leaves the tile.
    const look = () =>
      page.evaluate(() => {
        const bad: string[] = [];
        const seen: { tile: string; full: string; shown: string }[] = [];
        for (const tile of document.querySelectorAll<HTMLElement>(".mc-tile")) {
          const box = tile.getBoundingClientRect();
          const inside = (r: DOMRect) => r.left >= box.left - 0.5 && r.right <= box.right + 0.5 && r.top >= box.top - 0.5 && r.bottom <= box.bottom + 0.5;
          const name = tile.dataset.testid!;
          for (const el of tile.querySelectorAll<HTMLElement>(".stream .text, .stream .btn")) {
            const r = el.getBoundingClientRect();
            const range = document.createRange();
            range.selectNodeContents(el);
            const small = box.width < 160 || box.height < 160;
            const after = getComputedStyle(el, "::after").content;
            if (el.classList.contains("text")) {
              const shown = small && el.dataset.short ? el.dataset.short : el.textContent!;
              seen.push({ tile: name, full: el.textContent!, shown });
              // the short form is what is drawn, at a size that can be read
              if (small && !after.startsWith(`"${el.dataset.short}"`)) bad.push(`${name} draws ${after} for "${el.textContent}" in a ${Math.round(box.width)} px tile`);
              if (r.width < 1 || r.height < 1) bad.push(`${name} "${shown}" is drawn ${Math.round(r.width)}x${Math.round(r.height)} px`);
            }
            for (const q of [r, range.getBoundingClientRect()])
              if (!inside(q)) bad.push(`${name} "${el.textContent}" is ${Math.round(q.width)}x${Math.round(q.height)} px in a ${Math.round(box.width)}x${Math.round(box.height)} px tile`);
          }
        }
        return { bad, seen };
      });
    const cut = new Set<string>();
    const shown = new Set<string>();
    const note = async () => {
      const { bad, seen } = await look();
      for (const b of bad) cut.add(b);
      for (const x of seen) shown.add(x.shown.replace(/mc-\d+/, "mc-N"));
      return seen;
    };
    // Nothing on the stage moves by itself, so the six tiles stay the same six servers.
    await page.emulateMedia({ reducedMotion: "reduce" });
    try {
      for (const size of sizes) {
        cut.clear();
        shown.clear();
        // Every handshake is held: each tile says it is connecting. Then the view server is
        // down: each says it cannot reach its view, with a Retry.
        await admin("/mock/fault", { minecraft_down: false, minecraft_hang: true });
        await page.setViewportSize(size);
        await openField(page, 512);
        await expect(page.locator(".mc-tile")).toHaveCount(6);
        const connecting = new Set<string>();
        // a hang guard: after many failed connects Chromium holds a tile's next handshake back for seconds
        await expect
          .poll(
            async () => {
              for (const x of await note()) if (x.full.startsWith("Connecting to ")) connecting.add(x.tile);
              return connecting.size;
            },
            { timeout: 120_000, intervals: [100] },
          )
          .toBe(6);
        await admin("/mock/fault", { minecraft_hang: false, minecraft_down: true });
        await expect
          .poll(
            async () => {
              await note();
              return page.locator(".mc-tile .stream .btn").count();
            },
            { timeout: 120_000, intervals: [100] },
          )
          .toBe(6);
        const failed = await note();
        const at = `${size.width}x${size.height}`;
        expect([...cut], at).toEqual([]);
        const tile = (await page.locator(".mc-tile").first().boundingBox())!;
        const small = tile.width < 160 || tile.height < 160;
        expect([...shown], at).toEqual(expect.arrayContaining(small ? ["Opening", "No view"] : ["Connecting to mc-N.", "Cannot reach mc-N's view. Trying again."]));
        // the whole sentence is what a screen reader reads, in a small tile too
        const cdp = await page.context().newCDPSession(page);
        const { nodes } = (await cdp.send("Accessibility.getFullAXTree")) as { nodes: { ignored: boolean; role?: { value: string }; name?: { value: string } }[] };
        const read = new Set(nodes.filter((n) => !n.ignored && n.role?.value === "StaticText").map((n) => n.name?.value));
        for (const x of failed) expect(read.has(x.full), `${at} ${x.tile}: "${x.full}" read out`).toBe(true);
        expect(read.has("No view"), at).toBe(false);
        await cdp.detach();
        const dir = process.env.FLEET_SCREENSHOT_DIR;
        if (dir) await page.screenshot({ path: `${dir}/minecraft-field-stream-${at}.png` });
      }
    } finally {
      await admin("/mock/fault", { minecraft_hang: false, minecraft_down: false });
    }
  });

  test("a small 3D tile says the whole of 'After the check' while the check is up", async ({ page }, info) => {
    test.skip(!isPhone(info), "a desktop tile has room for the sentence");
    await admin("/mock/turnstile", { sitekey: "example-sitekey" });
    try {
      await page.addInitScript(() => {
        (window as unknown as { turnstile: unknown }).turnstile = { render: () => "w", remove() {} };
      });
      for (const size of [{ width: 390, height: 844 }, { width: 390, height: 664 }, { width: 360, height: 600 }]) {
        await page.setViewportSize(size);
        await openField(page, 512);
        const text = page.locator(".mc-tile .stream .text[data-short='After the check']");
        await expect(text).toHaveCount(6);
        const cut = await text.evaluateAll((els) =>
          els.flatMap((el) => {
            const r = el.getBoundingClientRect();
            const box = el.closest(".mc-tile")!.getBoundingClientRect();
            const inside = r.width > 0 && r.height > 0 && r.left >= box.left && r.right <= box.right && r.top >= box.top && r.bottom <= box.bottom;
            return inside ? [] : [`${Math.round(r.width)}x${Math.round(r.height)} px in a ${Math.round(box.width)}x${Math.round(box.height)} px tile`];
          }),
        );
        expect(cut, `${size.width}x${size.height}`).toEqual([]);
        await page.screenshot({ path: info.outputPath(`check-${size.width}x${size.height}.png`) });
      }
    } finally {
      await admin("/mock/turnstile", { sitekey: null });
    }
  });

  test("a failed server on a tile too narrow for its buttons opens from its tile, and is reset from there", async ({ page }, info) => {
    // A dark tile's picture did not open its server, so a narrow failed tile had no Reset of its own.
    const phone = isPhone(info);
    await page.setViewportSize(phone ? { width: 390, height: 664 } : { width: 720, height: 640 });
    await openField(page, 512);
    const f = (await fieldNow(page))!;
    const k = Array.from({ length: 40 }, (_, j) => j + 17).find((n) => !f.shown.includes(n))!;
    await admin("/mock/minecraft", { failed: [k] });
    try {
      await expect.poll(async () => (await fieldNow(page))!.cells[k - 1]!.phase, { timeout: 10_000 }).toBe("failed");
      const canvas = (await page.getByTestId("mc-field-canvas").boundingBox())!;
      const at = { x: canvas.x + ((k - 1) % f.layout!.cols) * f.layout!.cellW + f.layout!.cellW / 2, y: canvas.y + Math.floor((k - 1) / f.layout!.cols) * f.layout!.cellH + f.layout!.cellH / 2 };
      if (phone) {
        await page.touchscreen.tap(at.x, at.y);
        await page.getByTestId("mc-cell-show").tap();
      } else {
        await page.mouse.click(at.x, at.y);
      }
      const tile = page.getByTestId(`mc-tile-mc-${k}`);
      await expect(tile).toHaveAttribute("data-phase", "dark");
      await expect(page.getByTestId(`mc-actions-mc-${k}`)).toHaveCount(0);
      await page.getByTestId(`mc-canvas-mc-${k}`).click();
      await page.getByTestId(`mc-reset-mc-${k}`).click();
      await expect.poll(async () => (await record()).intents.filter((x) => x.name === "minecraft_reset").at(-1)?.args).toEqual({ slot: `mc-${k}` });
    } finally {
      await admin("/mock/minecraft", { failed: [] });
    }
  });

  test("a cell says what its server is, and picking it brings that server into a 3D tile until it is unpinned", async ({ page }, info) => {
    await openField(page, 512);
    const f = (await fieldNow(page))!;
    const phone = isPhone(info);
    const says = (n: number) => (phone ? new RegExp(`^mc-${n} · running · \\d+\\.\\d TPS · ${PICTURE}$`) : new RegExp(`^mc-${n} · running · \\d+\\.\\d TPS · 3 players · up .+ · restored in \\d+\\.\\d\\d s · ${PICTURE}$`));
    // a server in the first rows that is not in a tile now
    const i = Array.from({ length: 40 }, (_, k) => k).find((k) => !f.shown.includes(k + 1))!;
    const canvas = (await page.getByTestId("mc-field-canvas").boundingBox())!;
    const at = { x: canvas.x + (i % f.layout!.cols) * f.layout!.cellW + f.layout!.cellW / 2, y: canvas.y + Math.floor(i / f.layout!.cols) * f.layout!.cellH + f.layout!.cellH / 2 };
    await expect(page.getByTestId("mc-cell-readout")).toHaveText(phone ? "Tap a square to see which server it is." : "Each square is one server's world from above. Click one to see it in 3D.");
    // nothing is offered for a server nobody has pointed at
    for (const id of ["mc-cell-prev", "mc-cell-next", "mc-cell-show"]) await expect(page.getByTestId(id)).toHaveCount(0);
    await page.mouse.move(at.x, at.y);
    await expect(page.getByTestId("mc-cell-readout")).toHaveText(says(i + 1));
    await expect(page.getByTestId(`mc-tile-mc-${i + 1}`)).toHaveCount(0);
    await page.mouse.click(at.x, at.y);
    await expect(page.getByTestId(`mc-tile-mc-${i + 1}`)).toHaveCount(1);
    const picked = (await fieldNow(page))!;
    expect(picked.shown).toContain(i + 1);
    expect(picked.pinned).toEqual([i + 1]);
    await expect(page.locator(".mc-tile")).toHaveCount(6);
    // its own view socket opens and its world is drawn; its tile has what every tile has, and says it is pinned
    await expect.poll(async () => (await drawnShare(page, `mc-${i + 1}`)).share, { timeout: 20_000 }).toBeGreaterThan(0.9);
    await expect(page.getByTestId(`mc-tps-mc-${i + 1}`)).toHaveText(/^\d+\.\d TPS$/);
    await expect(page.getByTestId(`mc-up-in-mc-${i + 1}`)).toHaveText(/^Up in \d+\.\d\d s$/);
    await expect(page.getByTestId(`mc-unpin-mc-${i + 1}`)).toBeVisible();
    // a tile too narrow for its buttons (a phone's, or a small window's) draws none: its picture opens the server, which has them
    const narrowTile = !(await view(page)).cards.find((c) => c.slot === `mc-${i + 1}`)!.showActions;
    if (narrowTile) {
      await expect(page.getByTestId(`mc-actions-mc-${i + 1}`)).toHaveCount(0);
      await page.getByTestId(`mc-canvas-mc-${i + 1}`).click();
    }
    for (const b of ["reset", "fork"]) await expect(page.getByTestId(`mc-${b}-mc-${i + 1}`)).toBeEnabled();
    // an action names the server itself: Reset on this tile resets this server and no other
    await page.getByTestId(`mc-reset-mc-${i + 1}`).click();
    await expect.poll(async () => (await record()).intents.filter((x) => x.name === "minecraft_reset").at(-1)?.args).toEqual({ slot: `mc-${i + 1}` });
    await expect.poll(async () => (await fieldNow(page))!.cells.filter((c) => c.phase === "restoring").map((c) => c.n), { timeout: 10_000 }).toEqual([i + 1]);
    if (narrowTile) await page.getByTestId("mc-close").click();
    // it stays on its tile through its restore, and is given back to the rotation by Unpin
    await expect(page.getByTestId(`mc-tile-mc-${i + 1}`)).toHaveAttribute("data-phase", "live", { timeout: 20_000 });
    await page.getByTestId(`mc-unpin-mc-${i + 1}`).click();
    await expect(page.getByTestId(`mc-tile-mc-${i + 1}`)).toHaveCount(0, { timeout: 15_000 });
    expect((await fieldNow(page))!.pinned).toEqual([]);
    // A finger: a cell is smaller than a fingertip, so a tap only points. The row under the
    // field says what was hit, steps to the next server either way, and See in 3D picks it.
    if (phone) {
      const now = (await fieldNow(page))!;
      const j = Array.from({ length: 40 }, (_, k) => k).find((k) => k !== i && !now.shown.includes(k + 1) && !now.shown.includes(k + 2))!;
      // the page has scrolled to the tiles by now: find the field again
      await page.getByTestId("mc-field-canvas").scrollIntoViewIfNeeded();
      const c2 = (await page.getByTestId("mc-field-canvas").boundingBox())!;
      await page.touchscreen.tap(c2.x + (j % f.layout!.cols) * f.layout!.cellW + f.layout!.cellW / 2, c2.y + Math.floor(j / f.layout!.cols) * f.layout!.cellH + f.layout!.cellH / 2);
      await expect(page.getByTestId("mc-cell-readout")).toHaveText(says(j + 1));
      await page.waitForTimeout(400);
      await expect(page.getByTestId(`mc-tile-mc-${j + 1}`)).toHaveCount(0);
      // each control is a finger's size
      for (const id of ["mc-cell-prev", "mc-cell-next", "mc-cell-show"]) {
        const b = (await page.getByTestId(id).boundingBox())!;
        expect(Math.min(b.width, b.height), id).toBeGreaterThanOrEqual(40);
      }
      await page.getByTestId("mc-cell-next").tap();
      await expect(page.getByTestId("mc-cell-readout")).toHaveText(says(j + 2));
      await page.getByTestId("mc-cell-prev").tap();
      await expect(page.getByTestId("mc-cell-readout")).toHaveText(says(j + 1));
      await page.getByTestId("mc-cell-show").tap();
      await expect(page.getByTestId(`mc-tile-mc-${j + 1}`)).toHaveCount(1);
      // the same row takes the pick back
      await page.getByTestId("mc-cell-unpin").tap();
      await expect(page.getByTestId(`mc-tile-mc-${j + 1}`)).toHaveCount(0, { timeout: 15_000 });
    }
    // The keyboard: the field takes focus, arrows move (and stay put at an edge), the cursor's
    // cell is scrolled into view, Enter picks.
    await page.getByTestId("mc-field-canvas").focus();
    await page.keyboard.press("ArrowRight");
    await expect(page.getByTestId("mc-cell-readout")).toHaveText(/^mc-\d+ · running/);
    const start = Number(/^mc-(\d+)/.exec((await page.getByTestId("mc-cell-readout").textContent())!)![1]);
    const rows = Math.floor((512 - start) / f.layout!.cols);
    for (let k = 0; k < rows + 3; k++) await page.keyboard.press("ArrowDown");
    // down from the last row it can reach goes nowhere: the same column, `rows` rows on
    await expect(page.getByTestId("mc-cell-readout")).toHaveText(says(start + rows * f.layout!.cols));
    const seen = await page.evaluate(
      ({ row, cell }) => {
        const el = document.querySelector(".mc-field-scroll")!;
        return { top: el.scrollTop, view: el.clientHeight, y: row * cell, cell };
      },
      { row: Math.floor((start - 1 + rows * f.layout!.cols) / f.layout!.cols), cell: f.layout!.cellH },
    );
    expect(seen.y).toBeGreaterThanOrEqual(seen.top);
    expect(seen.y + seen.cell).toBeLessThanOrEqual(seen.top + seen.view + 0.5);
    for (let k = 0; k < rows + 3; k++) await page.keyboard.press("ArrowUp");
    await expect(page.getByTestId("mc-cell-readout")).toHaveText(says(start));
    expect(await page.evaluate(() => document.querySelector(".mc-field-scroll")!.scrollTop)).toBe(0);
    const last = start + rows * f.layout!.cols;
    for (let k = 0; k < rows; k++) await page.keyboard.press("ArrowDown");
    if (!(await fieldNow(page))!.shown.includes(last)) {
      await page.keyboard.press("Enter");
      await expect(page.getByTestId(`mc-tile-mc-${last}`)).toHaveCount(1);
    }
  });

  test("each cell is its server's own world once read, eight sockets at a time, a reset server again, and nothing is read while the tab is hidden", async ({ page }, info) => {
    const views = { open: 0, most: 0 };
    page.on("websocket", (ws) => {
      if (!ws.url().endsWith("/view")) return;
      views.most = Math.max(views.most, ++views.open);
      ws.on("close", () => views.open--);
    });
    await openField(page, 512);
    const sweep = () => page.evaluate(() => window.__minecraft!.sweep()!);
    await expect.poll(async () => (await sweep()).own.length, { timeout: 30_000 }).toBeGreaterThan(20);
    // what their bots built is in their colours, which the ground has nowhere
    const built = () =>
      page.getByTestId("mc-field-canvas").evaluate((c: HTMLCanvasElement) => {
        const d = c.getContext("2d")!.getImageData(0, 0, c.width, c.height).data;
        let [red, blue] = [0, 0];
        for (let k = 0; k < d.length; k += 4) {
          if (d[k]! > 190 && d[k + 1]! < 120 && d[k + 2]! < 120) red++;
          if (d[k + 2]! > 190 && d[k]! < 150 && d[k + 1]! < 150) blue++;
        }
        return Math.min(red, blue);
      });
    await expect.poll(built).toBeGreaterThan(100);
    // pointed at, a cell says how old its picture is
    if (!isPhone(info)) {
      const f = (await fieldNow(page))!;
      const i = (await sweep()).own[0]! - 1;
      const box = (await page.getByTestId("mc-field-canvas").boundingBox())!;
      await page.mouse.move(box.x + ((i % f.layout!.cols) + 0.5) * f.layout!.cellW, box.y + (Math.floor(i / f.layout!.cols) + 0.5) * f.layout!.cellH);
      await expect(page.getByTestId("mc-cell-readout")).toHaveText(new RegExp(`^mc-${i + 1} · .* · picture \\d+ s old, \\d+ columns? changed$`));
    }
    // every server's picture comes, and one that is reset is read again once it is back
    await expect.poll(async () => (await sweep()).own.length, { timeout: 60_000 }).toBeGreaterThan(500);
    // (one read early in the round, whose picture is older than its new launch)
    const n = 40;
    const before = (await sweep()).last[n]!;
    expect(await sweep()).toMatchObject({ failed: 0 });
    await page.evaluate((slot) => void window.__minecraft!.client.act("minecraft_reset", { slot }), `mc-${n}`);
    await expect.poll(async () => (await fieldNow(page))!.cells.find((c) => c.n === n)!.phase, { timeout: 10_000 }).toBe("restoring");
    await expect.poll(async () => (await fieldNow(page))!.cells.find((c) => c.n === n)!.phase, { timeout: 12_000 }).toBe("running");
    await expect.poll(async () => (await sweep()).last[n], { timeout: 12_000 }).toBeGreaterThan(before);
    await expect.poll(async () => (await sweep()).own.includes(n), { timeout: 12_000 }).toBe(true);
    const s = await sweep();
    // the reset cuts a read of that server that is under way; no other read fails
    expect(s.failed === 0 || (s.failed === 1 && s.lastFailed === n), `${s.failed} failed, the last of server ${s.lastFailed}`).toBe(true);
    // the 3D tiles' six and the sweep's eight; a tile's cut may have the old one closing yet
    expect(s.mostOpen).toBeLessThanOrEqual(8);
    expect(views.most).toBeLessThanOrEqual(17);
    // the tab is hidden: what is being read is dropped, and nothing more is
    await page.evaluate(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, get: () => "hidden" });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    const hidden = await sweep();
    expect(hidden.open).toBe(0);
    await page.waitForTimeout(1500);
    expect((await sweep()).opened).toBe(hidden.opened);
    await page.evaluate(() => {
      delete (document as unknown as { visibilityState?: string }).visibilityState;
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await expect.poll(async () => (await sweep()).opened).toBeGreaterThan(hidden.opened);
  });

  test("eight servers are read at once while none of them answers, and the rest as they do", async ({ page }) => {
    let go = () => {};
    const gate = new Promise<void>((done) => (go = done));
    await page.routeWebSocket(/\/view$/, async (ws) => {
      const early: (string | Buffer)[] = [];
      let up: ReturnType<typeof ws.connectToServer> | null = null;
      ws.onMessage((m) => (up ? up.send(m) : void early.push(m)));
      await gate;
      up = ws.connectToServer();
      up.onMessage((m) => ws.send(m));
      for (const m of early) up.send(m);
    });
    await openField(page, 512);
    const sweep = () => page.evaluate(() => window.__minecraft!.sweep()!);
    await expect.poll(async () => (await sweep()).mostOpen, { timeout: 20_000 }).toBe(8);
    expect((await sweep()).read).toBe(0);
    go();
    await expect.poll(async () => (await sweep()).read, { timeout: 30_000 }).toBeGreaterThan(40);
    expect((await sweep()).mostOpen).toBe(8);
  });

  test("a tile whose world is on its way shows its server's square until the 3D view is there", async ({ page }) => {
    // hold every view socket of the server picked below back until the test lets it go
    let go = () => {};
    const gate = new Promise<void>((done) => (go = done));
    await page.routeWebSocket(/\/mc-509\/view$/, async (ws) => {
      const early: (string | Buffer)[] = [];
      let up: ReturnType<typeof ws.connectToServer> | null = null;
      ws.onMessage((m) => (up ? up.send(m) : void early.push(m)));
      await gate;
      up = ws.connectToServer();
      up.onMessage((m) => ws.send(m));
      for (const m of early) up.send(m);
    });
    await openField(page, 512);
    await expect.poll(async () => page.evaluate(() => window.__minecraft!.sweep()!.own.length), { timeout: 20_000 }).toBeGreaterThan(5);
    const f = (await fieldNow(page))!;
    await page.locator(".mc-field-scroll").evaluate((el) => (el.scrollTop = el.scrollHeight));
    const canvas = (await page.getByTestId("mc-field-canvas").boundingBox())!;
    await page.mouse.click(canvas.x + ((508 % f.layout!.cols) + 0.5) * f.layout!.cellW, canvas.y + (Math.floor(508 / f.layout!.cols) + 0.5) * f.layout!.cellH);
    const still = page.getByTestId("mc-still-mc-509");
    await expect(still).toBeVisible();
    // not read yet either: the starting world, faint
    await expect(still).toHaveAttribute("data-shown", "false");
    go();
    await expect(still).toBeHidden({ timeout: 15_000 });
    await expect.poll(async () => (await drawnShare(page, "mc-509")).share, { timeout: 20_000 }).toBeGreaterThan(0.9);
  });

  test("opening a server from a tile holds it until the viewer closes it, and the field is drawn again after", async ({ browser }, info) => {
    // motion reduced: nothing in the field moves by itself, so a field left blank would stay blank
    const context = await browser.newContext({ ...info.project.use, reducedMotion: "reduce" });
    const page = await context.newPage();
    await openField(page, 512);
    const f = (await fieldNow(page))!;
    const n = f.shown[5]!;
    await page.getByTestId(`mc-canvas-mc-${n}`).click();
    await expect(page.getByTestId("mc-close")).toBeVisible();
    await expect(page.getByTestId("mc-field")).toHaveCount(0);
    await expect(page.locator(".mc-tile")).toHaveCount(1);
    await page.getByTestId("mc-close").click();
    await expect(page.getByTestId("mc-field")).toHaveCount(1);
    // every cell is painted on the field's new canvas
    await expect
      .poll(() =>
        page.evaluate(() => {
          const c = document.querySelector<HTMLCanvasElement>('[data-testid="mc-field-canvas"]')!;
          const d = c.getContext("2d")!.getImageData(0, 0, c.width, c.height).data;
          let lit = 0;
          for (let k = 3; k < d.length; k += 4) if (d[k] !== 0) lit++;
          return lit / (d.length / 4);
        }),
      )
      .toBeGreaterThan(0.5);
    await context.close();
  });

  test("an opened server stays open past its tile's turn", async ({ page }) => {
    test.slow();
    await openField(page, 512);
    // the tile whose turn ends first (2 s from the page's start), read and clicked in one step: a
    // turn that ends between the two takes the tile off the wall
    const n = await page.evaluate(() => {
      const shown = window.__minecraft!.view().field!.shown[5]!;
      document.querySelector<HTMLCanvasElement>(`[data-testid="mc-canvas-mc-${shown}"]`)!.click();
      return shown;
    });
    await expect(page.getByTestId("mc-close")).toBeVisible();
    // two whole turns later it is still the one view (a tile's turn is 12 s)
    await page.waitForTimeout(25_000);
    await expect(page.getByTestId("mc-close")).toBeVisible();
    await expect(page.getByTestId(`mc-tile-mc-${n}`)).toHaveCount(1);
    await expect(page.locator(".mc-tile")).toHaveCount(1);
    await page.keyboard.press("Escape");
    await expect(page.getByTestId("mc-field")).toHaveCount(1);
    // and it is still on its tile when the wall returns
    await expect(page.getByTestId(`mc-tile-mc-${n}`)).toHaveCount(1);
  });

  test("Reset all comes back as a wave: the cells flash back, counted with the rate, then how long the whole took, the same on a page opened after", async ({ page, browser }, info) => {
    await openField(page, 512);
    await page.getByTestId("mc-reset-all").click();
    await expect(page.getByTestId("mc-wave")).toHaveText(/^Reset all: \d+ of 512 back · \d+\.\d a second · \d+\.\d s$/, { timeout: 10_000 });
    await expect(page.getByTestId("mc-field-states")).toHaveText(/^\d+ of 512 up · \d+ restoring$/);
    // The tiles keep their servers through it: over the wave's first 5 s at most three tiles cut
    // (one a turn, 2 s apart), where an index into the running servers moved all six every second.
    const cuts = await page.evaluate(
      () =>
        new Promise<number>((done) => {
          let last = window.__minecraft!.view().field!.shown;
          let n = 0;
          const t0 = performance.now();
          const tick = () => {
            const now = window.__minecraft!.view().field!.shown;
            n += now.filter((x, j) => x !== last[j]).length;
            last = now;
            if (performance.now() - t0 < 5000) setTimeout(tick, 100);
            else done(n);
          };
          tick();
        }),
    );
    expect(cuts).toBeLessThanOrEqual(4);
    // the count rises
    const back = async () => Number(/^Reset all: (\d+) of/.exec((await page.getByTestId("mc-wave").textContent()) ?? "")?.[1] ?? "512");
    const early = await back();
    await expect.poll(back, { timeout: 20_000 }).toBeGreaterThan(early);
    await expect(page.getByTestId("mc-wave")).toHaveText(/^Reset all: 512 servers back in \d+ s \(\d+\.\d a second\)$/, { timeout: 60_000 });
    await expect(page.getByTestId("mc-field-states")).toHaveText("512 of 512 up");
    // the time stands still once it is whole
    const said = await page.getByTestId("mc-wave").textContent();
    await page.waitForTimeout(1500);
    await expect(page.getByTestId("mc-wave")).toHaveText(said!);
    // A page opened only now has the coordinator's count and time of the reset, not how long
    // ago it looked: the same line.
    await page.waitForTimeout(4000);
    const context = await browser.newContext({ ...info.project.use });
    const late = await context.newPage();
    await openField(late, 512);
    await expect(late.getByTestId("mc-wave")).toHaveText(said!);
    await context.close();
  });

  test("servers whose host stops reporting are shown as not reported, never as zero or as running", async ({ page }) => {
    await openField(page, 512);
    await admin("/mock/minecraft", { status_off: true });
    try {
      // no count is given for servers nobody reported: never "0 of 512"
      await expect(page.getByTestId("mc-field-states")).toHaveText(/^no report for \d+ s$/, { timeout: 15_000 });
      await expect(page.getByTestId("mc-field-density")).toHaveCount(0);
      await expect(page.getByTestId("mc-field-density-mem")).toHaveCount(0);
      expect((await fieldNow(page))!.cells.every((c) => c.phase === "none" && c.tps === null)).toBe(true);
    } finally {
      await admin("/mock/minecraft", { status_off: false });
    }
    await expect(page.getByTestId("mc-field-states")).toHaveText("512 of 512 up", { timeout: 15_000 });
  });

  test("256 servers fit the same way, in larger cells", async ({ page }, info) => {
    await resize(256, 256);
    try {
      await openField(page, 256);
      const f = (await fieldNow(page))!;
      expect(f.cells).toHaveLength(256);
      await expect(page.locator(".mc-tile")).toHaveCount(6);
      if (!isPhone(info)) expect(f.layout!.scrolls).toBe(false);
      const dir = process.env.FLEET_SCREENSHOT_DIR;
      if (dir) await page.screenshot({ path: `${dir}/minecraft-field-256-${info.project.name}.png` });
    } finally {
      await resize(512, 512);
    }
  });
});

/** How many of the page's servers show their world. */
const worlds = async (page: Page) => Object.values(await tilesNow(page)).filter((t) => t.open && t.worldSeq !== null).length;

test("three tabs, two places: the third says why it is dark, and one press moves the live video there from the visitor's own tab", async ({ browser }) => {
  await admin("/mock/seats", { seats: 2 });
  const mine = await browser.newContext({ viewport: { width: 1024, height: 640 } });
  const colleague = await browser.newContext({ viewport: { width: 1024, height: 640 } });
  try {
    const other = await colleague.newPage();
    await openMinecraft(other);
    const first = await mine.newPage();
    await openMinecraft(first);
    const third = await mine.newPage();
    await third.goto("/?mode=minecraft&debug=1");
    await expect(third.getByTestId("no-video")).toContainText("2 pages on your network are showing live video, the most one network may have. One of them is another tab of yours.");
    await expect(third.getByTestId("mc-stream-mc-1")).toHaveText("No live video in this tab.");
    expect(await third.locator("body").innerText()).not.toMatch(/\bseat/i);
    // someone else behind the same address, with no tab of their own to take from, is offered no button
    const stranger = await (await browser.newContext()).newPage();
    await stranger.goto("/?mode=minecraft&debug=1");
    await expect(stranger.getByTestId("no-video")).toContainText("It starts here by itself as soon as there is room.");
    await expect(stranger.getByTestId("watch-here")).toHaveCount(0);
    await stranger.context().close();

    await third.getByRole("button", { name: "Watch here instead" }).click();
    await expect.poll(() => worlds(third), { timeout: 20_000 }).toBe(SLOTS.length);
    await expect(third.getByTestId("no-video")).toHaveCount(0);
    await expect(first.getByTestId("no-video")).toContainText("You moved the live video to another tab.");
    await expect(first.getByTestId("no-video")).not.toContainText("One of them");
    await expect.poll(() => worlds(first)).toBe(0);
    expect(await worlds(other), "the colleague keeps watching").toBe(SLOTS.length);
    // and back
    await first.getByTestId("watch-here").click();
    await expect.poll(() => worlds(first), { timeout: 20_000 }).toBe(SLOTS.length);
    await expect(third.getByTestId("watch-here")).toBeVisible();
    expect(await worlds(other)).toBe(SLOTS.length);
  } finally {
    await mine.close();
    await colleague.close();
    await admin("/mock/seats", { seats: null });
  }
});

test("tabs opened together for the first time agree on the browser's id", async ({ browser }) => {
  const context = await browser.newContext();
  try {
    const pages = await Promise.all(Array.from({ length: 6 }, () => context.newPage()));
    await Promise.all(pages.map((p) => p.goto("/?mode=minecraft&debug=1")));
    const ids = await Promise.all(pages.map(async (p) => {
      await p.waitForFunction(() => window.__minecraft?.client.getState().connection === "open");
      return p.evaluate(() => window.__minecraft!.client.browser);
    }));
    expect(ids[0]).toMatch(/^[0-9a-f-]{36}$/);
    expect(new Set(ids).size).toBe(1);
  } finally {
    await context.close();
  }
});

test("a hidden tab gives its place back, and the tab that waits for it starts by itself", async ({ context }) => {
  await admin("/mock/seats", { seats: 1 });
  try {
    const first = await context.newPage();
    // headless pages are always visible: this one says what the test sets
    await first.addInitScript(() => {
      let state: DocumentVisibilityState = "visible";
      Object.defineProperty(document, "visibilityState", { get: () => state });
      (window as unknown as { __show(on: boolean): void }).__show = (on) => {
        state = on ? "visible" : "hidden";
        document.dispatchEvent(new Event("visibilitychange"));
      };
    });
    const show = (on: boolean) => first.evaluate((v) => (window as unknown as { __show(on: boolean): void }).__show(v), on);
    await openMinecraft(first);
    const second = await context.newPage();
    await second.goto("/?mode=minecraft&debug=1");
    await expect(second.getByTestId("no-video")).toBeVisible();
    await show(false);
    await expect.poll(() => worlds(second), { timeout: 20_000 }).toBe(SLOTS.length);
    await expect(second.getByTestId("no-video")).toHaveCount(0);
    // the hidden tab's streams close with its place, not once it has been hidden for 45 s
    await expect.poll(() => worlds(first), { timeout: 5_000 }).toBe(0);
  } finally {
    await admin("/mock/seats", { seats: null });
  }
});

test("asleep: the check before a wake covers no Wake card", async ({ page }, info) => {
  const power = async () => ((await mockState()).state as unknown as { fleet: { power: { state: string } } }).fleet.power.state;
  await admin("/mock/turnstile", { sitekey: "example-sitekey" });
  await admin("/mock/power", { sleep: true, hold: true });
  try {
    await page.addInitScript(() => {
      (window as unknown as { turnstile: unknown }).turnstile = { render: () => "w", remove() {} };
    });
    await page.goto("/?mode=minecraft");
    const check = page.locator(".verify-pop");
    await expect(check).toContainText("One check, then the GPUs wake.");
    const card = page.getByTestId("sleep-card");
    await expect(card).toBeAttached();
    await page.screenshot({ path: info.outputPath("check-asleep.png") });
    await expect(card).toBeHidden();
  } finally {
    await admin("/mock/turnstile", { sitekey: null });
    await admin("/mock/power", { wake: true });
    await expect.poll(power, { timeout: 30_000 }).toBe("awake");
  }
});
