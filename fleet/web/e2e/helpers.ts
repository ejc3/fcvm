import { test, expect, type Locator, type Page, type WebSocketRoute } from "@playwright/test";
import { frameCtx, expectedRgb, type PatternScene } from "../mock/pattern.ts";
import { SEAM_STOP, seamPoints, smoothAt } from "../mock/seam-pairs.ts";
import { cameraAt } from "../core/scene.ts";
import type { CaptureResult } from "../app/_wall/worker-msgs.ts";

export const COORD = `http://localhost:${process.env.FLEET_E2E_COORD_PORT}`;

/**
 * Open the wall in a stream mode the viewer has chosen (so the page's own
 * suggestion cannot move it mid-test) and wait until every live region draws
 * at the common t.
 */
export async function openWall(page: Page, minSynced = 15, mode: "direct" | "aggregated" = "direct"): Promise<void> {
  await page.addInitScript((m) => {
    try {
      window.localStorage.setItem("fleet-wall.mode", m);
    } catch {
      // Without storage the page starts direct anyway.
    }
  }, mode);
  await page.goto("/?debug=1");
  await page.waitForFunction(() => window.__fleet !== undefined);
  try {
    await expect
      .poll(async () => page.evaluate(() => window.__fleet!.client.bench?.tilesSynced ?? 0), { timeout: 30_000 })
      .toBeGreaterThanOrEqual(minSynced);
  } catch (e) {
    // Whether the mock kept up: frames it dropped because a render was still in flight, and renders queued.
    const rs = (await (await fetch(`${COORD}/mock/render-stats`)).json()) as { subscribers: number; framesSent: number; framesSkipped: number; renderBacklog: number };
    console.log(`openWall: mock render stats at the timeout ${JSON.stringify(rs)}`);
    throw e;
  }
}

/**
 * A relay's side to the coordinator that asks for whole snapshots, as a page built before patches
 * did, for a test that changes or holds back the state on its way to the page: a patch is only
 * right on top of the snapshot it was made from.
 */
export function wholeSnapshots(ws: WebSocketRoute): WebSocketRoute {
  const server = ws.connectToServer();
  ws.onMessage((m) => server.send(typeof m === "string" ? m.replace('"patches":true', '"patches":false') : m));
  return server;
}

/**
 * Open the Potato page and wait for its ring. The page sets its test hook before the first
 * snapshot arrives, and until that snapshot it has no state and no tiles. With `late`, the
 * coordinator's messages reach the page only after 1.5 s, so a read before the ring is drawn
 * fails every time.
 */
export async function openPotato(page: Page, { late = false } = {}): Promise<void> {
  if (late) {
    await page.routeWebSocket(/.*/, (ws) => {
      const server = ws.connectToServer();
      let held: (string | Buffer)[] | null = [];
      setTimeout(() => {
        for (const m of held!) ws.send(m);
        held = null;
      }, 1500);
      server.onMessage((m) => {
        if (held) held.push(m);
        else ws.send(m);
      });
    });
  }
  await page.goto("/?mode=potato&debug=1");
  await page.waitForFunction(() => window.__potato !== undefined);
  await expect(page.getByTestId("potato-tile")).not.toHaveCount(0);
}

export async function mockState(): Promise<{
  version: number;
  state: Record<string, unknown> & { scene: { words: { text: string }[] } };
  /** The scene as the mock renderers draw it. */
  pattern: PatternScene;
}> {
  const r = await fetch(`${COORD}/mock/state`);
  return (await r.json()) as never;
}

export async function setSkew(tile: string, skew: number): Promise<void> {
  await admin("/mock/fault", { tile, skew });
}

/** The time of day, as the coordinator's director sets it per hold (there is no viewer intent for it). */
export async function setTimeOfDay(v: number): Promise<void> {
  await admin("/mock/schedule", { time_of_day: v });
}

/** A mock admin route: faults, the schedule, Turnstile, going offline. */
export async function admin(path: string, body: unknown): Promise<void> {
  const r = await fetch(`${COORD}${path}`, { method: "POST", body: JSON.stringify(body) });
  expect(r.status, `${path} ${await r.clone().text()}`).toBe(200);
}

/** The mock's state at the moment, typed loosely for tests. */
export async function fleetNow(): Promise<FleetNow> {
  return (await mockState()).state as unknown as FleetNow;
}

export interface FleetNow {
  tiles: { id: string; phase: string; borrowed: { until: number } | null; last_relaunch: { clicked_at: number; first_frame_at: number | null; phases: Record<string, number> } | null }[];
  relaunch_all: { started_at: number; by: string; fcvm_done_at: number | null; ec2_done_at: number | null; ec2_capacity_wait_ms: number } | null;
  scoreboard: { fcvm: { last_ms: number; median_ms: number } | null; ec2: { last_ms: number; median_ms: number; last_capacity_wait_ms: number } | null };
  nudges: { holding: string | null };
  scene: { time_of_day: number };
}

/** Wait until no race runs, so the next test starts at rest. */
export async function raceOver(): Promise<void> {
  await expect.poll(async () => {
    const ra = (await fleetNow()).relaunch_all;
    return ra === null || (ra.fcvm_done_at !== null && ra.ec2_done_at !== null);
  }, { timeout: 40_000 }).toBe(true);
}

export interface SeamReport {
  T: number | null;
  shown: Record<string, string>;
  /** Mean absolute error per tile against the pattern at T, 0..255. */
  perTile: Record<string, number>;
  /** Mean absolute difference across each internal boundary, against the pattern's own, over `n` smooth pairs. */
  boundaries: { a: string; b: string; err: number; n: number }[];
  samples: number;
  /** Every tile drawn live (not dark) with a box: the tiles the seams are between. */
  tiles: string[];
}

/**
 * A capture of a draw in which nothing was part-way through a fade (`fade@` in `shown`): a
 * tile that has just appeared is drawn blended with what is under it for the fade-in's
 * 280 ms, so its pixels are not the picture at T (#1348). Captures again until one is clear.
 */
export async function settledCapture(page: Page, points: { x: number; y: number }[]): Promise<CaptureResult> {
  const deadline = Date.now() + 5_000;
  for (;;) {
    const res = (await page.evaluate((p) => window.__fleet!.client.capture(p), points)) as CaptureResult;
    if (!Object.values(res.shown).some((s) => s.startsWith("fade@")) || Date.now() > deadline) return res;
  }
}

export { SEAM_MIN_PAIRS } from "../mock/seam-pairs.ts";

/**
 * Move the directed camera to the stop the seam check is measured at (SEAM_STOP), and wait until
 * the page draws past its arrival. The check's smooth pairs depend on the picture: at the star
 * field, where an earlier test leaves the camera, 70 of 2801 draws judge no boundary of the
 * bottom-left tile (mock/seam-pairs.ts).
 */
export async function holdSeamCamera(page: Page): Promise<void> {
  await admin("/mock/schedule", { camera_stop: SEAM_STOP.id });
  const arrive = (await mockState()).pattern.camera.at(-1)!.t;
  await expect
    .poll(async () => page.evaluate(async () => (await window.__fleet!.client.capture([])).T ?? 0), { timeout: 20_000, intervals: [250] })
    .toBeGreaterThan(arrive + 0.5);
}

/**
 * Read back pixels on both sides of every boundary between two drawn tiles, in
 * one draw, and compare them with the pattern at that draw's t. The camera must be
 * held on SEAM_STOP (holdSeamCamera).
 */
export async function seamReport(page: Page): Promise<SeamReport> {
  const v = await page.evaluate(() => {
    const view = window.__fleet!.view();
    return { image: view.layout!.image, tiles: view.tiles.map((t) => ({ id: t.id, box: t.box!, dark: t.dark })) };
  });
  const live = v.tiles.filter((t) => !t.dark && t.box);
  const pts = seamPoints(live);
  const res = await settledCapture(page, pts.map(({ x, y }) => ({ x, y })));
  const pattern = (await mockState()).pattern;
  const cam = cameraAt(pattern.camera, res.T!);
  if (cam["x"] !== SEAM_STOP.x || cam["y"] !== SEAM_STOP.y || cam["zoom"] !== SEAM_STOP.zoom) {
    throw new Error(`seamReport: the camera at t ${res.T} is ${JSON.stringify(cam)}, not the ${SEAM_STOP.id} stop the check is measured at; holdSeamCamera first`);
  }
  const f = frameCtx(res.T!, pattern);
  const uv = (x: number, y: number) => ({ u: (x - v.image.x) / v.image.w, v: (y - v.image.y) / v.image.h });
  // Smooth sample pairs: expected and observed colour on each side.
  type Sample = { tile: string; pair: string; e: [number, number, number]; o: [number, number, number] };
  const pairs: [Sample, Sample][] = [];
  for (let i = 0; i < pts.length; i += 2) {
    const p = [pts[i]!, pts[i + 1]!];
    // Skip pairs where the picture itself changes fast (text, rings, stars):
    // compression and scaling error there says nothing about seams.
    const smooth = p.every((q) => smoothAt(v.image, f, q.x, q.y));
    if (!smooth) continue;
    const mk = (k: number): Sample => {
      const c = uv(p[k]!.x, p[k]!.y);
      const o = res.pixels[i + k]!;
      return { tile: p[k]!.tile, pair: p[k]!.pair, e: expectedRgb(c.u, c.v, f), o: [o[0], o[1], o[2]] };
    };
    pairs.push([mk(0), mk(1)]);
  }
  // Browsers convert the decoded YUV to RGB in their own way (matrix, range,
  // rounding), so compare up to one colour transform fitted over every sample:
  // what is left is what differs between tiles.
  // Fit once, then again without tiles far off the rest, so one wrong tile
  // cannot bend the transform toward itself.
  const residual = (m: (e: [number, number, number]) => [number, number, number], x: Sample) => {
    const v = m(x.e);
    return (Math.abs(x.o[0] - v[0]) + Math.abs(x.o[1] - v[1]) + Math.abs(x.o[2] - v[2])) / 3;
  };
  const first = fitColour(pairs.flat());
  const byTile = new Map<string, number[]>();
  for (const x of pairs.flat()) byTile.set(x.tile, [...(byTile.get(x.tile) ?? []), residual(first, x)]);
  const tileMeans = [...byTile.entries()].map(([t, rs]) => [t, rs.reduce((a, b) => a + b, 0) / rs.length] as const);
  const sorted = tileMeans.map(([, m]) => m).sort((a, b) => a - b);
  const med = sorted[Math.floor(sorted.length / 2)] ?? 0;
  const outliers = new Set(tileMeans.filter(([, m]) => m > Math.max(2 * med, 1)).map(([t]) => t));
  const map = fitColour(pairs.flat().filter((x) => !outliers.has(x.tile)));
  const sums: Record<string, { s: number; n: number }> = {};
  const pairSums: Record<string, { s: number; n: number }> = {};
  const samples = pairs.length;
  for (const [a, b] of pairs) {
    for (const x of [a, b]) {
      const m = map(x.e);
      const s = (sums[x.tile] ??= { s: 0, n: 0 });
      s.s += (Math.abs(x.o[0] - m[0]) + Math.abs(x.o[1] - m[1]) + Math.abs(x.o[2] - m[2])) / 3;
      s.n += 1;
    }
    // Across the boundary: observed difference against the expected difference.
    const ma = map(a.e);
    const mb = map(b.e);
    const across = [0, 1, 2].reduce((acc, k) => acc + Math.abs(b.o[k]! - a.o[k]! - (mb[k]! - ma[k]!)), 0) / 3;
    const ps = (pairSums[a.pair] ??= { s: 0, n: 0 });
    ps.s += across;
    ps.n += 1;
  }
  const perTile: Record<string, number> = {};
  for (const [id, s] of Object.entries(sums)) perTile[id] = s.s / s.n;
  const boundaries = Object.entries(pairSums).map(([k, s]) => {
    const [a, b] = k.split("|") as [string, string];
    return { a, b, err: s.s / s.n, n: s.n };
  });
  return { T: res.T, shown: res.shown, perTile, boundaries, samples, tiles: live.map((t) => t.id) };
}

/**
 * The opened tile against the picture at the drawn t: its mean error (0..255), and how bright the
 * tiles around it are drawn against what the same colour map predicts for them (1: not dimmed).
 */
export async function focusError(page: Page, tileId: string): Promise<{ err: number; shown: string; T: number | null; around: number }> {
  const v = await page.evaluate((id) => {
    const view = window.__fleet!.view();
    const t = window.__fleet!.client.getState().accepted!.tiles.find((x) => x.id === id)!;
    return { box: view.plan.zoom!.box!, image: view.plan.image!, rect: t.rect, vw: window.innerWidth, vh: window.innerHeight };
  }, tileId);
  const pts: { x: number; y: number }[] = [];
  for (let j = 1; j < 10; j++) for (let i = 1; i < 16; i++) pts.push({ x: v.box.x + (v.box.w * i) / 16, y: v.box.y + (v.box.h * j) / 10 });
  const inner = pts.length;
  // Points around it: on the image and on screen, at least 12 px off the opened tile's box.
  for (let j = 1; j < 20; j++)
    for (let i = 1; i < 30; i++) {
      const x = (v.vw * i) / 30;
      const y = (v.vh * j) / 20;
      const off = x < v.box.x - 12 || x > v.box.x + v.box.w + 12 || y < v.box.y - 12 || y > v.box.y + v.box.h + 12;
      const onImage = x > v.image.x && x < v.image.x + v.image.w && y > v.image.y && y < v.image.y + v.image.h;
      if (off && onImage) pts.push({ x, y });
    }
  const res = await settledCapture(page, pts);
  const f = frameCtx(res.T!, (await mockState()).pattern);
  const samples = pts.map((p, k) => {
    const inside = k < inner;
    const u = inside ? v.rect.x + ((p.x - v.box.x) / v.box.w) * v.rect.w : (p.x - v.image.x) / v.image.w;
    const vv = inside ? v.rect.y + ((p.y - v.box.y) / v.box.h) * v.rect.h : (p.y - v.image.y) / v.image.h;
    const o = res.pixels[k]!;
    return { e: expectedRgb(u, vv, f), o: [o[0], o[1], o[2]] as [number, number, number] };
  });
  // Up to the browser's colour conversion, as in seamReport, fitted on the opened tile alone.
  const map = fitColour(samples.slice(0, inner));
  let err = 0;
  for (const s of samples.slice(0, inner)) {
    const m = map(s.e);
    err += (Math.abs(s.o[0] - m[0]) + Math.abs(s.o[1] - m[1]) + Math.abs(s.o[2] - m[2])) / 3;
  }
  let seen = 0;
  let predicted = 0;
  for (const s of samples.slice(inner)) {
    const m = map(s.e);
    seen += s.o[0] + s.o[1] + s.o[2];
    predicted += Math.max(0, m[0]) + Math.max(0, m[1]) + Math.max(0, m[2]);
  }
  return { err: err / inner, shown: res.shown[`d:${tileId}`] ?? "", T: res.T, around: predicted > 0 ? seen / predicted : Number.NaN };
}

/**
 * The colour transform that best maps expected RGB to observed RGB (each output
 * channel an affine function of the three inputs, least squares).
 */
export function fitColour(samples: { e: [number, number, number]; o: [number, number, number] }[]): (e: [number, number, number]) => [number, number, number] {
  const coef: number[][] = [];
  for (let c = 0; c < 3; c++) {
    // Normal equations for [r, g, b, 1] . w = o_c.
    const A = Array.from({ length: 4 }, () => [0, 0, 0, 0]);
    const y = [0, 0, 0, 0];
    for (const s of samples) {
      const x = [s.e[0], s.e[1], s.e[2], 1];
      for (let i = 0; i < 4; i++) {
        y[i]! += x[i]! * s.o[c]!;
        for (let j = 0; j < 4; j++) A[i]![j]! += x[i]! * x[j]!;
      }
    }
    for (let i = 0; i < 4; i++) A[i]![i]! += 1e-6; // a flat colour sample set stays solvable
    coef.push(solve4(A, y));
  }
  return (e) => [0, 1, 2].map((c) => coef[c]![0]! * e[0] + coef[c]![1]! * e[1] + coef[c]![2]! * e[2] + coef[c]![3]!) as [number, number, number];
}

function solve4(A: number[][], y: number[]): number[] {
  const m = A.map((row, i) => [...row, y[i]!]);
  for (let col = 0; col < 4; col++) {
    let piv = col;
    for (let r = col + 1; r < 4; r++) if (Math.abs(m[r]![col]!) > Math.abs(m[piv]![col]!)) piv = r;
    [m[col], m[piv]] = [m[piv]!, m[col]!];
    for (let r = 0; r < 4; r++) {
      if (r === col) continue;
      const k = m[r]![col]! / m[col]![col]!;
      for (let c = col; c < 5; c++) m[r]![c]! -= k * m[col]![c]!;
    }
  }
  return m.map((row, i) => row[4]! / row[i]!);
}

/**
 * Whether the element with test id `id` is whole: its text does not overflow its own box
 * (`fits`: scrollWidth and scrollHeight within clientWidth and clientHeight), and the box lies
 * inside the element with test id `within` (a tile's caption, which hides what overflows it).
 */
export async function wholeWithin(page: Page, id: string, within: string): Promise<{ fits: boolean; inside: boolean }> {
  return page.evaluate(
    ([id, within]) => {
      const el = document.querySelector<HTMLElement>(`[data-testid="${id}"]`);
      const box = document.querySelector<HTMLElement>(`[data-testid="${within}"]`);
      if (!el || !box) return { fits: false, inside: false };
      const l = el.getBoundingClientRect();
      const c = box.getBoundingClientRect();
      return {
        fits: el.scrollWidth <= el.clientWidth + 1 && el.scrollHeight <= el.clientHeight + 1,
        inside: l.left >= c.left - 1 && l.top >= c.top - 1 && l.right <= c.right + 1 && l.bottom <= c.bottom + 1,
      };
    },
    [id, within] as const,
  );
}

/**
 * The landing line and its "What is this?" control, on the page as it stands: the line is visible
 * in the caption, beside or below its title, and clear of the stage, the control opens and closes by keyboard and by a click
 * outside, focus returns to it, and on a phone the line is at most two lines high.
 */
export async function expectLanding(page: Page, o: { stage?: string | null; phone: boolean }): Promise<void> {
  const opts = { ...o, phone: (page.viewportSize()?.width ?? 1024) <= 700 };
  const line = page.getByTestId("landing-line");
  await expect(line).toBeVisible();
  const h1 = await page.locator("h1").first().boundingBox();
  const l = (await line.boundingBox())!;
  if (h1) expect(l.y >= h1.y + h1.height - 1 || l.x >= h1.x + h1.width - 1, "the line is beside its title or below it").toBe(true);
  if (opts.stage) {
    const s = await page.getByTestId(opts.stage).boundingBox();
    const apart = l.y + l.height <= s!.y + 1 || s!.y + s!.height <= l.y + 1 || l.x + l.width <= s!.x + 1 || s!.x + s!.width <= l.x + 1;
    expect(apart, "the line does not overlap the stage").toBe(true);
  }
  // The words are never cut: no clamp, so all of it is visible; two lines on a desktop, up to four at 360 px.
  const m = await line.evaluate((el) => ({ lines: (el.getBoundingClientRect().height - parseFloat(getComputedStyle(el).paddingTop) - parseFloat(getComputedStyle(el).paddingBottom)) / parseFloat(getComputedStyle(el).lineHeight), clamp: getComputedStyle(el).webkitLineClamp, overflow: getComputedStyle(el).overflow }));
  expect(m.clamp, "no line clamp").toBe("none");
  expect(m.overflow).toBe("visible");
  expect(m.lines, opts.phone ? "at most four lines on a 360 px phone" : "at most two lines on a desktop").toBeLessThanOrEqual(opts.phone ? 4.25 : 2.15);
  expect(await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth), "no sideways scroll").toBeLessThanOrEqual(0);
  const btn = page.getByTestId("landing-button");
  await btn.focus();
  await expect(btn).toHaveAttribute("aria-expanded", "false");
  await page.keyboard.press("Enter");
  await expect(btn).toHaveAttribute("aria-expanded", "true");
  const panel = page.getByTestId("landing-panel");
  await expect(panel).toContainText("fcvm starts virtual machines from saved snapshots instead of booting them.");
  await expect(panel).toHaveAttribute("aria-label", "What this page shows");
  await expect(panel.getByTestId("landing-close")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(panel).toHaveCount(0);
  await expect(btn).toBeFocused();
  await btn.click();
  await expect(panel).toBeVisible();
  await panel.getByTestId("landing-close").click();
  await expect(panel).toHaveCount(0);
  await expect(btn).toBeFocused();
  await btn.click();
  await expect(panel).toBeVisible();
  const pb = (await panel.boundingBox())!;
  const vp = page.viewportSize()!;
  // a point outside the panel, on the page
  await page.mouse.click(pb.y + pb.height / 2 > vp.height / 2 ? 2 : vp.width - 2, pb.y + pb.height / 2 > vp.height / 2 ? 2 : vp.height - 2);
  await expect(panel).toHaveCount(0);
}

export type Box = { x: number; y: number; width: number; height: number };

/**
 * The element's box once it is visible. `Locator.boundingBox()` returns null for an element that
 * is not laid out yet, so a bare `boundingBox()!` turns a page that has not drawn it into a
 * TypeError. This waits for the element itself, then reads the rectangle in one task of the page.
 * The page can replace the element between the two steps, and a removed element measures 0 by 0, so
 * a read that finds no laid-out element on the page is made again on the one that is there now.
 */
export async function visibleBox(locator: Locator): Promise<Box> {
  for (;;) {
    await expect(locator).toBeVisible();
    const box = await locator.evaluate((e) => {
      const r = e.getBoundingClientRect();
      return e.isConnected && r.width > 0 && r.height > 0 ? { x: r.x, y: r.y, width: r.width, height: r.height } : null;
    });
    if (box) return box;
  }
}

/** A mode whose tiles are separate pictures, as its page exposes it to a test. */
export type SeparatePage = "__windows" | "__phones";

/** What one capture showed of each tile, and the colours at `points`. */
async function drawnAt(page: Page, mode: SeparatePage, id: string, points: { x: number; y: number }[]) {
  return page.evaluate(
    async ([mode, id, points]) => {
      const r = await window[mode]!.client.capture(points);
      return { shown: r.shown[id] ?? "", all: r.shown, sum: r.pixels.reduce((n, p) => n + p[0] + p[1] + p[2], 0) };
    },
    [mode, id, points] as const,
  );
}

/** The scene time of a capture's entry ("sync@12.5"), or null. */
const timeOf = (shown: string | undefined) => (shown?.includes("@") ? Number(shown.slice(shown.lastIndexOf("@") + 1)) : null);

/**
 * One tile's picture stands still (the mock repeats it once a second) beside moving ones: it is
 * never drawn dimmed while a neighbour's picture advances by `seconds`.
 */
export async function expectStillTileLit(page: Page, mode: SeparatePage, id: string, slot: string, cadence: "still" | "held", seconds = 4): Promise<void> {
  test.setTimeout(480_000);
  await admin("/mock/fault", { cadence: { [slot]: cadence } });
  try {
    const neighbour = id.replace(/\d+$/, "1");
    const shown = new Set<string>();
    const times: number[] = [];
    let from: number | null = null;
    let advanced = 0;
    await expect
      .poll(
        async () => {
          const c = await drawnAt(page, mode, id, []);
          const at = timeOf(c.all[neighbour]);
          if (at === null) return 0;
          from ??= at;
          advanced = at - from;
          // The first 1.5 s may still draw frames sent before the cadence changed.
          if (advanced > 1.5) {
            shown.add(c.shown.replace(/@.*/, ""));
            const t = timeOf(c.shown);
            if (t !== null && t !== times.at(-1)) times.push(t);
          }
          return advanced;
        },
        { timeout: 120_000, intervals: [50], message: `the pictures beside ${slot} move on` },
      )
      .toBeGreaterThan(1.5 + seconds);
    expect([...shown], `${slot} while it stands still`).toEqual(["sync"]);
    // It did stand still: its frame changes a second at a time (still) or not at all (held).
    const steps = times.slice(1).map((t, i) => t - times[i]!);
    expect(times.length).toBeGreaterThan(0);
    expect(steps.filter((s) => s < 0.9), `${slot} is sent no faster than a standing picture`).toEqual([]);
    if (cadence === "held") expect(steps).toEqual([]);
  } finally {
    await admin("/mock/fault", { cadence: { [slot]: "moving" } });
  }
}

/** One tile's stream stops sending, its socket open: it is drawn at half brightness, and at full again when it sends. */
export async function expectStoppedTileDimmed(page: Page, mode: SeparatePage, id: string, slot: string, box: { x: number; y: number; w: number; h: number }): Promise<void> {
  test.setTimeout(480_000);
  const points = [1, 2, 3].flatMap((i) => [1, 2, 3].map((j) => ({ x: box.x + (box.w * i) / 4, y: box.y + (box.h * j) / 4 })));
  const kind = async () => (await drawnAt(page, mode, id, [])).shown.replace(/@.*/, "");
  // A held picture repeats itself, so the colours before and after it stops are of one frame.
  await admin("/mock/fault", { cadence: { [slot]: "held" } });
  try {
    let lit = { shown: "", sum: 0 };
    let last = -1;
    await expect
      .poll(
        async () => {
          lit = await drawnAt(page, mode, id, points);
          // Each repeat is encoded again, so the colours of one picture differ a little.
          const same = lit.shown.startsWith("sync@") && Math.abs(lit.sum - last) <= 0.03 * lit.sum;
          last = lit.sum;
          return same;
        },
        { timeout: 120_000, intervals: [1500], message: `${slot} holds one picture` },
      )
      .toBe(true);
    expect(lit.sum).toBeGreaterThan(0);
    await admin("/mock/fault", { cadence: { [slot]: "stopped" } });
    await expect.poll(kind, { timeout: 120_000, message: `${slot} is marked stopped` }).toBe("behind");
    const dim = await drawnAt(page, mode, id, points);
    expect(dim.sum / lit.sum).toBeGreaterThan(0.4);
    expect(dim.sum / lit.sum).toBeLessThan(0.6);
    await admin("/mock/fault", { cadence: { [slot]: "moving" } });
    await expect.poll(kind, { timeout: 120_000, message: `${slot} is at full brightness again` }).toBe("sync");
  } finally {
    await admin("/mock/fault", { cadence: { [slot]: "moving" } });
  }
}
