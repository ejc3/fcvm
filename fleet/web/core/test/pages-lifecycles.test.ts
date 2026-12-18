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
  linkHeard,
  linkStart,
  MARKS_KEPT,
  NO_IMAGE,
  frameIsFresh,
  pagesStep,
  parseFrameMsg,
  shotBase,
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
function attempt(l0: LinkState, f0: FramesState, outcome: Outcome, t: number, sample: (l: LinkState) => void = () => {}): { l: LinkState; f: FramesState; t: number } {
  let l = l0;
  let f = f0;
  const deliver = (m: ReturnType<typeof msg>, at: number) => {
    const r = pagesStep({ frames: f, link: l }, m, at, ROSTER);
    f = r.frames;
    l = r.link;
    sample(l);
  };
  const opened = (at: number) => {
    l = linkOpened(l, at);
    sample(l);
    return l;
  };
  switch (outcome) {
    case "handshake fails":
      return { l: linkFailed(l, URLS, t + 10), f, t: t + 10 };
    case "handshake never answers": {
      const end = t + frameOpenDeadlineMs(l.round);
      return { l: linkFailed(l, URLS, end), f, t: end };
    }
    case "opens, closes before stable":
      opened(t + 10);
      deliver(msg(HELLO), t + 20);
      deliver(stats(f.stats!.at + 1000), t + 30);
      return { l: linkClosed(l, URLS, t + 1000), f, t: t + 1000 };
    case "opens, stays silent": {
      opened(t + 10);
      const end = linkSilentAt(l)!;
      return { l: linkClosed(l, URLS, end), f, t: end };
    }
    case "opens, fresh messages for STABLE_OPEN_MS, then closes":
    case "opens, fresh messages for STABLE_OPEN_MS, then silent": {
      opened(t + 10);
      deliver(msg(HELLO), t + 20);
      let at = t + 30;
      let hostAt = f.stats!.at;
      for (; at <= t + 30 + STABLE_OPEN_MS; at += 1000) deliver(stats((hostAt += 1000)), at);
      const end = outcome.endsWith("closes") ? at : linkSilentAt(l)!;
      return { l: linkClosed(l, URLS, end), f, t: end };
    }
    case "opens, only stats and renders it has already": {
      opened(t + 10);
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
const LINK_TABLE: { outcome: Outcome; failure: boolean; news: boolean; next: "other name" | "same name"; reset: boolean }[] = [
  { outcome: "handshake fails", failure: true, news: false, next: "other name", reset: false },
  { outcome: "handshake never answers", failure: true, news: false, next: "other name", reset: false },
  { outcome: "opens, closes before stable", failure: true, news: true, next: "other name", reset: false },
  { outcome: "opens, stays silent", failure: true, news: false, next: "other name", reset: false },
  { outcome: "opens, only stats and renders it has already", failure: true, news: false, next: "other name", reset: false },
  { outcome: "opens, fresh messages for STABLE_OPEN_MS, then closes", failure: false, news: true, next: "same name", reset: true },
  { outcome: "opens, fresh messages for STABLE_OPEN_MS, then silent", failure: false, news: true, next: "same name", reset: true },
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

  it("a first-time viewer of a stalled host: the report and renders it kept are not news, so the socket is never shown open (#2160)", () => {
    // the hello sent at host time 60,000; the host's last report and render were made at 1,000
    const hello = msg({ ...HELLO, at: 60_000 });
    let st = { frames: framesInit(), link: linkOpened(linkStart(linkInit(), URLS, 0), 0) };
    for (const m of [hello, stats(1000), render(9, 1000)]) {
      expect(frameIsFresh(st.frames, m, ROSTER)).toBe(false);
      st = pagesStep(st, m, 10, ROSTER);
    }
    expect(linkReach(st.link)).not.toBe("open");
    // a report made after the hello's window began is news
    expect(frameIsFresh(st.frames, stats(56_000), ROSTER)).toBe(true);
    expect(linkReach(pagesStep(st, stats(56_000), 20, ROSTER).link)).toBe("open");
    // a host that sends no time in its hello: as before, the first report is news
    expect(frameIsFresh(framesReduce(framesInit(), msg(HELLO), 0, ROSTER), stats(1000), ROSTER)).toBe(true);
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

/**
 * What the page shows in each row (table A's last column): linkReach, which tiles and the centre
 * read. While a socket is open with no news it is not "open"; once a round has failed it is
 * "unreachable" until a fresh message arrives, through every following attempt.
 */
describe("what the page shows, attempt after attempt (production constants)", () => {
  type Reach = ReturnType<typeof linkReach>;
  /** Attempts of `outcomes` (the last repeated) for `ms`, every state the link passes through. */
  function shown(outcomes: Outcome[], ms: number): Reach[] {
    let l = linkStart(linkInit(), URLS, 0);
    let f = seen();
    let t = 0;
    const out: Reach[] = [linkReach(l)];
    const sample = (x: LinkState) => out.push(linkReach(x));
    for (let i = 0; t < ms; i++) {
      ({ l, f, t } = attempt(l, f, outcomes[Math.min(i, outcomes.length - 1)]!, t, sample));
      out.push(linkReach(l));
      if (l.phase === "waiting") {
        l = linkRetry(l, URLS, l.until!);
        t = l.since;
        out.push(linkReach(l));
      }
    }
    return out;
  }
  const afterFirstUnreachable = (r: Reach[]) => r.slice(r.indexOf("unreachable"));

  it.each(LINK_TABLE.filter((x) => x.failure && !x.news))("$outcome on both names for 60 s: connecting, then unreachable and never open or connecting again", ({ outcome }) => {
    const r = shown([outcome], 60_000);
    expect(r[0]).toBe("connecting");
    expect(r).toContain("unreachable");
    expect(afterFirstUnreachable(r).filter((x) => x !== "unreachable")).toEqual([]);
    expect(r).not.toContain("open");
  });

  it("opens, closes before stable, on both names for 60 s: open only right after each fresh message, unreachable otherwise once a round has failed", () => {
    const r = shown(["opens, closes before stable"], 60_000);
    expect(r[0]).toBe("connecting");
    // each attempt: opened (unreachable, no news yet), hello (still), the fresh report (open), then closed
    const after = afterFirstUnreachable(r);
    expect(after).not.toContain("connecting");
    for (let i = 1; i < after.length; i++) if (after[i] === "open") expect(after[i - 1]).not.toBe("open");
  });

  it("a host that accepts and says nothing is never shown open", () => {
    expect(shown(["opens, stays silent"], 60_000)).not.toContain("open");
  });

  it("a host that stalls after a stable period: open while it sends news, then unreachable for good", () => {
    const r = shown(["opens, fresh messages for STABLE_OPEN_MS, then silent", "opens, only stats and renders it has already"], 60_000);
    expect(r).toContain("open");
    expect(afterFirstUnreachable(r).filter((x) => x !== "unreachable")).toEqual([]);
  });

  it("news clears it: the first fresh message on an open socket shows open", () => {
    let l = linkStart(linkInit(), URLS, 0);
    l = linkFailed(linkFailed(l, URLS, 10), URLS, 20);
    expect(linkReach(l)).toBe("unreachable");
    l = linkOpened(linkRetry(l, URLS, l.until!), l.until! + 1);
    expect(linkReach(l)).toBe("unreachable");
    expect(linkReach(linkHeard(l, l.since + 1))).toBe("open");
  });

  it("the silence close is LINK_SILENT_MS after the last fresh message", () => {
    const l = linkOpened(linkStart(linkInit(), URLS, 0), 100);
    expect(linkSilentAt(l)).toBe(100 + LINK_SILENT_MS);
    expect(linkSilentAt(linkHeard(l, 3000))).toBe(3000 + LINK_SILENT_MS);
    expect(linkSilentAt(linkHeard(linkHeard(l, 3000), 4500))).toBe(4500 + LINK_SILENT_MS);
  });

  it("new names mid-attempt: a new round on them at once, from the first, not shown unreachable", () => {
    let l = linkFailed(linkFailed(linkStart(linkInit(), URLS, 0), URLS, 10), URLS, 20);
    expect(linkReach(l)).toBe("unreachable");
    l = linkStart(l, { v6: "wss://new/frames", v4: "wss://new-v4/frames" }, 30);
    expect(l).toMatchObject({ phase: "connecting", family: "v6", url: "wss://new/frames", round: 0 });
    expect(linkReach(l)).toBe("connecting");
  });

  it("a host with one name: a failure is the end of the round, and the page says so at once", () => {
    const one: LinkUrls = { v6: null, v4: "wss://h-v4/frames" };
    let l = linkStart(linkInit(), one, 0);
    expect(l.family).toBe("v4");
    l = linkFailed(l, one, 10);
    expect(l).toMatchObject({ phase: "waiting", until: 10 + reconnectDelayMs(0) });
    expect(linkReach(l)).toBe("unreachable");
    expect(linkRetry(l, one, l.until!)).toMatchObject({ family: "v4" });
  });
});

describe("closure repairs (F3, F4, F6)", () => {
  const A = "a".repeat(64);
  const B = "b".repeat(64);

  it("F3: a report is a repeat only at the same time: a lower one (a replaced host's clock) is news, and a huge one does not freeze the rest", () => {
    const f = seen();
    expect(framesReduce(f, stats(500), 9000, ROSTER).statsAt).toBe(9000);
    const huge = framesReduce(f, stats(Number.MAX_VALUE), 9000, ROSTER);
    expect(framesReduce(huge, stats(2000), 9500, ROSTER).statsAt).toBe(9500);
    expect(framesReduce(f, stats(1000), 9000, ROSTER).statsAt).toBe(f.statsAt);
    // the same rule decides what keeps a socket alive: the reducer and the link must agree
    expect(frameIsFresh(f, stats(500), ROSTER)).toBe(true);
    expect(frameIsFresh(huge, stats(2000), ROSTER)).toBe(true);
    expect(frameIsFresh(f, stats(1000), ROSTER)).toBe(false);
  });

  it("F6: a render with the tile's seq at another time is a new render", () => {
    let fr = framesReduce(framesInit(), msg(HELLO), 0, ROSTER);
    fr = framesReduce(fr, render(5, 1000), 0, ROSTER);
    fr = framesReduce(fr, render(5, 1100), 0, ROSTER);
    expect(fr.tiles[tileKey("fcvm", "p")]!.marks).toHaveLength(2);
  });

  it("F4: stop then start mid-fetch: the same hash is fetched again at once", () => {
    const img = imageReset(imageFetched({ ...NO_IMAGE, want: A, loaded: B, loadedSrc: "https://h/b.jpg" }, A, 1, 0));
    expect(img).toMatchObject({ pending: null, shown: B });
    expect(imageDue(img, 0, 1000).sha).toBe(A);
  });

  it("F6: errors in time: one failure, the tile keeps what it shows, the same hash again at the cap", () => {
    const img = imageSettled(imageFetched({ ...NO_IMAGE, want: A, loaded: B, loadedSrc: "https://h/b.jpg" }, A, 1, 0), 1, "error", null);
    expect(img).toMatchObject({ failures: 1, failed: A, pending: null, loaded: B, loadedSrc: "https://h/b.jpg" });
    expect(imageDue(img, 999, 1000)).toEqual({ sha: null, at: 1000 });
    expect(imageDue(img, 1000, 1000).sha).toBe(A);
  });

  it("F6: a fetch starts only over an open socket that has said hello", () => {
    const hello = framesReduce(framesInit(), msg(HELLO), 0, ROSTER);
    const open = linkOpened(linkStart(linkInit(), URLS, 0), 1);
    expect(shotBase(hello, open)).toEqual({ base: URLS.v6, shot: HELLO.shot });
    expect(shotBase(framesInit(), open)).toBeNull();
    expect(shotBase(hello, linkStart(linkInit(), URLS, 0))).toBeNull();
    expect(shotBase(hello, linkFailed(linkFailed(linkStart(linkInit(), URLS, 0), URLS, 1), URLS, 2))).toBeNull();
  });
});
