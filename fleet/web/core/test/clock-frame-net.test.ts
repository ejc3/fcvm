import { describe, expect, it } from "vitest";
import { clockReceived, initialClock, pingSent, serverNow, shouldPing, PING_TIMEOUT_MS } from "../clock.ts";
import { admitChunk, heightSent, heightToSend, MAX_DECODE_QUEUE, newStream, RestartCounter, streamOpened, wantHeight } from "../stream.ts";
import { buildFrame, codecFromSps, innerRect, NO_CROP, parseFrame, parseStreamHeader, splitNals, nalType } from "../frame.ts";
import { frameOpenDeadlineMs, frameSocketUrl, reconnectDelayMs, sameStreamAtAnyHeight, urlHost } from "../net.ts";

describe("clock sync", () => {
  it("estimates the offset from a symmetric round trip", () => {
    let c = pingSent(initialClock(), 1000);
    c = clockReceived(c, 51_040, 1080); // server is 50,000 ahead, 40 ms each way
    expect(c.offsetMs).toBe(50_000);
    expect(serverNow(c, 2000)).toBe(52_000);
  });

  it("keeps the estimate from the sample with the smallest round trip", () => {
    let c = pingSent(initialClock(), 0);
    c = clockReceived(c, 50_010, 20); // rtt 20, offset 50,000
    c = pingSent(c, 100);
    c = clockReceived(c, 50_400, 500); // rtt 400, asymmetric: offset 50,100
    expect(c.offsetMs).toBe(50_000);
    expect(c.rttMs).toBe(20);
  });

  it("ignores a clock message with no ping to pair with", () => {
    const c = clockReceived(initialClock(), 99, 10);
    expect(c.offsetMs).toBeNull();
  });

  it("uses the echo when the coordinator sends one", () => {
    const c = clockReceived(initialClock(), 1_000_050, 100, 0);
    expect(c.offsetMs).toBe(1_000_000);
  });
});

describe("frame messages", () => {
  const au = new Uint8Array([0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x65, 1, 2, 3]);

  it("round-trips a header", () => {
    const msg = buildFrame({ keyframe: true, width: 320, height: 180, t: 12.375, frame: 4242 }, au);
    const p = parseFrame(msg);
    expect(p.ok).toBe(true);
    if (!p.ok) return;
    expect(p.frame).toMatchObject({ keyframe: true, width: 320, height: 180, t: 12.375, frame: 4242 });
    expect(Array.from(p.frame.data)).toEqual(Array.from(au));
  });

  it("reads the fixed byte layout", () => {
    const msg = buildFrame({ keyframe: false, width: 0x0102, height: 0x0304, t: 1, frame: 7 }, au);
    expect(Array.from(msg.subarray(0, 10))).toEqual([0x46, 0x43, 0x56, 0x46, 1, 0, 0x02, 0x01, 0x04, 0x03]);
    expect(Array.from(msg.subarray(18, 22))).toEqual([7, 0, 0, 0]);
  });

  it.each([
    ["bad magic", (m: Uint8Array) => { m[0] = 0x58; }],
    ["another version", (m: Uint8Array) => { m[4] = 2; }],
    ["zero width", (m: Uint8Array) => { m[6] = 0; m[7] = 0; }],
  ])("refuses %s", (_n, spoil) => {
    const msg = buildFrame({ keyframe: true, width: 2, height: 2, t: 0, frame: 0 }, au);
    spoil(msg);
    expect(parseFrame(msg).ok).toBe(false);
  });

  it("splits Annex-B into NAL units", () => {
    const nals = splitNals(au);
    expect(nals.map(nalType)).toEqual([9, 5]);
  });

  it("names the codec from an SPS", () => {
    expect(codecFromSps(new Uint8Array([0x67, 0x42, 0xc0, 0x1f, 0x00]))).toBe("avc1.42C01F");
  });

  it("reads a stream header and refuses a non-H.264 codec", () => {
    expect(parseStreamHeader('{"codec":"avc1.42E01E","width":256,"height":144}')).toEqual({ codec: "avc1.42E01E", width: 256, height: 144, crop: NO_CROP, grid: null });
    expect(parseStreamHeader('{"codec":"vp8","width":256,"height":144}')).toBeNull();
  });
});

describe("connections", () => {
  it("backs off from half a second, doubling, to ten", () => {
    expect([0, 1, 2, 3, 4, 5, 20].map(reconnectDelayMs)).toEqual([500, 1000, 2000, 4000, 8000, 10_000, 10_000]);
  });

  it("gives a frame socket 5 s to open, then 10 and 20 on later tries", () => {
    expect([0, 1, 2, 3, 20].map(frameOpenDeadlineMs)).toEqual([5000, 10_000, 20_000, 20_000, 20_000]);
  });

  it("sets h on a frame URL, replacing an old one", () => {
    expect(frameSocketUrl("wss://slot-3.example.test/frames", 240)).toBe("wss://slot-3.example.test/frames?h=240");
    expect(frameSocketUrl("ws://a/frames?x=1&h=90", 240)).toBe("ws://a/frames?x=1&h=240");
    expect(frameSocketUrl("ws://a/frames?h=90&q=lo", 90, "lo")).toBe("ws://a/frames?h=90&q=lo");
    expect(frameSocketUrl("ws://a/frames?h=90&q=lo", 90)).toBe("ws://a/frames?h=90");
    expect(frameSocketUrl("ws://a/frames?h=90&q=lo", 90, "mid")).toBe("ws://a/frames?h=90&q=mid");
  });

  it("tells a height change, which a message carries, from any other change, which needs a new socket", () => {
    expect(sameStreamAtAnyHeight("ws://a/frames?h=90", "ws://a/frames?h=180")).toBe(true);
    expect(sameStreamAtAnyHeight("ws://a/frames?x=1&h=90&q=lo", "ws://a/frames?x=1&h=180&q=lo")).toBe(true);
    expect(sameStreamAtAnyHeight("ws://a/frames?h=90", "ws://a/frames?h=90&q=lo")).toBe(false);
    expect(sameStreamAtAnyHeight("ws://a/frames?h=90&q=lo", "ws://a/frames?h=90")).toBe(false);
    expect(sameStreamAtAnyHeight("ws://a/frames?h=90&q=lo", "ws://a/frames?h=90&q=hi")).toBe(false);
    expect(sameStreamAtAnyHeight("ws://a/frames?h=90", "ws://b/frames?h=90")).toBe(false);
  });

  it("finds the host of an IPv6 URL", () => {
    expect(urlHost("wss://[2001:db8::3]:443/frames")).toBe("[2001:db8::3]");
    expect(urlHost("wss://slot-3.example.test/frames")).toBe("slot-3.example.test");
  });
});

describe("stream margins", () => {
  it("reads crop and draws only the inner rectangle", () => {
    const h = parseStreamHeader('{"codec":"avc1.64001f","width":496,"height":556,"full_width":1920,"full_height":1080,"x0":480,"y0":0,"fps":30,"crop":{"left":8,"top":0,"right":8,"bottom":16}}')!;
    expect(h.crop).toEqual({ left: 8, top: 0, right: 8, bottom: 16 });
    expect(h.grid).toEqual({ fullWidth: 1920, fullHeight: 1080, x0: 480, y0: 0 });
    expect(innerRect(h)).toEqual({ sx: 8, sy: 0, sw: 480, sh: 540 });
    expect(innerRect({ width: 100, height: 50, crop: NO_CROP })).toEqual({ sx: 0, sy: 0, sw: 100, sh: 50 });
  });

  it("refuses a crop that leaves nothing", () => {
    expect(parseStreamHeader('{"codec":"avc1.64001f","width":20,"height":20,"crop":{"left":10,"right":10}}')).toBeNull();
  });
});

describe("review findings, pinned (clock and streams)", () => {
  it("sends no second ping while one is unanswered, unless it timed out", () => {
    let c = pingSent(initialClock(), 1000);
    expect(shouldPing(c, 1250)).toBe(false);
    c = clockReceived(c, 1150 + 50_000, 1300);
    expect(shouldPing(c, 1300)).toBe(true);
    const lost = pingSent(initialClock(), 1000);
    expect(shouldPing(lost, 1000 + PING_TIMEOUT_MS + 1)).toBe(true);
  });

  it("sends a height asked for while the frame socket was still opening, once it opens", () => {
    let s = streamOpened(newStream(144), false);
    s = wantHeight(s, 720);
    expect(heightToSend(s)).toBeNull();
    s = streamOpened(s, true);
    expect(heightToSend(s)).toBe(720);
    s = heightSent(s, 720);
    expect(heightToSend(s)).toBeNull();
  });

  it("drops chunks while the decoder is backed up, then waits for a keyframe", () => {
    let r = admitChunk({ waitingKey: false }, { keyframe: false, queueSize: 2 });
    expect(r).toEqual({ decode: true, waitingKey: false });
    r = admitChunk(r, { keyframe: false, queueSize: MAX_DECODE_QUEUE + 1 });
    expect(r).toEqual({ decode: false, waitingKey: true });
    r = admitChunk(r, { keyframe: false, queueSize: 0 });
    expect(r).toEqual({ decode: false, waitingKey: true });
    r = admitChunk(r, { keyframe: true, queueSize: 0 });
    expect(r).toEqual({ decode: true, waitingKey: false });
  });
});

describe("RestartCounter", () => {
  const f = (k: number, frame: number, keyframe = false) => ({ t: k / 30, frame, keyframe });
  const started = () => {
    const c = new RestartCounter();
    c.opened();
    c.onHeader("scene 720x1280");
    c.arrived(f(0, 100, true));
    c.arrived(f(1, 101));
    return c;
  };

  it("counts a keyframe after skipped frame numbers, with the same header sent again", () => {
    const c = started();
    c.onHeader("scene 720x1280");
    c.arrived(f(8, 108, true));
    expect(c.count).toBe(1);
    c.arrived(f(9, 109));
    c.arrived(f(60, 160, true));
    expect(c.count).toBe(2);
  });

  it("does not count a still screen, sent again once a second under one number, with a keyframe every 2 s", () => {
    const c = started();
    for (let s = 1; s < 10; s++) c.arrived(f(1 + 30 * s, 101, s % 2 === 0));
    // the app draws again: the next number, at the periodic keyframe
    c.arrived(f(330, 102, true));
    expect(c.count).toBe(0);
  });

  it("does not count a new size or picture, a new socket, a new scene clock, or a frame or two missed", () => {
    const c = started();
    c.onHeader("screen 720x1280");
    c.arrived(f(20, 120, true));
    c.opened();
    c.onHeader("screen 720x1280");
    c.arrived(f(60, 160, true));
    c.arrived(f(63, 163, true));
    c.arrived(f(60_000, 200, true));
    c.arrived(f(10, 300, true));
    c.arrived(f(30, 320));
    expect(c.count).toBe(0);
  });
});
