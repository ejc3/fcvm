import { readdirSync, readFileSync, statSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { MAX_MEDIA_BYTES, orderForDecoder, parseReelMeta, pickTier, reelFiles, reelView, type ReelTier } from "../reel.ts";

const AV1 = 'video/mp4; codecs="av01.0.12M.08"';
const H264 = 'video/mp4; codecs="avc1.640033"';
const tier = (height: number, bps: number): ReelTier => ({
  height,
  bps,
  files: [
    { src: `reel-${height}.h264.mp4`, type: H264 },
    { src: `reel-${height}.av1.mp4`, type: AV1 },
  ],
});
const TIERS = [tier(2160, 8_000_000), tier(720, 1_500_000), tier(1440, 4_000_000)];
const RAW = { kind: "rendered", recorded_at: Date.UTC(2026, 11, 24, 12, 0), duration_s: 20, measured: null, poster: "wall-reel-poster.jpg", tiers: TIERS };

describe("wall-reel.json", () => {
  it("is read only when every field is there", () => {
    expect(parseReelMeta(RAW)).toEqual(RAW);
    for (const k of ["kind", "recorded_at", "duration_s", "measured", "poster", "tiers"]) {
      const without = Object.fromEntries(Object.entries(RAW).filter(([key]) => key !== k));
      expect(parseReelMeta(without), k).toBeNull();
    }
    expect(parseReelMeta({ ...RAW, kind: "live" })).toBeNull();
    expect(parseReelMeta({ ...RAW, tiers: [] })).toBeNull();
    expect(parseReelMeta({ ...RAW, tiers: [{ height: 720, bps: 1, files: [] }] })).toBeNull();
    expect(parseReelMeta({ ...RAW, tiers: [{ height: 720, files: TIERS[0]!.files }] })).toBeNull();
    expect(parseReelMeta({ ...RAW, poster: "../x.jpg" })).toBeNull();
    expect(parseReelMeta("x")).toBeNull();
  });
});

describe("the caption of a recording of the wall", () => {
  const caption = (measured: unknown) =>
    reelView({
      base: "/media/",
      meta: parseReelMeta({ ...RAW, kind: "recorded", measured }),
      power: "asleep",
      reelOn: true,
      allLive: false,
      reducedMotion: false,
      saveData: false,
      boxHeight: 720,
      dpr: 1,
      downlinkMbps: null,
    })!.caption;

  it("gives fcvm's time alone when the recording has no EC2 time", () => {
    const only = "In this recording 8 GPUs restart: fcvm is back in 2.8 s.";
    expect(caption({ gpus: 8, fcvm_ms: 2800, ec2_ms: null })).toBe(only);
    expect(caption({ gpus: 8, fcvm_ms: 2800 })).toBe(only);
    expect(caption({ gpus: 8, fcvm_ms: 2800, ec2_ms: 49_000 })).toBe("In this recording 8 GPUs restart: fcvm is back in 2.8 s, EC2 in 49 s.");
  });
});

describe("the tier a viewer gets", () => {
  const pick = (cssHeight: number, dpr: number, saveData = false, downlinkMbps: number | null = null) =>
    pickTier(TIERS, { cssHeight, dpr, saveData, downlinkMbps }).height;

  it("is the smallest that covers the box in device pixels, else the tallest", () => {
    expect(pick(219, 3)).toBe(720);
    expect(pick(720, 1)).toBe(720);
    expect(pick(721, 1)).toBe(1440);
    expect(pick(576, 2)).toBe(1440);
    expect(pick(810, 2)).toBe(2160);
    expect(pick(2000, 2)).toBe(2160);
  });

  it("counts two device pixels to a CSS pixel at most", () => {
    // A phone 390 px wide at 3x, turned on its side.
    expect(pick(390, 3)).toBe(1440);
    expect(pick(360, 3)).toBe(720);
  });

  it("is held to 720 when the browser asks to save data", () => {
    expect(pick(1080, 2, true)).toBe(720);
    // Nothing at or under 720: the smallest there is.
    expect(pickTier([tier(1440, 1), tier(2160, 2)], { cssHeight: 1080, dpr: 2, saveData: true, downlinkMbps: null }).height).toBe(1440);
  });

  it("steps down while the downlink is under what the tier needs", () => {
    expect(pick(1080, 2, false, 9)).toBe(2160);
    expect(pick(1080, 2, false, 5)).toBe(1440);
    expect(pick(1080, 2, false, 2)).toBe(720);
    expect(pick(1080, 2, false, 0.1)).toBe(720);
  });

  it("reads Chrome's capped downlink, 10, as no limit", () => {
    const fast = [tier(720, 1_500_000), tier(2160, 16_000_000)];
    expect(pickTier(fast, { cssHeight: 1080, dpr: 2, saveData: false, downlinkMbps: 10 }).height).toBe(2160);
    expect(pickTier(fast, { cssHeight: 1080, dpr: 2, saveData: false, downlinkMbps: 9.9 }).height).toBe(720);
  });
});

describe("the encoding a browser is offered first", () => {
  const meta = parseReelMeta(RAW)!;
  const never = new Promise(() => {});
  const first = async (check: Parameters<typeof orderForDecoder>[1]) => (await orderForDecoder(meta, check, never)).tiers.map((t) => t.files[0]!.type);

  it("is AV1 where the browser decodes that size without wasting power", async () => {
    expect(await first(async () => ({ supported: true, powerEfficient: true }))).toEqual([AV1, AV1, AV1]);
    const asked: { contentType: string; width: number; height: number; bitrate: number; framerate: number }[] = [];
    await first(async (v) => (asked.push(v), { supported: true, powerEfficient: true }));
    expect(asked[0]).toEqual({ contentType: AV1, width: 3840, height: 2160, bitrate: 8_000_000, framerate: 30 });
  });

  it("is H.264 at a size whose AV1 it would decode in software, and AV1 stays as the second choice", async () => {
    const small = (v: { height: number }) => Promise.resolve({ supported: true, powerEfficient: v.height <= 720 });
    expect(await first(small)).toEqual([H264, AV1, H264]);
    expect((await orderForDecoder(meta, small, never)).tiers[0]!.files.map((f) => f.type)).toEqual([H264, AV1]);
  });

  it("is H.264 when the browser cannot say: no such API, an error, or no answer", async () => {
    const av1First = { ...meta, tiers: meta.tiers.map((t) => ({ ...t, files: [...t.files].reverse() })) };
    expect(av1First.tiers[0]!.files[0]!.type).toBe(AV1);
    const cases: Parameters<typeof orderForDecoder>[1][] = [
      undefined,
      () => Promise.reject(new TypeError("bad type")),
      () => {
        throw new Error("no");
      },
      () => new Promise(() => {}),
    ];
    for (const check of cases) {
      const order = await orderForDecoder(av1First, check, Promise.resolve());
      expect(order.tiers.map((t) => t.files[0]!.type)).toEqual([H264, H264, H264]);
    }
  });
});

describe("what the page shows of it", () => {
  const meta = parseReelMeta(RAW);
  const base = { base: "/media", meta, power: "asleep", reelOn: true, allLive: false, reducedMotion: false, saveData: false, boxHeight: 1080, dpr: 2, downlinkMbps: null };

  it("offers the tier's files in the order the decoder check left them", async () => {
    const first = await orderForDecoder(meta!, async () => ({ supported: true, powerEfficient: true }), new Promise(() => {}));
    expect(reelView({ ...base, meta: first }).sources).toEqual([
      { src: "/media/reel-2160.av1.mp4", type: AV1 },
      { src: "/media/reel-2160.h264.mp4", type: H264 },
    ]);
  });

  it("says a rendered video is pre-rendered, with no caption of a recording", () => {
    const measured = parseReelMeta({ ...RAW, measured: { gpus: 16, fcvm_ms: 3100, ec2_ms: 52_000 } });
    expect(reelView({ ...base, meta: measured })).toMatchObject({ badge: "◉ PRE-RENDERED · 24 Dec 2026, 12:00 UTC", play: "Play the video", caption: "" });
  });

  it("offers nothing to play until the metadata is read, and says when it is missing", () => {
    expect(reelView({ ...base, meta: undefined })).toMatchObject({ sources: [], missing: false, badge: "" });
    expect(reelView({ ...base, meta: null })).toMatchObject({ sources: [], missing: true, badge: "" });
  });
});

/** The RFC 6381 codec string of an MP4's video, from its avcC or av1C box. */
function codec(file: Buffer): string {
  const mp4 = file.subarray(0, file.indexOf("mdat")); // the boxes come first, then the pictures
  const two = (n: number, base = 10) => n.toString(base).padStart(2, "0");
  const avc = mp4.indexOf("avcC");
  if (avc >= 0) return `avc1.${two(mp4[avc + 5]!, 16)}${two(mp4[avc + 6]!, 16)}${two(mp4[avc + 7]!, 16)}`;
  const av1 = mp4.indexOf("av1C");
  if (av1 < 0) throw new Error("neither H.264 nor AV1");
  const [b1, b2] = [mp4[av1 + 5]!, mp4[av1 + 6]!];
  return `av01.${b1 >> 5}.${two(b1 & 31)}${b2 & 0x80 ? "H" : "M"}.${b2 & 0x40 ? "10" : "08"}`;
}

describe("public/media", () => {
  const dir = new URL("../../public/media/", import.meta.url);

  it("holds no file over Cloudflare's static asset limit", () => {
    expect(MAX_MEDIA_BYTES).toBe(25 * 2 ** 20);
    for (const f of readdirSync(dir)) expect(statSync(new URL(f, dir)).size, f).toBeLessThan(MAX_MEDIA_BYTES);
  });

  it("holds every file its wall-reel.json names, and the JSON is the page's shape", () => {
    const meta = parseReelMeta(JSON.parse(readFileSync(new URL("wall-reel.json", dir), "utf8")));
    expect(meta).not.toBeNull();
    for (const f of reelFiles("/media", meta!)) expect(statSync(new URL(f.src.slice("/media/".length), dir)).size, f.src).toBeGreaterThan(0);
  });

  it("holds nothing else, an H.264 file in every tier, and files that are what the JSON says", () => {
    const meta = parseReelMeta(JSON.parse(readFileSync(new URL("wall-reel.json", dir), "utf8")))!;
    expect(readdirSync(dir).sort()).toEqual(["wall-reel.json", ...reelFiles("", meta).map((f) => f.src.slice(1))].sort());
    for (const t of meta.tiers) {
      expect(t.files.some((f) => /codecs="avc1/.test(f.type)), `${t.height} has H.264`).toBe(true);
      const bytes = t.files.map((f) => statSync(new URL(f.src, dir)).size);
      expect(Math.abs((Math.max(...bytes) * 8) / meta.duration_s / t.bps - 1), `${t.height} bps`).toBeLessThan(0.01);
      for (const f of t.files) expect(f.type, f.src).toBe(`video/mp4; codecs="${codec(readFileSync(new URL(f.src, dir)))}"`);
    }
  });
});
