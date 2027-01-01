import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { framesInit, framesReduce, linkFailed, linkHeard, linkInit, linkOpened, linkStart, NO_IMAGE, parseFrameMsg, tileKey, type FramesState, type LinkState, type TileImage } from "../pages-frames.ts";
import {
  curveLines,
  FILLED_PERCENT,
  referenceView,
  PAGES_STATS_STALE_MS,
  SEARCH_HOLD_MS,
  IMAGE_CAP_MS,
  IMAGE_CAP_MS_PHONE,
  pagesView,
  referenceRows,
  STRIP_WINDOW_MS,
  WANT_MS,
  WANT_MS_PHONE,
  type PagesInput,
  type PagesView,
} from "../pages.ts";
import * as T from "../pages-text.ts";
import { RENDERS_REFERENCE } from "../renders-reference.gen.ts";
import { CHECK_TILE, NO_VIDEO_TILE } from "../novideo.ts";
import { noneListedText } from "../view.ts";
import { parseServerMsg, type FleetState, type Renders, type RendersReport, type RendersSide } from "../protocol.ts";
import { initialState, reduce, type ClientState } from "../store.ts";
import { EPOCH, fleet, snapshotText } from "./fixtures.ts";

const T0 = EPOCH + 1_000_000;
/** The host's clock runs this far ahead of the page's in these tests. */
const HOST_AHEAD = 5_000;
const SHA = "c".repeat(64);
const SHA2 = "d".repeat(64);
const PAGES = [
  { id: "example.com", url: "https://example.com/" },
  { id: "news.ycombinator.com", url: "https://news.ycombinator.com/" },
  { id: "www.elmundo.es", url: "https://www.elmundo.es/" },
];

function side(over: Partial<RendersSide> = {}, search: Partial<RendersSide["search"]> = {}): RendersSide {
  return {
    search: { in_flight: 16, phase: "adding", backed_off: null, hold_until: null, limit: null, curve: [], ...search },
    renders_per_s: 23,
    render_ms: 360,
    cpus_busy: 32.5,
    cpu_ms_per_render: 1400,
    done: 500,
    failed: 0,
    since: T0 + HOST_AHEAD - 600_000,
    engines: null,
    recycles: null,
    setup: {},
    ...over,
  };
}

function report(over: Partial<RendersReport> = {}): RendersReport {
  const tiles = PAGES.flatMap((p, i) => [
    { page: p.id, side: "fcvm", state: "rendering", reason: null, renders_per_s: 1.7, last_ms: 100 + i * 100, last_at: T0 + HOST_AHEAD - 1000, done: 40 + i, failed: 0 },
    { page: p.id, side: "kitesurf", state: "rendering", reason: null, renders_per_s: 0.4, last_ms: 200 + i * 50, last_at: T0 + HOST_AHEAD - 1000, done: 30 + i, failed: 0 },
  ]);
  return {
    at: T0 + HOST_AHEAD - 2000,
    frame_url: "wss://renders-h1.example.test/frames",
    frame_url_v4: "wss://renders-h1-v4.example.test/frames",
    sides: { fcvm: side({ setup: { vcpus: "4" } }), kitesurf: side({ renders_per_s: 31, engines: 38, cpu_ms_per_render: 1250, done: 900, failed: 2 }, { in_flight: 38 }) },
    tiles,
    overlay_seq: null,
    withheld: null,
    ...over,
  };
}

function renders(over: Partial<Renders> = {}): Renders {
  return {
    host: "h1",
    pages: PAGES,
    cpus: 40,
    confined: true,
    build: { instance_type: "example-instance", kernel: "example-kernel" },
    report: report(),
    report_at: T0 - 1000,
    frame_url: "wss://renders-h1-tok.tiles.example.test/frames",
    frame_url_v4: "wss://renders-h1-tok-v4.tiles.example.test/frames",
    draining: false,
    overlay: null,
    transforms: { both: ["mirror", "flip", "rotate", "scale", "zoom", "skew", "invert", "blur"], chromium_only: ["tilt"] },
    max_overlay_chars: 40,
    change_interval_s: 30,
    ...over,
  };
}

function stateWith(st: FleetState | null, connection: ClientState["connection"] = "open"): ClientState {
  // No clock sample: the coordinator's clock reads as the page's.
  let s = initialState();
  if (connection !== "connecting") s = reduce(s, { type: "socket", status: connection, at: T0 });
  if (st) s = reduce(s, { type: "message", text: snapshotText(1, st), at: T0 });
  return s;
}

const fleetWith = (r: Renders | null, over: Partial<FleetState> = {}) => fleet(2, 2, { renders: r, ...over });

function openLink(): LinkState {
  const urls = { v6: "wss://renders-h1.example.test/frames", v4: "wss://renders-h1-v4.example.test/frames" };
  // open, and it has delivered news
  return linkHeard(linkOpened(linkStart(linkInit(), urls, T0 - 5000), T0 - 4000), T0 - 3999);
}

function framesWith(...msgs: object[]): FramesState {
  let f = framesInit();
  for (const m of msgs) f = framesReduce(f, parseFrameMsg(JSON.stringify(m))!, T0);
  return f;
}
const hello = { type: "hello", v: 1, pages: PAGES, sides: ["fcvm", "kitesurf"], shot: "/shot" };
const renderMsg = (over: Record<string, unknown> = {}) => ({ type: "render", side: "fcvm", page: "example.com", seq: 7, at: T0 + HOST_AHEAD, ms: 288.8, ok: true, sha256: SHA, bytes: 17377, level: 15, skipped: 0, ...over });
const loaded = (sha: string, src = `blob:https://fleet.example.test/${sha}`): TileImage => ({ ...NO_IMAGE, want: sha, shown: sha, fetchedAt: T0 - 100, loaded: sha, loadedSrc: src });

function input(over: Partial<PagesInput> = {}): PagesInput {
  return {
    state: stateWith(fleetWith(renders())),
    now: T0,
    frames: framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: report() }),
    link: openLink(),
    images: {},
    lastRenders: null,
    phone: false,
    ...over,
  };
}

const tile = (v: PagesView, side: "fcvm" | "kitesurf", page: string) => v.halves.find((h) => h.side === side)!.tiles.find((t) => t.page === page)!;
const allTiles = (v: PagesView) => v.halves.flatMap((h) => h.tiles);

describe("state.renders", () => {
  it("parses as PROTOCOL.md's Pages mode table gives it, with the vector's report", () => {
    const vector = JSON.parse(readFileSync(new URL("../../../core/tests/vectors/46_renders.json", import.meta.url), "utf8")) as { events: { msg?: Record<string, unknown> }[] };
    const hostReport = vector.events[1]!.msg!;
    const { type: _t, ...wire } = hostReport;
    const raw = { ...fleetWith(null), renders: { host: "h1", pages: [{ id: "example", url: "https://example.com/" }], cpus: 40, confined: true, build: { instance: "example-instance" }, report: wire, report_at: 2000, transforms: { both: ["mirror"], chromium_only: ["invert"] }, max_overlay_chars: 40, change_interval_s: 30 } };
    const m = parseServerMsg(JSON.stringify({ type: "snapshot", version: 1, state: raw }));
    if (m.type !== "snapshot") throw new Error("not a snapshot");
    const r = m.state.renders!;
    expect(r.report!.sides["fcvm"]!.search).toMatchObject({ in_flight: 16, phase: "holding", limit: 16, backed_off: { from: 18, cause: "render_time", ratio: 1.3 } });
    expect(r.report!.sides["kitesurf"]!.engines).toBe(48);
    expect(r.report!.tiles[1]).toMatchObject({ page: "example", side: "kitesurf", state: "waiting", last_ms: null });
    expect(r.overlay).toBeNull();
    expect([r.frame_url, r.frame_url_v4, r.draining]).toEqual([null, null, false]);
    const named = parseServerMsg(JSON.stringify({ type: "snapshot", version: 1, state: { ...raw, renders: { ...raw.renders, frame_url: "wss://renders-h1-x.example.test/frames", frame_url_v4: "wss://renders-h1-x-v4.example.test/frames", draining: true } } }));
    if (named.type !== "snapshot") throw new Error("not a snapshot");
    expect([named.state.renders!.frame_url, named.state.renders!.frame_url_v4, named.state.renders!.draining]).toEqual(["wss://renders-h1-x.example.test/frames", "wss://renders-h1-x-v4.example.test/frames", true]);
  });
});

describe("the tiles", () => {
  it("one tile per page per side, the roster from the data, each named and linked to its site", () => {
    const v = pagesView(input());
    expect(v.halves.map((h) => h.side)).toEqual(["fcvm", "kitesurf"]);
    for (const h of v.halves) expect(h.tiles.map((t) => t.page)).toEqual(PAGES.map((p) => p.id));
    const t = tile(v, "kitesurf", "news.ycombinator.com");
    expect([t.name, t.aria, t.url]).toEqual(["news.ycombinator.com ↗", "news.ycombinator.com: open the live site", "https://news.ycombinator.com/"]);
  });

  it("shows the latest image, the render's time and the count", () => {
    const f = framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: report() }, renderMsg());
    const v = pagesView(input({ frames: f, images: { [tileKey("fcvm", "example.com")]: loaded(SHA) } }));
    const t = tile(v, "fcvm", "example.com");
    expect(t).toMatchObject({ img: `blob:https://fleet.example.test/${SHA}`, time: "289 ms", count: "VM 40", status: null });
    expect(tile(v, "kitesurf", "example.com")).toMatchObject({ count: "render 30", time: "200 ms" });
  });

  it("says how long a tile's render has been out, over an empty tile and over its image", () => {
    const out = (ago: number) => framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: report() }, renderMsg(), { type: "rendering", side: "fcvm", page: "example.com", since: T0 + HOST_AHEAD - ago });
    const images = { [tileKey("fcvm", "example.com")]: loaded(SHA) };
    const at = (ago: number, over: Partial<PagesInput> = {}) => tile(pagesView(input({ frames: out(ago), ...over })), "fcvm", "example.com");
    expect(at(4_700)).toMatchObject({ status: "rendering 4 s", clock: null, rendering: null, time: "289 ms" });
    expect(at(4_700, { images })).toMatchObject({ status: null, rendering: "rendering 4 s", time: "289 ms" });
    // once the socket is gone, nothing is said of it
    expect(at(4_700, { images, link: linkInit() }).rendering).toBeNull();
    // a host that says nothing of renders under way
    expect(tile(pagesView(input({ frames: framesWith(hello, renderMsg()), images })), "fcvm", "example.com").rendering).toBeNull();
  });

  it("a mark's restore is the host's time for it, cut at the strip's start, and null when the host did not say", () => {
    const now = T0 + HOST_AHEAD;
    const f = framesWith(
      hello,
      renderMsg({ at: now - STRIP_WINDOW_MS + 500, ms: 1000, restore_ms: 300, seq: 1 }),
      renderMsg({ at: now - STRIP_WINDOW_MS + 600, ms: 1000, restore_ms: 600, seq: 2 }),
      renderMsg({ at: now - 2000, ms: 1000, restore_ms: 250, seq: 3 }),
      renderMsg({ at: now, ms: 500, seq: 4 }),
    );
    const marks = tile(pagesView(input({ frames: f })), "fcvm", "example.com").marks;
    expect(marks.map((m) => (m.restore === null ? null : Math.round(m.restore * STRIP_WINDOW_MS)))).toEqual([0, 200, 250, null]);
  });

  it("draws one mark per render on one time scale, skipped renders as skipped, failed ones as failed", () => {
    const f = framesWith(hello, renderMsg({ at: T0 + HOST_AHEAD - 2000, ms: 1000, seq: 1 }), renderMsg({ at: T0 + HOST_AHEAD, ms: 500, seq: 5, skipped: 2 }), renderMsg({ at: T0 + HOST_AHEAD, ms: 100, seq: 6, ok: false, sha256: null, error: "timeout" }));
    const t = tile(pagesView(input({ frames: f })), "fcvm", "example.com");
    expect(t.marks.map((m) => m.kind)).toEqual(["ok", "skipped", "skipped", "ok", "failed"]);
    const first = t.marks[0]!;
    expect(first.x).toBeCloseTo(1 - 3000 / STRIP_WINDOW_MS);
    expect(first.w).toBeCloseTo(1000 / STRIP_WINDOW_MS);
    expect(t.failed).toBeNull(); // the host's count says 0 failed: the page never counts messages
  });

  it("fills a tile's time when its side is sooner on that page by more than the threshold, and counts the pages", () => {
    // fcvm 100 / 200 / 300 ms against Kitesurf 200 / 250 / 300 ms
    const v = pagesView(input());
    expect(tile(v, "fcvm", "example.com").filled).toBe(true);
    expect(tile(v, "kitesurf", "example.com").filled).toBe(false);
    expect(tile(v, "fcvm", "news.ycombinator.com").filled).toBe(true); // 250 / 200 = 1.25
    expect(tile(v, "fcvm", "www.elmundo.es").filled).toBe(false);
    expect(v.centre.sooner).toEqual({ label: "Sooner on", values: ["2", "0"], of: `of ${PAGES.length} pages` });
  });

  it("fills by the times the tiles show, not by an older report's", () => {
    // the report says 100 against 200; since then a render of 289 ms came over the socket
    const f = framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: report() }, renderMsg({ seq: 7, ms: 289, restore_ms: 41 }));
    const v = pagesView(input({ frames: f }));
    expect([tile(v, "fcvm", "example.com").time, tile(v, "kitesurf", "example.com").time]).toEqual(["289 ms", "200 ms"]);
    expect([tile(v, "fcvm", "example.com").filled, tile(v, "kitesurf", "example.com").filled]).toEqual([false, true]);
    expect(v.centre.legend).toEqual(["The time on a tile: how long its last render took.", `Filled time: faster on that page by more than ${FILLED_PERCENT}%.`, "Strip: one mark per render."]);
  });
});

describe("a tile zoomed in on", () => {
  const rows = (v: PagesView, side: "fcvm" | "kitesurf") => tile(v, side, "example.com").zoom.rows.map((r) => [r.label, r.value]);
  const stats = { type: "stats", at: T0 + HOST_AHEAD, report: report() };
  const images = { [tileKey("fcvm", "example.com")]: loaded(SHA) };

  it("gives the times of the VM whose picture is shown, not of a later one still being fetched", () => {
    const f = framesWith(hello, stats, renderMsg({ seq: 7, ms: 288.8, restore_ms: 41.2 }), renderMsg({ seq: 8, at: T0 + HOST_AHEAD + 1, ms: 999, restore_ms: 500, sha256: SHA2 }));
    expect(rows(pagesView(input({ frames: f, images })), "fcvm")).toEqual([["VMs so far", "40"], ["Restored in", "41 ms"], ["Page drawn in", "248 ms"], ["Total", "289 ms"], ["Same page on Kitesurf", "200 ms"]]);
  });

  it("a render with no restore has a total alone, beside the fcvm side's", () => {
    const v = pagesView(input());
    expect(rows(v, "kitesurf")).toEqual([["Renders so far", "30"], ["Total", "200 ms"], ["Same page on fcvm", "100 ms"]]);
    expect(tile(v, "kitesurf", "example.com").zoom.note).toBe(T.ZOOM_KITESURF);
  });

  it("a Chromium-only transform compares nothing", () => {
    const overlay = { text: null, transform: "tilt", chromium_only: true, until: T0 + 60_000, seq: 1 };
    expect(rows(pagesView(input({ state: stateWith(fleetWith(renders({ overlay }))) })), "fcvm")).toEqual([["VMs so far", "40"], ["Total", "100 ms"]]);
  });

  it("a picture whose times the page no longer holds is given none: not another render's", () => {
    // its mark is gone (only a later render's is held), then the socket is closed with the picture kept
    const later = framesWith(hello, stats, renderMsg({ seq: 9, ms: 999, restore_ms: 500, sha256: SHA2 }));
    const labels = (v: PagesView) => rows(v, "fcvm").map(([label]) => label);
    expect(labels(pagesView(input({ frames: later, images })))).toEqual(["VMs so far"]);
    const urls = { v6: "wss://a/frames", v4: "wss://b/frames" };
    expect(labels(pagesView(input({ link: linkStart(linkInit(), urls, T0 - 4000), frames: framesInit(), images })))).toEqual(["VMs so far"]);
  });

  it("the other side's time is the one on that side's tile", () => {
    const f = framesWith(hello, stats, renderMsg({ seq: 7, ms: 288.8, restore_ms: 41.2 }), renderMsg({ side: "kitesurf", seq: 3, ms: 431, restore_ms: null }));
    const v = pagesView(input({ frames: f, images }));
    expect(rows(v, "fcvm").at(-1)).toEqual(["Same page on Kitesurf", tile(v, "kitesurf", "example.com").time]);
    expect(tile(v, "kitesurf", "example.com").time).toBe("431 ms");
  });
});

describe("every tile says what is happening, with the last report's numbers and their age", () => {
  const states = (v: PagesView) => [...new Set(allTiles(v).map((t) => t.status))];

  it("before the coordinator answers there is nothing to draw but the words", () => {
    const v = pagesView(input({ state: stateWith(null, "connecting"), link: linkInit(), frames: framesInit() }));
    expect(v.empty).toBe(T.NOT_IN_TEXT.connecting);
    expect(allTiles(v)).toEqual([]);
  });

  it("not yet connected to the host: waiting for the first render, with the clock", () => {
    const urls = { v6: "wss://a/frames", v4: "wss://b/frames" };
    const v = pagesView(input({ link: linkStart(linkInit(), urls, T0 - 4000), frames: framesInit() }));
    expect(states(v)).toEqual([T.WAITING]);
    expect(tile(v, "fcvm", "example.com").clock).toBe("0:04");
    expect(tile(v, "fcvm", "example.com").count).toBe("VM 40"); // the last report's numbers
  });

  it("IPv6 unreachable, the IPv4 name being tried: still waiting", () => {
    const urls = { v6: "wss://a/frames", v4: "wss://b/frames" };
    const l = linkFailed(linkStart(linkInit(), urls, T0 - 6000), urls, T0 - 1000);
    expect(l.family).toBe("v4");
    expect(states(pagesView(input({ link: l, frames: framesInit() })))).toEqual([T.WAITING]);
  });

  it("both names unreachable: every tile and the centre say so, with the report's age", () => {
    const urls = { v6: "wss://a/frames", v4: "wss://b/frames" };
    const l = linkFailed(linkFailed(linkStart(linkInit(), urls, T0 - 6000), urls, T0 - 3000), urls, T0 - 1000);
    const v = pagesView(input({ link: l, frames: framesInit() }));
    expect(states(v)).toEqual([T.UNREACHABLE]);
    expect(allTiles(v).every((t) => t.age === "1 s ago" && t.count !== "")).toBe(true);
    expect(v.centre.status).toBe(T.UNREACHABLE);
    expect(v.centre.age).toBe("1 s ago");
    expect(v.centre.rate?.values).toEqual(["23.0", "31.0"]);
  });

  it("the host draining (state.renders.draining): every tile says so before its socket has failed", () => {
    const urls = { v6: "wss://a/frames", v4: "wss://b/frames" };
    const connecting = linkStart(linkInit(), urls, T0 - 1000);
    const draining = pagesView(input({ state: stateWith(fleetWith(renders({ draining: true }))), link: connecting, frames: framesInit() }));
    expect(states(draining)).toEqual([T.UNREACHABLE]);
    // the renders host is no host of the wall's: a wall host of the same name draining says nothing here
    const wallHost = fleetWith(renders(), { fleet: { ...fleet().fleet, hosts: [{ name: "h1", draining: true }] } });
    expect(states(pagesView(input({ state: stateWith(wallHost), link: connecting, frames: framesInit() })))).toEqual([T.WAITING]);
  });

  it("no host of the mode now: the pages last seen say they cannot be reached; never seen, one line", () => {
    const st = stateWith(fleetWith(null));
    expect(states(pagesView(input({ state: st, link: linkInit(), frames: framesInit(), lastRenders: renders() })))).toEqual([T.UNREACHABLE]);
    // the host gone from the coordinator's state before its socket closed
    expect(states(pagesView(input({ state: st, lastRenders: renders() })))).toEqual([T.UNREACHABLE]);
    const never = pagesView(input({ state: st, link: linkInit(), frames: framesInit(), lastRenders: null }));
    expect(allTiles(never)).toEqual([]);
    expect(never.empty).toBe(T.NOT_IN_TEXT.noHost);
  });

  it("a page without a seat: the coordinator's reason and what happens next, and no tile says it is trying", () => {
    const st = stateWith(fleetWith(renders()));
    const seat = (more: object) =>
      ({
        ...st,
        admission: { seat: null, locked: true, reason: "All 500 places for live video are taken.", direct: null, broadcast: null, seat_free: false, movable: false, capacity: 500, verify: false, ...more },
      }) as ClientState;
    const none = { link: linkInit(), frames: framesInit() };
    const full = pagesView(input({ state: seat({}), ...none }));
    expect(full.noVideo).toEqual({ text: "All 500 places for live video are taken. It starts here by itself as soon as there is room.", button: null });
    expect(states(full)).toEqual([NO_VIDEO_TILE]);
    expect(full.centre.status).toBe(NO_VIDEO_TILE);
    // Moved to another tab: the images it had stay, dimmed, and one press brings it back.
    const moved = pagesView(input({ state: seat({ movable: true, reason: "You moved the live video to another tab." }), ...none, images: { [tileKey("fcvm", "example.com")]: loaded(SHA) } }));
    expect(moved.noVideo).toEqual({ text: "You moved the live video to another tab.", button: "Watch here instead" });
    expect(tile(moved, "fcvm", "example.com")).toMatchObject({ status: NO_VIDEO_TILE, dim: true });
    // The check's own card says what to do.
    const check = pagesView(input({ state: seat({ verify: true }), ...none }));
    expect([check.noVideo, states(check), check.centre.status]).toEqual([null, [CHECK_TILE], CHECK_TILE]);
    // Before the coordinator's admission arrives there is nothing to have failed.
    const early = pagesView(input({ state: st, ...none }));
    expect([early.noVideo, states(early), early.centre.status]).toEqual([null, [T.WAITING], T.WAITING]);
    expect(allTiles(early).every((t) => t.clock === null)).toBe(true);
    // A page just given its seat has no socket until it has drawn once: nothing has failed.
    const seated = pagesView(input({ state: seat({ seat: "s", locked: false, reason: null, direct: { value: "v1.9.v-1.mac", expires_at: T0 + 600_000 } }), ...none }));
    expect([seated.noVideo, states(seated), seated.centre.status]).toEqual([null, [T.WAITING], T.WAITING]);
    // A host with no name to connect to cannot be reached, seat or not.
    const nameless = { ...st, accepted: fleetWith(renders({ frame_url: null, frame_url_v4: null })), admission: { ...seat({}).admission!, seat: "s", locked: false } } as ClientState;
    expect(states(pagesView(input({ state: nameless, ...none })))).toEqual([T.UNREACHABLE]);
    // No host, or an asleep fleet, is not about a seat.
    const gone = pagesView(input({ state: { ...seat({}), accepted: fleetWith(null) } as ClientState, ...none, lastRenders: renders() }));
    expect([gone.noVideo, states(gone)]).toEqual([null, [T.UNREACHABLE]]);
  });

  it("the fleet asleep: the sleep card, and the tiles last seen cannot be reached", () => {
    const asleep = fleetWith(null, { fleet: { ...fleet().fleet, power: { ...fleet().fleet.power, state: "asleep", asleep_since: T0 - 60_000 } } });
    const v = pagesView(input({ state: stateWith(asleep), link: linkInit(), frames: framesInit(), lastRenders: renders() }));
    expect(v.sleep).not.toBeNull();
    expect(states(v)).toEqual([T.UNREACHABLE]);
  });

  it("a tile the host stopped, a page Kitesurf does not support, an image that did not load", () => {
    const r = report();
    r.tiles = r.tiles.map((t) =>
      t.page === "example.com" && t.side === "fcvm"
        ? { ...t, state: "stopped", reason: "3 failed in a row", last_at: T0 + HOST_AHEAD - 12_000 }
        : t.page === "example.com" && t.side === "kitesurf"
          ? { ...t, state: "unsupported", reason: "WebGL" }
          : t,
    );
    const f = framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: r }, renderMsg({ page: "news.ycombinator.com" }));
    const key = tileKey("fcvm", "news.ycombinator.com");
    const v = pagesView(input({ frames: f, images: { [key]: { ...NO_IMAGE, want: SHA, shown: SHA, fetchedAt: T0, failed: SHA, failures: 1 } } }));
    expect(tile(v, "fcvm", "example.com").status).toBe("No screenshot for 12 s. Trying again.");
    expect(tile(v, "kitesurf", "example.com").status).toBe("Kitesurf doesn't support WebGL (Cloudflare's post)");
    // no image yet and its fetch failed
    expect(tile(v, "fcvm", "news.ycombinator.com").status).toBe(T.UNREACHABLE);
  });

  it("a later image on its way: the tile keeps the one it has until the new one has loaded", () => {
    const key = tileKey("fcvm", "example.com");
    const f = framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: report() }, renderMsg({ sha256: SHA2 }));
    const t = tile(pagesView(input({ frames: f, images: { [key]: { ...loaded(SHA), want: SHA2, shown: SHA2 } } })), "fcvm", "example.com");
    expect(t).toMatchObject({ status: null, img: `blob:https://fleet.example.test/${SHA}`, dim: false });
  });

  it("a failed fetch keeps the image the tile has; three in a row say so over it", () => {
    const key = tileKey("fcvm", "example.com");
    const f = framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: report() }, renderMsg({ sha256: SHA2 }));
    const at = (failures: number) => tile(pagesView(input({ frames: f, images: { [key]: { ...loaded(SHA), want: SHA2, shown: SHA2, failed: SHA2, failures } } })), "fcvm", "example.com");
    expect(at(1)).toMatchObject({ status: null, img: `blob:https://fleet.example.test/${SHA}` });
    expect(at(2).status).toBeNull();
    expect(at(3)).toMatchObject({ status: T.UNREACHABLE, img: `blob:https://fleet.example.test/${SHA}`, dim: true });
  });

  it("a render whose image is still on its way: waiting, with the render's time already shown", () => {
    const f = framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: report() }, renderMsg());
    const t = tile(pagesView(input({ frames: f, images: { [tileKey("fcvm", "example.com")]: { ...NO_IMAGE, want: SHA, shown: SHA, fetchedAt: T0 } } })), "fcvm", "example.com");
    expect(t).toMatchObject({ status: T.WAITING, time: "289 ms", img: null });
    expect(t.marks.length).toBe(1);
  });

  it("nothing is blank: a tile with no image always says why", () => {
    for (const v of [pagesView(input()), pagesView(input({ link: linkInit() }))]) {
      for (const t of allTiles(v)) if (t.img === null) expect(t.status, t.key).not.toBeNull();
    }
  });
});

describe("the centre", () => {
  it("in flight per side, the limit, the search's state and the figures", () => {
    const r = report();
    r.sides["fcvm"] = side({ setup: { vcpus: "4" } }, { phase: "holding", in_flight: 16, limit: 16, backed_off: { from: 17, cause: "render_time", ratio: 1.3, pressure: null, at: T0 + HOST_AHEAD - 60_000 } });
    r.sides["kitesurf"] = side({ engines: 38 }, { phase: "adding", in_flight: 30 });
    const v = pagesView(input({ frames: framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: r }) }));
    expect(v.centre.live).toBe("Live. 40 CPUs a side. Each side adds renders in flight until its CPUs are full or render time spikes.");
    expect(v.centre.inFlight).toEqual({ label: "In flight", values: ["16", "30"], limits: ["limit found at 16", null] });
    expect(v.centre.states).toEqual(["holding at 16; tries 17 in 4 min", "adding"]);
    expect(v.centre.backoffs).toEqual(["backed off from 17: render time rose 30%", null]);
    expect(v.centre.around).toEqual(["500 microVMs restored and discarded", "38 engines, one per render in flight"]);
    expect(v.centre.failed).toBe("Failed: 0 of 500 · 0 of 500");
  });

  it("the hold line counts down whole minutes, and goes once the hold is over", () => {
    const at = (ago: number) => {
      const r = report();
      r.sides["kitesurf"] = side({}, { phase: "holding", in_flight: 38, limit: 38, backed_off: { from: 39, cause: "cpu_pressure", ratio: null, pressure: 0.2, at: T0 + HOST_AHEAD - ago } });
      return pagesView(input({ frames: framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: r }) })).centre;
    };
    expect(at(1).states[1]).toBe("holding at 38; tries 39 in 5 min");
    expect(at(SEARCH_HOLD_MS - 61_000).states[1]).toBe("holding at 38; tries 39 in 2 min");
    expect(at(SEARCH_HOLD_MS - 1000).states[1]).toBe("holding at 38; tries 39 in 1 min");
    expect(at(SEARCH_HOLD_MS + 1000).states[1]).toBe("holding at 38");
    expect(at(1).backoffs[1]).toBe("backed off from 39: its CPUs were full");
  });

  it("the hold line counts down to the report's hold_until: a hold after a probe that held is not timed from the last back-off (#2160)", () => {
    const at = (left: number) => {
      const r = report();
      // backed off 20 minutes ago; the probe after it held, and the hold it began ends in `left`
      const backed_off = { from: 39, cause: "cpu_pressure", ratio: null, pressure: 0.2, at: T0 + HOST_AHEAD - 20 * 60_000 };
      r.sides["kitesurf"] = side({}, { phase: "holding", in_flight: 38, limit: 38, backed_off, hold_until: T0 + HOST_AHEAD + left });
      return pagesView(input({ frames: framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: r }) })).centre;
    };
    expect(at(150_000).states[1]).toBe("holding at 38; tries 39 in 3 min");
    expect(at(-1000).states[1]).toBe("holding at 38");
  });

  it("compares nothing while a Chromium-only transform is set, and Kitesurf's half says so", () => {
    const st = stateWith(fleetWith(renders({ overlay: { text: null, transform: "tilt", chromium_only: true, until: T0 + 60_000, seq: 2 } })));
    const v = pagesView(input({ state: st }));
    expect(v.centre.sooner).toBeNull();
    expect(v.centre.rate).toBeNull();
    expect(v.centre.cpu).toBeNull();
    expect(allTiles(v).some((t) => t.filled)).toBe(false);
    expect(v.halves[1]!.notApplied).toBe("Tilt: not applied here.");
    expect(v.halves[0]!.notApplied).toBeNull();
    // a transform both sides draw compares as usual
    const both = pagesView(input({ state: stateWith(fleetWith(renders({ overlay: { text: null, transform: "mirror", chromium_only: false, until: T0 + 60_000, seq: 2 } }))) }));
    expect(both.centre.sooner).not.toBeNull();
    expect(both.halves[1]!.notApplied).toBeNull();
  });
});

describe("the overlay and the transforms", () => {
  it("the band with the text, the transform and the time left; gone once its time has passed", () => {
    const set = (until: number) => pagesView(input({ state: stateWith(fleetWith(renders({ overlay: { text: "hello there", transform: "skew", chromium_only: false, until, seq: 4 } }))) })).overlay;
    expect(set(T0 + 95_500)).toBe('On every page: "hello there" · Skew · 96 s left');
    expect(set(T0 - 1)).toBeNull();
  });

  it("the controls: the field's limit, the two groups from the state, the current transform pressed", () => {
    const c = pagesView(input({ state: stateWith(fleetWith(renders({ overlay: { text: null, transform: "tilt", chromium_only: true, until: T0 + 60_000, seq: 2 } }))) })).controls!;
    expect(c.maxChars).toBe(40);
    expect(c.placeholder).toBe("Write on every page");
    expect(c.groups.map((g) => [g.heading, g.buttons.map((b) => b.label)])).toEqual([
      ["Both", ["Mirror", "Flip", "Rotate", "Scale", "Zoom", "Skew", "Invert", "Blur"]],
      ["Chromium only", ["Tilt"]],
    ]);
    expect(c.groups[1]!.buttons.find((b) => b.name === "tilt")!.pressed).toBe(true);
    expect(c.clear.disabled).toBe(false);
    expect(c.disabled).toBe(false);
  });

  const acted = (name: string, at: number) => ({ at, viewer: "v-1", id: "x1", name, args: {}, summary: "text", outcome: "committed" as const });
  const overlayOn = { text: "hi", transform: null, chromium_only: false, until: T0 + 100_000, seq: 1 };
  const asViewer = (s: ClientState) => reduce(s, { type: "message", text: JSON.stringify({ type: "hello", viewer: "v-1", turnstile: null }), at: T0 });
  const refusedWith = (s: ClientState, reason: string) => {
    s = reduce(s, { type: "intent-sent", intent: { type: "intent", id: "r1", name: "renders_transform", args: { name: "mirror" } }, at: T0 });
    return reduce(s, { type: "message", text: JSON.stringify({ type: "receipt", id: "r1", outcome: "refused", reason, version: 1 }), at: T0 });
  };

  it("after this viewer's change the controls wait out the interval and count it down", () => {
    const s = asViewer(stateWith(fleetWith(renders({ overlay: overlayOn }), { actions: [acted("renders_overlay", T0 - 10_000)] })));
    const at = (now: number) => pagesView(input({ state: s, now })).controls!;
    expect(at(T0).disabled).toBe(true);
    expect(at(T0).note).toBe("One change per visitor every 30 s. You can change the pages again in 20 s.");
    expect(at(T0 + 2_400).note).toBe("One change per visitor every 30 s. You can change the pages again in 18 s.");
    // rounded up, so never 0 while locked
    expect(at(T0 + 19_999).note).toBe("One change per visitor every 30 s. You can change the pages again in 1 s.");
    expect(at(T0 + 20_001).disabled).toBe(false);
    expect(at(T0 + 20_001).note).toBeNull();
    expect(T.isPageText(at(T0).note!)).toBe(true);
  });

  it("Clear works while the controls wait, and waits only for an overlay, the connection and a change on its way", () => {
    const st = fleetWith(renders({ overlay: overlayOn }), { actions: [acted("renders_overlay", T0 - 1000)] });
    const locked = asViewer(stateWith(st));
    expect(pagesView(input({ state: locked })).controls!.clear.disabled).toBe(false);
    expect(pagesView(input({ state: asViewer(stateWith(st, "closed")) })).controls!.clear.disabled).toBe(true);
    const sent = reduce(locked, { type: "intent-sent", intent: { type: "intent", id: "c1", name: "renders_clear", args: {} }, at: T0 });
    expect(pagesView(input({ state: sent })).controls!.clear.disabled).toBe(true);
    expect(pagesView(input({ state: asViewer(stateWith(fleetWith(renders()))) })).controls!.clear.disabled).toBe(true);
  });

  it("a clear does not lock the controls", () => {
    const s = asViewer(stateWith(fleetWith(renders(), { actions: [acted("renders_clear", T0 - 1000)] })));
    const c = pagesView(input({ state: s })).controls!;
    expect(c.disabled).toBe(false);
    expect(c.note).toBeNull();
  });

  it("a refused Clear says why while the countdown runs", () => {
    // a coordinator that still counts a clear toward the intervals
    const st = fleetWith(renders({ overlay: overlayOn }), { actions: [acted("renders_overlay", T0 - 1000)] });
    let s = asViewer(stateWith(st));
    s = reduce(s, { type: "intent-sent", intent: { type: "intent", id: "c1", name: "renders_clear", args: {} }, at: T0 });
    s = reduce(s, { type: "message", text: JSON.stringify({ type: "receipt", id: "c1", outcome: "refused", reason: "one change every 30 s", version: 1 }), at: T0 });
    expect(pagesView(input({ state: s })).controls!.refused).toBe("One change per visitor every 30 s.");
  });

  it("the countdown is never longer than the interval", () => {
    // no clock sample yet, and this browser's clock is behind the coordinator's
    const s = asViewer(stateWith(fleetWith(renders({ overlay: overlayOn }), { actions: [acted("renders_overlay", T0 + 90_000)] })));
    expect(pagesView(input({ state: s })).controls!.note).toBe("One change per visitor every 30 s. You can change the pages again in 30 s.");
  });

  it("another visitor's change that was too recent is said in plain words", () => {
    const s = stateWith(fleetWith(renders()));
    expect(pagesView(input({ state: reduce(s, { type: "intent-sent", intent: { type: "intent", id: "r1", name: "renders_transform", args: { name: "mirror" } }, at: T0 }) })).controls!.disabled).toBe(true); // pending
    const c = pagesView(input({ state: refusedWith(s, "the pages changed less than 10 s ago; try again") })).controls!;
    expect(c.refused).toBe("Another visitor just changed the pages. Try again in a few seconds.");
    expect(T.isPageText(c.refused!)).toBe(true);
  });

  it("any other refusal's reason is shown", () => {
    const s = refusedWith(stateWith(fleetWith(renders())), "nothing is set");
    expect(pagesView(input({ state: s })).controls!.refused).toBe("Not shown: nothing is set.");
  });

  it("while the countdown shows, a rate limit's refusal adds no second line", () => {
    const st = fleetWith(renders({ overlay: overlayOn }), { actions: [acted("renders_overlay", T0 - 1000)] });
    for (const reason of ["one change every 30 s", "the pages changed less than 10 s ago; try again"]) {
      const c = pagesView(input({ state: refusedWith(asViewer(stateWith(st)), reason) })).controls!;
      expect(c.note).not.toBeNull();
      expect(c.refused).toBeNull();
    }
    // with no countdown of its own to show, the limit is said
    expect(pagesView(input({ state: refusedWith(stateWith(fleetWith(renders())), "one change every 30 s") })).controls!.refused).toBe("One change per visitor every 30 s.");
  });
});

describe("Setup and the recorded table", () => {
  it("each half's Setup list: TEXT.md's items, from the host's build names (PROTOCOL.md), nothing for an item the host does not send", () => {
    const r = renders({
      build: {
        instance_type: "example-instance",
        kernel: "example-kernel",
        fcvm_commit: "abc123",
        kitesurf_commit: "f00dfeed00112233",
        bundle_sha256: "e".repeat(64),
        viewport: "1280x720",
        vcpus: "4",
        page_size: "2 MiB",
        recycle_mib: "4096",
        // names no host sends: never shown
        instance: "not-this",
        memory_mib: "1024",
        workerd: "v1.2",
        replay_protocol: "HTTP/2",
        warm_renders: "20",
      },
    });
    r.report!.sides["fcvm"] = side();
    r.report!.sides["kitesurf"] = side({ engines: 38 }, { in_flight: 38 });
    const v = pagesView(input({ state: stateWith(fleetWith(r)), frames: framesInit(), link: linkInit() }));
    expect(v.halves[0]!.setup.map((x) => x.text)).toEqual(["4 vCPU", "2 MiB pages", `one snapshot for all ${PAGES.length} pages`, "kernel example-kernel", "fcvm abc123", "16 renders in flight", "40 pinned CPUs a side", "example-instance"]);
    expect(v.halves[1]!.setup.map((x) => x.text)).toEqual(["commit f00dfeed0011", "release build", "38 engines", "engines recycled at 4 GiB", "38 renders in flight", "40 pinned CPUs a side", "example-instance"]);
    expect(v.halves[0]!.header).toBe("Our Chromium build in a new 4-vCPU microVM per render.");
    expect(v.halves[1]!.header).toBe("Release build on workerd, kept warm.");
    expect(v.halves[0]!.fast!.items).toHaveLength(5);
    expect(v.halves[1]!.fast).toBeNull();
  });

  it("the gain under What makes it fast is the recorded run's", () => {
    const summary = JSON.parse(readFileSync(new URL("../../../../bench/chromium/results/renders-20261231-summary.json", import.meta.url), "utf8")) as { regimes: { label: string; sides: { fcvm: { renders_per_s: number } } }[] };
    const rate = (label: string) => summary.regimes.find((x) => x.label === label)!.sides.fcvm.renders_per_s.toFixed(1);
    expect(T.linkedText(T.FAST_GAIN)).toBe(`Running alone, ${rate("alone-fcvm")} renders a second with our Chromium build, ${rate("alone-stock")} with the stock one (December 31, 2026).`);
  });

  it("the one table is RENDERS_REFERENCE's held regime, read from the object", () => {
    const held = RENDERS_REFERENCE.regimes.held;
    const rows = referenceRows();
    const f = held.sides.fcvm;
    const k = held.sides.kitesurf;
    expect(rows!.map((r) => r.label)).toEqual(["Renders a second", "One of each page", "CPU per render, mean", "In flight", "Failed"]);
    const n = (x: number, d = 0) => x.toLocaleString("en-US", { minimumFractionDigits: d, maximumFractionDigits: d });
    expect(rows!.map((r) => r.values)).toEqual([
      [n(f.rendersPerS, 1), n(k.rendersPerS, 1)],
      [`${n(f.pageMeanMs)} ms`, `${n(k.pageMeanMs)} ms`],
      [`${n(f.cpuMsPerRender)} ms`, `${n(k.cpuMsPerRender)} ms`],
      [n(f.inFlight), n(k.inFlight)],
      [`${n(f.failed)} of ${n(f.renders)}`, `${n(k.failed)} of ${n(k.renders)}`],
    ]);
    const v = pagesView(input());
    expect(v.reference.sub).toBe(`${RENDERS_REFERENCE.campaign}, ${RENDERS_REFERENCE.date}, ${RENDERS_REFERENCE.instanceType}, kernel ${RENDERS_REFERENCE.kernel}; both sides running at their limit.`);
    expect(v.reference.caption).toBe("This setup, on the replay");
    expect(v.reference.columns).toEqual(["fcvm", "Kitesurf"]);
  });
});

describe("a phone asks for less", () => {
  it("a larger time per tile from the host, and images less often", () => {
    expect(pagesView(input()).want).toBe(WANT_MS);
    expect(pagesView(input()).imageCapMs).toBe(IMAGE_CAP_MS);
    const p = pagesView(input({ phone: true }));
    expect(p.want).toBe(WANT_MS_PHONE);
    expect(p.imageCapMs).toBe(IMAGE_CAP_MS_PHONE);
    expect(WANT_MS_PHONE).toBeGreaterThan(WANT_MS);
    expect(IMAGE_CAP_MS_PHONE).toBeGreaterThan(IMAGE_CAP_MS);
  });
});

describe("every string the view holds is one of the mode's", () => {
  /**
   * Data shown as it came (ids, addresses, transform names), and the fleet's shared cards (the
   * sleep card and the Turnstile check, every mode's, with words of their own in core/view.ts).
   */
  const DATA_KEYS = new Set(["key", "side", "page", "url", "img", "href", "buildHref", "kind", "name", "sleep", "verify"]);
  function strings(v: unknown, key: string, out: string[]): void {
    if (DATA_KEYS.has(key)) return;
    if (typeof v === "string") out.push(v);
    else if (Array.isArray(v)) v.forEach((x) => strings(x, key, out));
    else if (v && typeof v === "object") {
      const o = v as Record<string, unknown>;
      if (o["data"] === true) return;
      // a text with a link on part of it is one string on the page
      if (typeof o["before"] === "string" && typeof o["link"] === "string" && typeof o["after"] === "string") {
        out.push(`${o["before"]}${o["link"]}${o["after"]}`, o["link"]);
        return;
      }
      for (const [k, x] of Object.entries(o)) strings(x, k, out);
    }
  }
  const unreachable = (() => {
    const urls = { v6: "wss://a/frames", v4: "wss://b/frames" };
    return linkFailed(linkFailed(linkStart(linkInit(), urls, T0 - 6000), urls, T0 - 3000), urls, T0 - 1000);
  })();
  const cases: [string, PagesInput][] = [
    ["live", input({ images: { [tileKey("fcvm", "example.com")]: loaded(SHA2) } })],
    ["phone", input({ phone: true })],
    ["unreachable", input({ link: unreachable, frames: framesInit() })],
    ["no host", input({ state: stateWith(fleetWith(null)), link: linkInit(), frames: framesInit() })],
    ["chromium only", input({ state: stateWith(fleetWith(renders({ overlay: { text: "a b", transform: "tilt", chromium_only: true, until: T0 + 9000, seq: 3 } }))) })],
  ];
  it.each(cases)("%s", (_n, inp) => {
    const out: string[] = [];
    strings(pagesView(inp), "", out);
    expect(out.length).toBeGreaterThan(5);
    expect(out.filter((s) => !T.isPageText(s))).toEqual([]);
  });
});

describe("the renders host is no host of the wall's", () => {
  it("other modes' words with only the renders host connected are those with no host at all", () => {
    const awake = (r: Renders | null) => fleetWith(r, { fleet: { ...fleet().fleet, hosts: [] } });
    expect(noneListedText(awake(renders({ draining: true })), "runs none", "phones")).toBe(noneListedText(awake(null), "runs none", "phones"));
    expect(noneListedText(awake(renders()), "runs none", "phones")).toBe("No GPU host is up yet. The phones start when one is.");
  });
});

describe("review fixes: the view", () => {
  it("stats older than PAGES_STATS_STALE_MS are not the socket's: the figures fall back to /live's report, with its age", () => {
    const fresh = report();
    fresh.sides["fcvm"] = side({ renders_per_s: 99 });
    // the socket's last stats arrived PAGES_STATS_STALE_MS + 1 ago; /live's copy arrived 1 s ago
    let f = framesInit();
    f = framesReduce(f, parseFrameMsg(JSON.stringify(hello))!, T0);
    f = framesReduce(f, parseFrameMsg(JSON.stringify({ type: "stats", at: T0 + HOST_AHEAD, report: fresh }))!, T0 - PAGES_STATS_STALE_MS - 1);
    const v = pagesView(input({ frames: f }));
    expect(v.centre.rate?.values[0]).toBe("23.0");
    expect(v.centre.age).toBe("1 s ago");
    const newer = { ...fresh, at: fresh.at + 1000 };
    const live = pagesView(input({ frames: framesReduce(f, parseFrameMsg(JSON.stringify({ type: "stats", at: T0 + HOST_AHEAD + 1000, report: newer }))!, T0) }));
    expect(live.centre.rate?.values[0]).toBe("99.0");
    expect(live.centre.age).toBeNull();
  });

  it("a tile with failed renders shows its time and the failed count beside it", () => {
    const r = report();
    r.tiles = r.tiles.map((t) => (t.page === "example.com" && t.side === "fcvm" ? { ...t, failed: 2 } : t));
    const t = tile(pagesView(input({ frames: framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: r }) })), "fcvm", "example.com");
    expect([t.time, t.line]).toEqual(["100 ms", ["VM 40", "2 failed"]]);
  });

  it("nothing blank: a side with under two levels says so on its curve; a roster with no pages says so", () => {
    const r = report();
    r.sides["fcvm"] = side({}, { curve: [{ in_flight: 1, renders_per_s: 1, render_ms: 1 }, { in_flight: 2, renders_per_s: 2, render_ms: 2 }] });
    r.sides["kitesurf"] = side({}, { curve: [{ in_flight: 1, renders_per_s: 1, render_ms: 1 }] });
    const c = pagesView(input({ frames: framesWith(hello, { type: "stats", at: T0 + HOST_AHEAD, report: r }) })).centre.curve!;
    expect(c.sides[0].waiting).toBeNull();
    expect(c.sides[0].rate).not.toBeNull();
    expect(c.sides[1]).toMatchObject({ rate: null, waiting: T.NOT_IN_TEXT.curveWaiting });
    const none = pagesView(input({ state: stateWith(fleetWith(renders({ pages: [] }))) }));
    expect(none.halves).toEqual([]);
    expect(none.empty).toBe(T.NOT_IN_TEXT.noPages);
  });

  it("curve lines: no NaN when every level is 0, and no spread of a long list", () => {
    const zero = curveLines([{ in_flight: 0, renders_per_s: 0, render_ms: 0 }, { in_flight: 0, renders_per_s: 0, render_ms: 0 }])!;
    expect(`${zero.rate} ${zero.time}`).not.toMatch(/NaN|Infinity/);
    const long = Array.from({ length: 300_000 }, (_, i) => ({ in_flight: i, renders_per_s: i, render_ms: i }));
    expect(() => curveLines(long)).not.toThrow();
  });

  it("What is this?: TEXT.md's lines, the CPUs from the data and the hold from the search's constant", () => {
    const w = pagesView(input()).whatIs;
    expect(w.label).toBe("What is this?");
    expect(w.lines).toEqual([
      `The ${PAGES.length} pages are the ones Cloudflare published Kitesurf figures for, captured once and replayed from this host. Each name links to the live site.`,
      "Left: each render restores a Firecracker microVM from a snapshot of our running Chromium build. The restore is inside every time shown.",
      "Right: Kitesurf from Cloudflare's public repository, a release build on workerd, warmed before the first render. It is not Cloudflare's hosted Browser Run, whose isolate limits are not public.",
      "Each side has the same 40 pinned CPUs and raises its renders in flight until they are full or render time spikes, then backs off. After a back-off a side holds for 5 minutes, then tries one more.",
      "Text or a transform you add is put into the pages before they are rendered. Tilt is applied on the left only: Kitesurf doesn't render it.",
    ]);
  });

  it("under the wall: Recorded runs, the not-live line, and no table when the reference has no held row", () => {
    const ref = pagesView(input()).reference;
    expect(ref.heading).toBe("Recorded runs");
    expect(T.linkedText(ref.notLive)).toBe("Not live. From the benchmark report.");
    expect(ref.rows).not.toBeNull();
    const empty = referenceView({ ...RENDERS_REFERENCE, regimes: {} });
    expect(empty.rows).toBeNull();
    expect(empty.none).toBe("No recorded run of this setup yet.");
  });

  it("a rate-limit refusal reads as the limit; other refusals say why", () => {
    let s = stateWith(fleetWith(renders()));
    s = reduce(s, { type: "intent-sent", intent: { type: "intent", id: "r1", name: "renders_transform", args: { name: "mirror" } }, at: T0 });
    s = reduce(s, { type: "message", text: JSON.stringify({ type: "receipt", id: "r1", outcome: "refused", reason: "one change every 2 s", version: 1 }), at: T0 });
    expect(pagesView(input({ state: s })).controls!.refused).toBe("One change per visitor every 2 s.");
  });

  it("the table's row labels TEXT.md does not give are listed apart, and the tab title is the mode's title", () => {
    expect([T.NOT_IN_TEXT.oneOfEachPage, T.NOT_IN_TEXT.failedRow]).toEqual(["One of each page", "Failed"]);
    expect([T.ROW_ONE_OF_EACH, T.ROW_FAILED]).toEqual([T.NOT_IN_TEXT.oneOfEachPage, T.NOT_IN_TEXT.failedRow]);
    const page = readFileSync(new URL("../../app/page.tsx", import.meta.url), "utf8");
    const comp = readFileSync(new URL("../../app/_wall/Pages.tsx", import.meta.url), "utf8");
    expect(page).toMatch(/pages: pagesText\.TITLE/);
    expect(comp).toMatch(/document\.title = pagesText\.TITLE/);
  });

  it("the hold the page adds to a back-off is the search's own default (renders_search.rs)", () => {
    const src = readFileSync(new URL("../../../core/src/renders_search.rs", import.meta.url), "utf8");
    const m = /impl Default for SearchParams[\s\S]*?hold_ms: ([\d_]+),/.exec(src);
    expect(Number(m![1]!.replace(/_/g, ""))).toBe(SEARCH_HOLD_MS);
  });
});
