import { describe, expect, it } from "vitest";
import {
  framesInit,
  framesReduce,
  hostNowOf,
  imageDue,
  linkClosed,
  linkFailed,
  linkHeard,
  linkInit,
  linkOpened,
  linkReach,
  linkRetry,
  linkStart,
  MARKS_KEPT,
  parseFrameMsg,
  shotUrl,
  STABLE_OPEN_MS,
  tileKey,
  wantMessage,
  type FrameMsg,
  type LinkUrls,
} from "../pages-frames.ts";
import { MAX_CURVE_POINTS, MAX_PAGES, MAX_SETUP_ENTRIES, parseRendersReport, ProtocolError } from "../protocol.ts";

const HELLO = { type: "hello", v: 1, pages: [{ id: "example.com", url: "https://example.com/" }], sides: ["fcvm", "kitesurf"], shot: "/shot" };
const SHA = "a".repeat(64);
const SHA2 = "b".repeat(64);
const render = (over: Record<string, unknown> = {}) => ({ type: "render", side: "fcvm", page: "example.com", seq: 1, at: 10_000, ms: 288.8, ok: true, sha256: SHA, bytes: 17377, level: 15, skipped: 0, ...over });
const parse = (o: unknown): FrameMsg => parseFrameMsg(JSON.stringify(o))!;

describe("the frame socket's messages (contract v1)", () => {
  it("reads hello, render and stats", () => {
    expect(parse(HELLO)).toEqual({ type: "hello", v: 1, pages: HELLO.pages, sides: ["fcvm", "kitesurf"], shot: HELLO.shot, at: null });
    expect(parse({ ...HELLO, at: 9_000 })).toMatchObject({ type: "hello", at: 9_000 });
    expect(parse(render())).toEqual({ type: "render", side: "fcvm", page: "example.com", seq: 1, at: 10_000, ms: 288.8, restoreMs: null, ok: true, sha256: SHA, grant: null, bytes: 17377, level: 15, skipped: 0, error: null });
    expect(parse(render({ grant: "v1.9.image.1.2.mac" }))).toMatchObject({ grant: "v1.9.image.1.2.mac" });
    expect(parse(render({ grant: 7 }))).toMatchObject({ grant: null });
    const failed = parse(render({ ok: false, sha256: undefined, bytes: undefined, error: "timeout" }));
    expect(failed).toMatchObject({ ok: false, sha256: null, bytes: null, error: "timeout" });
    const st = parse({ type: "stats", at: 11_000, report: { at: 11_000, tiles: [], overlay_seq: 3 } });
    expect(st).toMatchObject({ type: "stats", at: 11_000, report: { at: 11_000, overlay_seq: 3 } });
  });

  it("reads a render's restore time, and a render without one or with one that is no time", () => {
    expect(parse(render({ restore_ms: 96.4 }))).toMatchObject({ restoreMs: 96.4 });
    for (const restore_ms of [undefined, null, "96", -1]) expect(parse(render({ restore_ms }))).toMatchObject({ seq: 1, restoreMs: null });
  });

  it("reads since when a tile has a render out, and that it has none", () => {
    expect(parse({ type: "rendering", side: "fcvm", page: "example.com", since: 9_000 })).toEqual({ type: "rendering", side: "fcvm", page: "example.com", since: 9_000 });
    expect(parse({ type: "rendering", side: "fcvm", page: "example.com", since: null })).toMatchObject({ since: null });
    expect(() => parse({ type: "rendering", side: "fcvm", page: "example.com", since: "now" })).toThrow(ProtocolError);
  });

  it("ignores a type it does not know and fields it does not know", () => {
    expect(parseFrameMsg(JSON.stringify({ type: "later", x: 1 }))).toBeNull();
    expect(parse({ ...render(), extra: { a: 1 } })).toMatchObject({ type: "render", seq: 1 });
  });

  it("refuses a render whose image hash is not 64 hex digits", () => {
    expect(() => parse(render({ sha256: "../x" }))).toThrow(ProtocolError);
    expect(() => parseFrameMsg("{")).toThrow(ProtocolError);
  });

  it("asks for a time per tile, and makes an image's address from the socket's", () => {
    expect(JSON.parse(wantMessage(2000))).toEqual({ type: "want", per_tile_ms: 2000 });
    expect(shotUrl("wss://renders-h1.example.test/frames", HELLO.shot)).toBe("https://renders-h1.example.test/shot");
    expect(shotUrl("ws://localhost:1234/frames?x=1", HELLO.shot)).toBe("http://localhost:1234/shot");
    expect(shotUrl("ftp://x/frames", HELLO.shot)).toBeNull();
  });
});

describe("the tile model", () => {
  const T0 = 1_000;
  const s0 = framesReduce(framesInit(), parse(HELLO), T0);

  it("keeps each tile's last render and one mark per render", () => {
    let s = framesReduce(s0, parse(render()), T0 + 10);
    s = framesReduce(s, parse(render({ seq: 2, at: 10_400, ms: 300, sha256: SHA2 })), T0 + 410);
    const t = s.tiles[tileKey("fcvm", "example.com")]!;
    expect(t).toMatchObject({ seq: 2, ms: 300, ok: true, sha: SHA2, lastOkSha: SHA2 });
    expect(t.marks.map((m) => [m.at, m.ms, m.kind])).toEqual([
      [10_000, 288.8, "ok"],
      [10_400, 300, "ok"],
    ]);
  });

  it("holds since when each roster tile renders until the host says it is over or a new connection begins", () => {
    const key = tileKey("fcvm", "example.com");
    const roster = new Set([key]);
    const out = (since: number | null, page = "example.com") => parse({ type: "rendering", side: "fcvm", page, since });
    let s = framesReduce(s0, out(9_000), T0, roster);
    s = framesReduce(s, out(9_000, "other.example"), T0, roster);
    expect(s.rendering).toEqual({ [key]: 9_000 });
    expect(framesReduce(s, out(null), T0, roster).rendering).toEqual({});
    expect(framesReduce(s, parse(HELLO), T0, roster).rendering).toEqual({});
  });

  it("draws skipped renders as skipped marks, never as fewer renders", () => {
    const s = framesReduce(s0, parse(render({ skipped: 3 })), T0);
    const kinds = s.tiles[tileKey("fcvm", "example.com")]!.marks.map((m) => m.kind);
    expect(kinds).toEqual(["skipped", "skipped", "skipped", "ok"]);
  });

  it("marks a failed render, and keeps the last image that rendered", () => {
    let s = framesReduce(s0, parse(render()), T0);
    s = framesReduce(s, parse(render({ seq: 2, ok: false, sha256: undefined, bytes: undefined, error: "timeout" })), T0);
    const t = s.tiles[tileKey("fcvm", "example.com")]!;
    expect(t.marks.at(-1)!.kind).toBe("failed");
    expect(t).toMatchObject({ ok: false, sha: null, lastOkSha: SHA, error: "timeout" });
  });

  it("keeps a bounded number of marks", () => {
    let s = s0;
    for (let i = 0; i < MARKS_KEPT + 20; i++) s = framesReduce(s, parse(render({ seq: i, at: 10_000 + i })), T0);
    expect(s.tiles[tileKey("fcvm", "example.com")]!.marks).toHaveLength(MARKS_KEPT);
  });

  it("takes the figures from stats, and the host's clock from the quickest message", () => {
    let s = framesReduce(s0, parse({ type: "stats", at: 50_000, report: { at: 50_000 } }), 1_000);
    expect(s.stats?.at).toBe(50_000);
    expect(s.statsAt).toBe(1_000);
    // a later message that took longer to arrive does not move the clock back
    s = framesReduce(s, parse(render({ at: 51_000 })), 2_500);
    expect(hostNowOf(s, 3_000)).toBe(52_000);
  });
});

describe("an image is fetched when its hash changes, and no more often than the cap", () => {
  const img = { want: SHA, grant: "g", shown: null, fetchedAt: null, loaded: null, failed: null, loadedSrc: null, failures: 0, pending: null };
  it("fetches a new hash at once the first time", () => {
    expect(imageDue(img, 1000, 1000)).toEqual({ sha: SHA, at: 1000 });
  });
  it("fetches nothing without a grant: the tile's next render brings one", () => {
    expect(imageDue({ ...img, grant: null }, 1000, 1000)).toEqual({ sha: null, at: null });
  });
  it("fetches nothing for the hash it shows", () => {
    expect(imageDue({ ...img, shown: SHA, fetchedAt: 0 }, 5000, 1000)).toEqual({ sha: null, at: null });
  });
  it("after a failed fetch, tries the newest hash again at its next turn under the cap", () => {
    const failed = { ...img, shown: SHA, fetchedAt: 1000, failed: SHA, failures: 1 };
    expect(imageDue(failed, 1500, 1000)).toEqual({ sha: null, at: 2000 });
    expect(imageDue(failed, 2000, 1000)).toEqual({ sha: SHA, at: 2000 });
  });
  it("waits out the cap for the next hash, then fetches the latest", () => {
    const shown = { ...img, shown: SHA, fetchedAt: 1000, want: SHA2 };
    expect(imageDue(shown, 1500, 1000)).toEqual({ sha: null, at: 2000 });
    expect(imageDue(shown, 2000, 1000)).toEqual({ sha: SHA2, at: 2000 });
  });
});

describe("the socket: the IPv6 name, then the IPv4 one", () => {
  const both: LinkUrls = { v6: "wss://h/frames", v4: "wss://h-v4/frames" };

  it("tries IPv6 first, then IPv4 at once when it fails, then waits and starts over", () => {
    let l = linkStart(linkInit(), both, 0);
    expect(l).toMatchObject({ phase: "connecting", family: "v6", url: both.v6 });
    expect(linkReach(l)).toBe("connecting");
    l = linkFailed(l, both, 100);
    expect(l).toMatchObject({ phase: "connecting", family: "v4", url: both.v4 });
    expect(linkReach(l)).toBe("connecting");
    l = linkFailed(l, both, 200);
    expect(l).toMatchObject({ phase: "waiting", until: 700 });
    expect(linkReach(l)).toBe("unreachable");
    l = linkRetry(l, both, 700);
    expect(l).toMatchObject({ phase: "connecting", family: "v6" });
    expect(linkReach(l)).toBe("unreachable");
    l = linkFailed(linkFailed(l, both, 800), both, 900);
    expect(l).toMatchObject({ phase: "waiting", until: 1900 });
  });

  it("keeps the family that opened, and goes back to it at once after a close", () => {
    let l = linkFailed(linkStart(linkInit(), both, 0), both, 100);
    l = linkOpened(l, 150);
    expect(l).toMatchObject({ phase: "open", family: "v4" });
    // open, but no news yet: not shown open
    expect(linkReach(l)).toBe("connecting");
    // fresh messages for STABLE_OPEN_MS: it worked
    l = linkHeard(l, 160);
    expect(linkReach(l)).toBe("open");
    l = linkHeard(l, 160 + STABLE_OPEN_MS);
    l = linkClosed(l, both, 150 + STABLE_OPEN_MS);
    expect(l).toMatchObject({ phase: "connecting", family: "v4" });
    expect(linkReach(l)).toBe("connecting");
    l = linkFailed(l, both, 250 + STABLE_OPEN_MS);
    expect(l).toMatchObject({ phase: "connecting", family: "v6" });
  });

  it("uses the one name there is, and none without a name", () => {
    expect(linkStart(linkInit(), { v6: null, v4: "wss://h-v4/frames" }, 0)).toMatchObject({ family: "v4" });
    expect(linkStart(linkInit(), { v6: null, v4: null }, 0)).toMatchObject({ phase: "none" });
    expect(linkReach(linkInit())).toBe("none");
  });
});

describe("review fixes: the frame model is bounded and ignores what is not its own", () => {
  const T0 = 1_000;

  it("a render's skipped count is clamped in the parser, so a huge one cannot hang the page", () => {
    const m = parse(render({ skipped: 1e15 }));
    expect(m.type === "render" && m.skipped).toBe(MARKS_KEPT);
    const t0 = Date.now();
    const s = framesReduce(framesReduce(framesInit(), parse(HELLO), T0), m, T0);
    expect(Date.now() - t0).toBeLessThan(500);
    expect(s.tiles[tileKey("fcvm", "example.com")]!.marks).toHaveLength(MARKS_KEPT);
  });

  it("a render for a side or a page outside the roster adds no tile", () => {
    const roster = new Set([tileKey("fcvm", "example.com"), tileKey("kitesurf", "example.com")]);
    let s = framesReduce(framesInit(), parse(HELLO), T0);
    for (let i = 0; i < 10_000; i++) s = framesReduce(s, parse(render({ page: `made-up-${i}`, seq: i })), T0, roster);
    s = framesReduce(s, parse(render({ side: "other" })), T0, roster);
    expect(Object.keys(s.tiles)).toEqual([]);
    s = framesReduce(s, parse(render()), T0, roster);
    expect(Object.keys(s.tiles)).toEqual([tileKey("fcvm", "example.com")]);
  });

  it("a render sent again after a reconnect (the same seq) adds no mark, and keeps the image", () => {
    let s = framesReduce(framesReduce(framesInit(), parse(HELLO), T0), parse(render({ seq: 5 })), T0);
    s = framesReduce(s, parse(render({ seq: 5, sha256: SHA2 })), T0);
    const t = s.tiles[tileKey("fcvm", "example.com")]!;
    expect(t.marks).toHaveLength(1);
    expect(t.lastOkSha).toBe(SHA2);
    s = framesReduce(s, parse(render({ seq: 6 })), T0);
    expect(s.tiles[tileKey("fcvm", "example.com")]!.marks).toHaveLength(2);
  });
});

describe("review fixes: a socket that opens and closes at once waits like a failure", () => {
  const both: LinkUrls = { v6: "wss://h/frames", v4: "wss://h-v4/frames" };

  it("closed soon after it opened: not straight back, and the waits grow; closed after staying open: at once", () => {
    let l = linkOpened(linkStart(linkInit(), both, 0), 10);
    l = linkClosed(l, both, 110); // open 100 ms
    // the other name at once, as after any failure, then a wait
    expect(l).toMatchObject({ phase: "connecting", family: "v4" });
    l = linkFailed(l, both, 120);
    expect(l.phase).toBe("waiting");
    const first = l.until! - 120;
    l = linkOpened(linkRetry(l, both, l.until!), l.until! + 5);
    l = linkClosed(l, both, l.since + 100);
    l = linkFailed(l, both, l.since + 10);
    expect(l.phase).toBe("waiting");
    expect(l.until! - l.since).toBeGreaterThan(first);
    // a socket whose fresh messages spanned STABLE_OPEN_MS: the round starts over, the same family at once
    l = linkOpened(linkRetry(l, both, l.until!), l.until! + 5);
    l = linkHeard(linkHeard(l, l.since + 1), l.since + 1 + STABLE_OPEN_MS);
    l = linkClosed(l, both, l.since + STABLE_OPEN_MS + 2);
    expect(l).toMatchObject({ phase: "connecting", round: 0 });
    expect(linkReach(l)).toBe("connecting");
  });
});

describe("review fixes: what the host sends is capped where it is read", () => {
  it("curve points, tiles, sides, setup entries and pages", () => {
    const side = (setup: Record<string, string>) => ({
      search: { in_flight: 1, phase: "adding", curve: Array.from({ length: 10_000 }, (_, i) => ({ in_flight: i, renders_per_s: 1, render_ms: 1 })) },
      renders_per_s: 1, cpus_busy: 1, done: 1, failed: 0, since: 0, setup,
    });
    const many = Object.fromEntries(Array.from({ length: 1000 }, (_, i) => [`k${i}`, "v"]));
    const r = parseRendersReport(
      {
        at: 1,
        sides: { fcvm: side(many), kitesurf: side({}), other: side({}) },
        tiles: Array.from({ length: 100_000 }, (_, i) => ({ page: `p${i}`, side: "fcvm", state: "rendering", renders_per_s: 1, done: 1, failed: 0 })),
      },
      "report",
    );
    expect(Object.keys(r.sides).sort()).toEqual(["fcvm", "kitesurf"]);
    expect(r.sides["fcvm"]!.search.curve.length).toBe(MAX_CURVE_POINTS);
    expect(Object.keys(r.sides["fcvm"]!.setup).length).toBe(MAX_SETUP_ENTRIES);
    expect(r.tiles.length).toBe(2 * MAX_PAGES);
    const hello = parse({ ...HELLO, pages: Array.from({ length: 10_000 }, (_, i) => ({ id: `p${i}`, url: "https://example.com/" })) });
    expect(hello.type === "hello" && hello.pages.length).toBe(MAX_PAGES);
  });
});
