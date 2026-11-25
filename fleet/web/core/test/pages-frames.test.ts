import { describe, expect, it } from "vitest";
import {
  framesInit,
  framesReduce,
  hostNowOf,
  imageDue,
  linkClosed,
  linkFailed,
  linkInit,
  linkOpened,
  linkReach,
  linkRetry,
  linkStart,
  MARKS_KEPT,
  parseFrameMsg,
  shotUrl,
  tileKey,
  wantMessage,
  type FrameMsg,
  type LinkUrls,
} from "../pages-frames.ts";
import { ProtocolError } from "../protocol.ts";

const HELLO = { type: "hello", v: 1, pages: [{ id: "example.com", url: "https://example.com/" }], sides: ["fcvm", "kitesurf"], shot: "/shot/{side}/{page}/{sha256}.jpg" };
const SHA = "a".repeat(64);
const SHA2 = "b".repeat(64);
const render = (over: Record<string, unknown> = {}) => ({ type: "render", side: "fcvm", page: "example.com", seq: 1, at: 10_000, ms: 288.8, ok: true, sha256: SHA, bytes: 17377, level: 15, skipped: 0, ...over });
const parse = (o: unknown): FrameMsg => parseFrameMsg(JSON.stringify(o))!;

describe("the frame socket's messages (contract v1)", () => {
  it("reads hello, render and stats", () => {
    expect(parse(HELLO)).toEqual({ type: "hello", v: 1, pages: HELLO.pages, sides: ["fcvm", "kitesurf"], shot: HELLO.shot });
    expect(parse(render())).toEqual({ type: "render", side: "fcvm", page: "example.com", seq: 1, at: 10_000, ms: 288.8, ok: true, sha256: SHA, bytes: 17377, level: 15, skipped: 0, error: null });
    const failed = parse(render({ ok: false, sha256: undefined, bytes: undefined, error: "timeout" }));
    expect(failed).toMatchObject({ ok: false, sha256: null, bytes: null, error: "timeout" });
    const st = parse({ type: "stats", at: 11_000, report: { at: 11_000, tiles: [], overlay_seq: 3 } });
    expect(st).toMatchObject({ type: "stats", at: 11_000, report: { at: 11_000, overlay_seq: 3 } });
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
    expect(shotUrl("wss://renders-h1.example.test/frames", HELLO.shot, "kitesurf", "example.com", SHA)).toBe(`https://renders-h1.example.test/shot/kitesurf/example.com/${SHA}.jpg`);
    expect(shotUrl("ws://localhost:1234/frames?x=1", HELLO.shot, "fcvm", "a b", SHA)).toBe(`http://localhost:1234/shot/fcvm/a%20b/${SHA}.jpg`);
    expect(shotUrl("ftp://x/frames", HELLO.shot, "fcvm", "p", SHA)).toBeNull();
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
  const img = { want: SHA, shown: null, fetchedAt: null, loaded: null, failed: null, loadedSrc: null, failures: 0 };
  it("fetches a new hash at once the first time", () => {
    expect(imageDue(img, 1000, 1000)).toEqual({ sha: SHA, at: 1000 });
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
    expect(linkReach(l)).toBe("open");
    l = linkClosed(l, both, 5000);
    expect(l).toMatchObject({ phase: "connecting", family: "v4" });
    expect(linkReach(l)).toBe("connecting");
    l = linkFailed(l, both, 5100);
    expect(l).toMatchObject({ phase: "connecting", family: "v6" });
  });

  it("uses the one name there is, and none without a name", () => {
    expect(linkStart(linkInit(), { v6: null, v4: "wss://h-v4/frames" }, 0)).toMatchObject({ family: "v4" });
    expect(linkStart(linkInit(), { v6: null, v4: null }, 0)).toMatchObject({ phase: "none" });
    expect(linkReach(linkInit())).toBe("none");
  });
});
