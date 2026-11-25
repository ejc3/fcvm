// Pages mode's two lifecycles as tables, each row run against the production constants: the frame
// socket's attempts (core/pages-frames.ts, "The socket's attempts") and a tile's image fetch
// ("A tile's image fetch"). The tables here are the ones written in those comments.
import { describe, expect, it } from "vitest";
import { reconnectDelayMs, frameOpenDeadlineMs } from "../net.ts";
import {
  framesInit,
  framesReduce,
  IMAGE_FETCH_DEADLINE_MS,
  imageDue,
  imageExpire,
  imageFetched,
  imageReset,
  imageSettled,
  LINK_SILENT_MS,
  linkClosed,
  linkFailed,
  linkInit,
  linkOpened,
  linkReach,
  linkRetry,
  linkSilentAt,
  linkStart,
  MARKS_KEPT,
  NO_IMAGE,
  pagesStep,
  parseFrameMsg,
  STABLE_OPEN_MS,
  tileKey,
  type FramesState,
  type LinkState,
  type LinkUrls,
  type TileImage,
} from "../pages-frames.ts";
import { MAX_CURVE_POINTS, MAX_PAGES, parseRenders, parseRendersReport } from "../protocol.ts";

const URLS: LinkUrls = { v6: "wss://h/frames", v4: "wss://h-v4/frames" };
const ROSTER = new Set([tileKey("fcvm", "p"), tileKey("kitesurf", "p")]);
const HELLO = { type: "hello", v: 1, pages: [{ id: "p", url: "https://example.com/" }], sides: ["fcvm", "kitesurf"], shot: "/shot/{side}/{page}/{sha256}.jpg" };
const msg = (o: object) => parseFrameMsg(JSON.stringify(o))!;
const stats = (at: number) => msg({ type: "stats", at, report: { at } });
const render = (seq: number, at: number) => msg({ type: "render", side: "fcvm", page: "p", seq, at, ms: 100, ok: true, sha256: "a".repeat(64), bytes: 1, level: 1, skipped: 0 });

/** A page that has seen the host's report at host time 1,000 and a render (seq 9, at 1,000). */
function seen(): FramesState {
  let f = framesInit();
  for (const m of [msg(HELLO), stats(1000), render(9, 1000)]) f = framesReduce(f, m, 0, ROSTER);
  return f;
}

type Outcome = "handshake fails" | "handshake never answers" | "opens, closes before stable" | "opens, stays silent" | "opens, fresh messages for STABLE_OPEN_MS, then closes" | "opens, fresh messages for STABLE_OPEN_MS, then silent" | "opens, only stats and renders it has already";

/**
 * One attempt with an outcome, from `t`: the state after the attempt ends and when it ended. Every
 * message goes through pagesStep, as the client sends it; a close comes from the host, or from the
 * client at linkSilentAt.
 */
function attempt(l0: LinkState, f0: FramesState, outcome: Outcome, t: number): { l: LinkState; f: FramesState; t: number } {
  let l = l0;
  let f = f0;
  const deliver = (m: ReturnType<typeof msg>, at: number) => {
    const r = pagesStep({ frames: f, link: l }, m, at, ROSTER);
    f = r.frames;
    l = r.link;
  };
  switch (outcome) {
    case "handshake fails":
      return { l: linkFailed(l, URLS, t + 10), f, t: t + 10 };
    case "handshake never answers": {
      const end = t + frameOpenDeadlineMs(l.round);
      return { l: linkFailed(l, URLS, end), f, t: end };
    }
    case "opens, closes before stable":
      l = linkOpened(l, t + 10);
      deliver(msg(HELLO), t + 20);
      deliver(stats(f.stats!.at + 1000), t + 30);
      return { l: linkClosed(l, URLS, t + 1000), f, t: t + 1000 };
    case "opens, stays silent": {
      l = linkOpened(l, t + 10);
      const end = linkSilentAt(l)!;
      return { l: linkClosed(l, URLS, end), f, t: end };
    }
    case "opens, fresh messages for STABLE_OPEN_MS, then closes":
    case "opens, fresh messages for STABLE_OPEN_MS, then silent": {
      l = linkOpened(l, t + 10);
      deliver(msg(HELLO), t + 20);
      let at = t + 30;
      let hostAt = f.stats!.at;
      for (; at <= t + 30 + STABLE_OPEN_MS; at += 1000) deliver(stats((hostAt += 1000)), at);
      const end = outcome.endsWith("closes") ? at : linkSilentAt(l)!;
      return { l: linkClosed(l, URLS, end), f, t: end };
    }
    case "opens, only stats and renders it has already": {
      l = linkOpened(l, t + 10);
      // the host's latest on every new connection, whatever its age, and nothing after it
      deliver(msg(HELLO), t + 20);
      deliver(stats(f.stats!.at), t + 30);
      deliver(render(9, 1000), t + 40);
      const end = linkSilentAt(l)!;
      return { l: linkClosed(l, URLS, end), f, t: end };
    }
  }
}

/**
 * The table (core/pages-frames.ts, "The socket's attempts"): what follows an attempt that ended
 * one way, from the first name of a round. `next` is the name the next attempt uses at once, or
 * "wait" (the round's delay, then both names again); `reset` is whether the round starts over.
 */
const LINK_TABLE: { outcome: Outcome; failure: boolean; next: "other name" | "same name"; reset: boolean }[] = [
  { outcome: "handshake fails", failure: true, next: "other name", reset: false },
  { outcome: "handshake never answers", failure: true, next: "other name", reset: false },
  { outcome: "opens, closes before stable", failure: true, next: "other name", reset: false },
  { outcome: "opens, stays silent", failure: true, next: "other name", reset: false },
  { outcome: "opens, only stats and renders it has already", failure: true, next: "other name", reset: false },
  { outcome: "opens, fresh messages for STABLE_OPEN_MS, then closes", failure: false, next: "same name", reset: true },
  { outcome: "opens, fresh messages for STABLE_OPEN_MS, then silent", failure: false, next: "same name", reset: true },
];

describe("the frame socket's attempts, row by row (production constants)", () => {
  it.each(LINK_TABLE)("$outcome: next $next, round reset $reset", ({ outcome, failure, next, reset }) => {
    // a round already one failure in, so a reset shows
    const start = { ...linkStart(linkInit(), URLS, 0), round: 1 };
    const { l, t } = attempt(start, seen(), outcome, 0);
    if (next === "other name") expect(l).toMatchObject({ phase: "connecting", family: "v4", round: 1 });
    else expect(l).toMatchObject({ phase: "connecting", family: "v6", round: 0 });
    expect(l.round === 0).toBe(reset);
    if (!failure) return;
    // the same outcome on the other name: a wait of the round's delay, then both names again
    const after = attempt(l, seen(), outcome, t);
    expect(after.l).toMatchObject({ phase: "waiting", until: after.t + reconnectDelayMs(1), round: 2 });
    expect(linkRetry(after.l, URLS, after.l.until!)).toMatchObject({ phase: "connecting", family: "v6", round: 2 });
  });

  it.each(LINK_TABLE.filter((r) => r.failure))("$outcome, every time: tiles say unreachable within two attempts' time", ({ outcome }) => {
    let l = linkStart(linkInit(), URLS, 0);
    let f = seen();
    let t = 0;
    let n = 0;
    while (linkReach(l) !== "unreachable") {
      ({ l, f, t } = attempt(l, f, outcome, t));
      n++;
      expect(n).toBeLessThanOrEqual(2);
    }
    expect(t).toBeLessThanOrEqual(2 * Math.max(frameOpenDeadlineMs(0), LINK_SILENT_MS + 10));
  });

  it("a stalled host's report, received again on a new connection, does not count as live (statsAt kept)", () => {
    const f = seen();
    const again = framesReduce(f, stats(1000), 50_000, ROSTER);
    expect(again.statsAt).toBe(f.statsAt);
    expect(framesReduce(f, stats(2000), 50_000, ROSTER).statsAt).toBe(50_000);
  });
});

/**
 * The table (core/pages-frames.ts, "A tile's image fetch"): each row from a tile that wants image A
 * and fetches it with token 1 at t = 0.
 */
describe("a tile's image fetch, row by row (production constants)", () => {
  const A = "a".repeat(64);
  const B = "b".repeat(64);
  const CAP = 1000;
  const fetchedA = (): TileImage => imageFetched({ ...NO_IMAGE, want: A }, A, 1, 0);

  it("settles in time: the image loads, the tile is free, no failure", () => {
    const img = imageSettled(fetchedA(), 1, "load", "https://h/a.jpg");
    expect(img).toMatchObject({ loaded: A, loadedSrc: "https://h/a.jpg", failures: 0, pending: null });
  });

  it("never settles: at the deadline its handlers are dropped, one failure counts, and the tile fetches again under the cap", () => {
    const img = fetchedA();
    expect(imageDue(img, IMAGE_FETCH_DEADLINE_MS - 1, CAP)).toEqual({ sha: null, at: IMAGE_FETCH_DEADLINE_MS });
    expect(imageExpire(img, IMAGE_FETCH_DEADLINE_MS - 1)).toBe(img);
    const expired = imageExpire(img, IMAGE_FETCH_DEADLINE_MS);
    expect(expired).toMatchObject({ pending: null, failures: 1, failed: A });
    expect(imageDue(expired, IMAGE_FETCH_DEADLINE_MS, CAP)).toEqual({ sha: A, at: IMAGE_FETCH_DEADLINE_MS });
    // its late answer changes nothing
    expect(imageSettled(expired, 1, "load", "https://h/a.jpg")).toBe(expired);
  });

  it("settles after a newer hash arrived: the image it fetched is shown, then the newer one is fetched", () => {
    const img = imageSettled({ ...fetchedA(), want: B }, 1, "load", "https://h/a.jpg");
    expect(img.loaded).toBe(A);
    expect(imageDue(img, CAP, CAP)).toEqual({ sha: B, at: CAP });
  });

  it("errors late (after its deadline): the failure is counted once", () => {
    const expired = imageExpire(fetchedA(), IMAGE_FETCH_DEADLINE_MS);
    expect(imageSettled(expired, 1, "error", null)).toBe(expired);
    expect(expired.failures).toBe(1);
  });

  it("settles after stop(): ignored", () => {
    const stopped = imageReset(fetchedA());
    expect(imageSettled(stopped, 1, "load", "https://h/a.jpg")).toBe(stopped);
  });

  it("settles after stop() then start(), with a new fetch out: only the new fetch's answer counts", () => {
    const restarted = imageFetched(imageReset(fetchedA()), A, 2, 5000);
    expect(imageSettled(restarted, 1, "load", "https://h/old.jpg")).toBe(restarted);
    expect(imageSettled(restarted, 2, "load", "https://h/a.jpg").loadedSrc).toBe("https://h/a.jpg");
  });

  it("one fetch a tile at a time: none is due while one is out", () => {
    expect(imageDue({ ...fetchedA(), want: B }, 2 * CAP, CAP).sha).toBeNull();
  });
});

describe("closure fixes", () => {
  it("N2: a host whose seq starts over (a replaced host) still draws a mark per render; a repeat is the same seq and time", () => {
    let f = framesReduce(framesInit(), msg(HELLO), 0, ROSTER);
    f = framesReduce(f, render(100_000, 1000), 0, ROSTER);
    for (let i = 1; i <= 20; i++) f = framesReduce(f, render(i, 1000 + i * 100), 0, ROSTER);
    expect(f.tiles[tileKey("fcvm", "p")]!.marks).toHaveLength(21);
    f = framesReduce(f, render(20, 3000), 0, ROSTER);
    expect(f.tiles[tileKey("fcvm", "p")]!.marks).toHaveLength(21);
    expect(MARKS_KEPT).toBeGreaterThan(21);
  });

  it("N6: the curve keeps its last levels, where the limit is", () => {
    const curve = Array.from({ length: 1000 }, (_, i) => ({ in_flight: i + 1, renders_per_s: 1, render_ms: 1 }));
    const r = parseRendersReport({ at: 1, sides: { fcvm: { search: { in_flight: 1, phase: "adding", curve }, renders_per_s: 1, cpus_busy: 1, done: 1, failed: 0, since: 0 } } }, "r");
    const kept = r.sides["fcvm"]!.search.curve;
    expect(kept).toHaveLength(MAX_CURVE_POINTS);
    expect(kept.at(-1)!.in_flight).toBe(1000);
  });

  it("N7: state.renders.pages is capped", () => {
    const r = parseRenders({
      host: "h",
      pages: Array.from({ length: 10_000 }, (_, i) => ({ id: `p${i}`, url: "https://example.com/" })),
      cpus: 40,
      confined: true,
      transforms: { both: [], chromium_only: [] },
      max_overlay_chars: 40,
      change_interval_s: 30,
    })!;
    expect(r.pages).toHaveLength(MAX_PAGES);
  });

  it("N8: hello.sides holds only the two sides, once each", () => {
    const h = msg({ ...HELLO, sides: [...Array.from({ length: 10_000 }, () => "fcvm"), "kitesurf", "other"] });
    expect(h.type === "hello" && h.sides).toEqual(["fcvm", "kitesurf"]);
  });
});
