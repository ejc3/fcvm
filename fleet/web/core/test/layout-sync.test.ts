import { describe, expect, it } from "vitest";
import {
  DETAIL_TILE_PX,
  easeZoom,
  fitContain,
  layoutMosaic,
  layoutZoom,
  zoomTarget,
  tileAspectOf,
  MAX_TILE_PX,
  STREAM_HEIGHTS,
  neighbour,
  seamSegments,
  streamHeightFor,
  tileGeometry,
  deliveredGeometry,
  tileAt,
  frameFitsBox,
} from "../layout.ts";
import { acquireFrozen, BUFFER_FRAMES, chooseCommonT, CLOCK_BACK_S, holdFrame, releaseBefore, type SyncChoice } from "../sync.ts";
import { ENC_BPP, fitBandwidth, MAX_STREAM_BPS, MIN_STREAM_BPS, streamBitrate } from "../bandwidth.ts";
import { addDrag, cameraAt, emptyDrag, lightPosition, poseAt, projectPoint, takeDrag } from "../scene.ts";
import { fleet } from "./fixtures.ts";

describe("layout", () => {
  it("fits the image inside the area, centred", () => {
    expect(fitContain({ x: 0, y: 0, w: 1600, h: 1000 }, 16 / 9)).toEqual({ x: 0, y: 50, w: 1600, h: 900 });
    expect(fitContain({ x: 0, y: 0, w: 1000, h: 300 }, 2)).toEqual({ x: 200, y: 0, w: 600, h: 300 });
  });

  it.each([1, 1.25, 1.5, 2, 3])("tiles share edges exactly at dpr %s: no gap, no overlap", (dpr) => {
    const st = fleet(5, 10); // 100 tiles
    const L = layoutMosaic({ x: 0.3, y: 7.1, w: 1333.7, h: 777.7 }, st.tiles, dpr);
    // Every device pixel of the image belongs to exactly one tile.
    const W = Math.round(L.image.w * dpr);
    const H = Math.round(L.image.h * dpr);
    const owners = new Uint16Array(W * H);
    for (const p of L.tiles) {
      const x0 = Math.round((p.box.x - L.image.x) * dpr);
      const y0 = Math.round((p.box.y - L.image.y) * dpr);
      const x1 = Math.round((p.box.x + p.box.w - L.image.x) * dpr);
      const y1 = Math.round((p.box.y + p.box.h - L.image.y) * dpr);
      // Edges land on device pixels.
      expect(Math.abs(p.box.x * dpr - Math.round(p.box.x * dpr))).toBeLessThan(1e-6);
      for (let y = y0; y < y1; y++) for (let x = x0; x < x1; x++) owners[y * W + x]! += 1;
    }
    let bad = 0;
    for (const o of owners) if (o !== 1) bad++;
    expect(bad).toBe(0);
  });

  it("rounds the stream height up to the set and caps it", () => {
    expect(streamHeightFor(70)).toBe(72);
    expect(streamHeightFor(72.2)).toBe(72);
    expect(streamHeightFor(181)).toBe(216);
    expect(streamHeightFor(5000)).toBe(1080);
  });

  it("asks a tile for its on-screen device height", () => {
    const st = fleet(2, 4); // 8 per half, tiles 1/4 of the image tall
    const L = layoutMosaic({ x: 0, y: 0, w: 1920, h: 1080 }, st.tiles, 1);
    expect(L.tiles[0]!.streamHeight).toBe(270); // 270 css px * 1
  });

  it("never asks one tile for more than MAX_TILE_PX, so no viewer drives a renderer under one sample per pixel", () => {
    // 8 per half, each tile a quarter of the image wide and tall: 16:9 tiles.
    const st = fleet(2, 4);
    // A 1920 x 1080 window on a 2x screen covers 540 device pixels per tile: 960 x 540 = 518,400 px.
    const L = layoutMosaic({ x: 0, y: 0, w: 1920, h: 1080 }, st.tiles, 2);
    for (const p of L.tiles) {
      const t = st.tiles.find((x) => x.id === p.id)!;
      const g = tileGeometry(t.rect, 16 / 9, p.streamHeight);
      expect(g.width * g.height, p.id).toBeLessThanOrEqual(MAX_TILE_PX);
      expect(STREAM_HEIGHTS as readonly number[]).toContain(p.streamHeight);
    }
    expect(L.tiles[0]!.streamHeight).toBe(432);
    // One tile alone on a 4K screen: the cap, not 1080.
    const one = { ...st.tiles[0]!, rect: { x: 0, y: 0, w: 1, h: 1 } };
    const big = layoutMosaic({ x: 0, y: 0, w: 1920, h: 1080 }, [one], 2);
    const g = tileGeometry(one.rect, 16 / 9, big.tiles[0]!.streamHeight);
    expect(g.width * g.height).toBeLessThanOrEqual(MAX_TILE_PX);
    // A tall narrow tile may be taller: the cap is on pixels, not height.
    expect(streamHeightFor(2160, tileAspectOf({ x: 0, y: 0, w: 1 / 16, h: 1 }, 16 / 9))).toBe(1080);
  });

  it("follows the renderer's tile geometry, including the encoder's minimum", () => {
    expect(tileGeometry({ x: 0.5, y: 0, w: 0.25, h: 0.5 }, 16 / 9, 540)).toEqual({ width: 480, height: 540, fullWidth: 1920, fullHeight: 1080, x0: 960, y0: 0 });
    // fleet/PROTOCOL.md: a 1/16 x 1/9 rect of a 16:9 image asked at h=136 streams at 146 x 146.
    const g = tileGeometry({ x: 0, y: 0, w: 1 / 16, h: 1 / 9 }, 16 / 9, 136);
    expect([g.width, g.height]).toEqual([146, 146]);
  });

  it("finds the tile under a point and its neighbours", () => {
    const st = fleet(2, 2);
    const t = tileAt(st.tiles, 0.3, 0.2)!;
    expect(t.id).toBe("fcvm:2");
    expect(neighbour(st.tiles, t, "right")!.id).toBe("ec2:1");
    expect(neighbour(st.tiles, t, "down")!.id).toBe("fcvm:4");
    expect(neighbour(st.tiles, t, "up")).toBeNull();
  });

  it("lists every internal boundary once", () => {
    const st = fleet(2, 2); // 4 columns, 2 rows: 3 vertical lines x 2 rows + 1 horizontal x 4 columns
    const L = layoutMosaic({ x: 0, y: 0, w: 1600, h: 900 }, st.tiles, 1);
    const segs = seamSegments(L.tiles, L.image, 1);
    expect(segs.filter((s) => s.x0 === s.x1)).toHaveLength(6);
    expect(segs.filter((s) => s.y0 === s.y1)).toHaveLength(4);
    expect(segs.every((s) => s.x0 % 1 === 0.5 || s.y0 % 1 === 0.5)).toBe(true);
  });
});

describe("one tile opened: the image zoomed around it", () => {
  const desk = { top: 64, right: 24, bottom: 24, left: 24, sheet: 396 };
  const stage = { x: 0, y: 0, w: 1600, h: 900 };

  it("fills the stage less its insets at the tile's own aspect, and moves clear of the sheet only when that costs no size", () => {
    // fleet(2, 2): each tile is a quarter of the width and half the height of a 16:9 image, 0.889 wide per unit tall.
    const r = fleet(2, 2).tiles[0]!.rect;
    const z = zoomTarget(stage, r, 16 / 9, desk);
    expect(z.h).toBeCloseTo(900 - 64 - 24, 6);
    expect(z.w / z.h).toBeCloseTo(tileAspectOf(r, 16 / 9), 9);
    // Centred in the room left of the 396 px sheet already: it stays centred.
    expect(z.x).toBeCloseTo(24 + (1552 - z.w) / 2, 6);
    // A wider sheet: it moves left until its right edge meets the sheet, at the same size.
    const wide = zoomTarget(stage, r, 16 / 9, { ...desk, sheet: 700 });
    expect(wide.w).toBeCloseTo(z.w, 9);
    expect(wide.x + wide.w).toBeCloseTo(1600 - 700, 6);
    // A 16:9 tile on a 16:10 screen fills the width: it is never shrunk for the sheet, and lies under it.
    const flat = zoomTarget({ x: 0, y: 0, w: 1600, h: 1000 }, fleet(1, 2).tiles[0]!.rect, 16 / 9, desk);
    expect(flat.w).toBeCloseTo(1552, 6);
    expect(flat.x).toBeCloseTo(24, 6);
    // A phone: full width, between the bar and the sheet's handle.
    // A phone: full width, at the top under the bar, so the sheet below it covers none of it.
    const phone = zoomTarget({ x: 0, y: 0, w: 390, h: 844 }, fleet(1, 2).tiles[0]!.rect, 16 / 9, { top: 56, right: 0, bottom: 240, left: 0, sheet: 0, align: "top" });
    expect(phone.w).toBe(390);
    expect(phone.h).toBeCloseTo((390 * 9) / 16, 6);
    expect(phone.y).toBe(56);
  });

  it("puts the opened tile on its target and every other tile where its wall rectangle says, sharing its edges", () => {
    const st = fleet(3, 3);
    const wall = layoutMosaic(stage, st.tiles, 1).image;
    const open = st.tiles.find((t) => t.id === "fcvm:5")!; // the middle of the fcvm half
    const z = layoutZoom(wall, stage, st.tiles, { from: open.id, to: open.id, progress: 1 }, 1, 16 / 9, desk)!;
    const target = zoomTarget(stage, open.rect, 16 / 9, desk);
    const f = z.focus!.box;
    expect(z.focus!.id).toBe("fcvm:5");
    expect(Math.abs(f.x - target.x)).toBeLessThanOrEqual(1);
    expect(Math.abs(f.y - target.y)).toBeLessThanOrEqual(1);
    expect(Math.abs(f.w - target.w)).toBeLessThanOrEqual(1);
    expect(Math.abs(f.h - target.h)).toBeLessThanOrEqual(1);
    expect(z.dim).toBe(1);
    // Every tile is the image's rectangle for it, the image being scaled so the opened tile fills its target.
    const img = z.layout.image;
    expect(img.w / f.w).toBeCloseTo(1 / open.rect.w, 2);
    for (const p of z.layout.tiles) {
      const t = st.tiles.find((x) => x.id === p.id)!;
      expect(Math.abs(p.box.x - (img.x + t.rect.x * img.w)), p.id).toBeLessThanOrEqual(1);
      expect(Math.abs(p.box.y - (img.y + t.rect.y * img.h)), p.id).toBeLessThanOrEqual(1);
    }
    // The neighbours touch it: the scene continues past its edges.
    const at = (id: string) => z.layout.tiles.find((p) => p.id === id)!.box;
    expect(at("fcvm:6").x).toBe(f.x + f.w);
    expect(at("fcvm:4").x + at("fcvm:4").w).toBe(f.x);
    expect(at("fcvm:8").y).toBe(f.y + f.h);
    expect(at("fcvm:2").y + at("fcvm:2").h).toBe(f.y);
  });

  it("starts from the wall, eases into the tile, and back out the same way", () => {
    const st = fleet(3, 3);
    const wallL = layoutMosaic(stage, st.tiles, 1);
    const step = (progress: number, from: string | null, to: string | null) => layoutZoom(wallL.image, stage, st.tiles, { from, to, progress }, 1, 16 / 9, desk)!;
    const start = step(0, null, "fcvm:5");
    expect(start.dim).toBe(0);
    expect(start.layout.tiles).toEqual(wallL.tiles);
    const mid = step(0.5, null, "fcvm:5");
    expect(mid.dim).toBeCloseTo(0.5, 9);
    const end = step(1, null, "fcvm:5");
    const wallBox = wallL.tiles.find((p) => p.id === "fcvm:5")!.box;
    expect(mid.focus!.box.w).toBeGreaterThan(wallBox.w);
    expect(mid.focus!.box.w).toBeLessThan(end.focus!.box.w);
    // Closing is the opening run backwards; with no tile on either side it is the wall.
    expect(step(0.3, "fcvm:5", null).layout).toEqual(step(0.7, null, "fcvm:5").layout);
    expect(step(1, "fcvm:5", null).dim).toBe(0);
    expect(layoutZoom(wallL.image, stage, st.tiles, { from: null, to: null, progress: 1 }, 1, 16 / 9, desk)).toBeNull();
    expect(easeZoom(0)).toBe(0);
    expect(easeZoom(1)).toBe(1);
    expect(easeZoom(0.25) + easeZoom(0.75)).toBeCloseTo(1, 12);
  });

  it("asks an opened tile for the renderer's detail view: 1080 for a square tile, 720 for a 16:9 one", () => {
    expect(streamHeightFor(2000, 1, DETAIL_TILE_PX)).toBe(1080);
    expect(streamHeightFor(2000, 16 / 9, DETAIL_TILE_PX)).toBe(720);
    // Never past the measured detail view's pixels, and not above what the box covers.
    for (const a of [0.5, 0.889, 1, 1.4, 16 / 9, 2.5]) {
      const h = streamHeightFor(4000, a, DETAIL_TILE_PX);
      expect(h * h * a, String(a)).toBeLessThanOrEqual(DETAIL_TILE_PX + 1);
    }
    expect(streamHeightFor(400, 1, DETAIL_TILE_PX)).toBe(432);
  });
});

describe("one common t", () => {
  const b = (id: string, ts: number[]) => ({ id, ts });

  it("shows the latest t every tile holds", () => {
    const c = chooseCommonT([b("a", [1, 1.05, 1.1]), b("b", [1, 1.05])], null);
    expect(c.T).toBe(1.05);
    expect(c.show.get("a")).toEqual({ kind: "sync", t: 1.05 });
    expect(c.show.get("b")).toEqual({ kind: "sync", t: 1.05 });
  });

  it("steps over a frame one tile skipped", () => {
    const c = chooseCommonT([b("a", [1, 1.1]), b("b", [1, 1.05, 1.1])], null);
    expect(c.T).toBe(1.1);
  });

  it("dims a tile that fell behind instead of holding the image", () => {
    const c = chooseCommonT([b("a", [2, 2.05, 2.1]), b("b", [2, 2.05, 2.1]), b("slow", [1.0])], null, 0.35);
    expect(c.T).toBe(2.1);
    expect(c.show.get("slow")).toEqual({ kind: "behind", t: 1.0 });
  });

  it("keeps a tile that just joined dark until the image reaches its first frame", () => {
    const c = chooseCommonT([b("a", [3, 3.05]), b("b", [3, 3.05]), b("new", [3.1])], null);
    expect(c.T).toBe(3.05);
    expect(c.show.get("new")).toEqual({ kind: "waiting" });
  });

  it("never goes back in time", () => {
    const c = chooseCommonT([b("a", [4, 4.05])], 4.1);
    expect(c.T).toBe(4.1);
    expect(c.show.get("a")).toEqual({ kind: "behind", t: 4.05 });
  });

  it("never draws two different times undimmed", () => {
    // A brute check over many random-looking buffers (deterministic).
    let seed = 7;
    const rnd = () => ((seed = (seed * 1103515245 + 12345) % 2 ** 31) / 2 ** 31);
    for (let trial = 0; trial < 500; trial++) {
      const bufs = Array.from({ length: 6 }, (_, i) => {
        const start = Math.floor(rnd() * 8);
        const ts: number[] = [];
        for (let k = start; k < start + 1 + Math.floor(rnd() * 6); k++) if (rnd() > 0.15) ts.push(k * 0.05);
        return b(`t${i}`, ts);
      });
      const c = chooseCommonT(bufs, null);
      const synced = [...c.show.values()].filter((s) => s.kind === "sync").map((s) => (s as { t: number }).t);
      expect(new Set(synced).size).toBeLessThanOrEqual(1);
    }
  });
});

describe("a tile's held frames", () => {
  const hold = (frames: { t: number }[], t: number) => holdFrame(frames, { t }, () => false);

  it("keeps the newest BUFFER_FRAMES frames, a repeated t replacing the old one", () => {
    const frames: { t: number }[] = [];
    for (let k = 0; k < BUFFER_FRAMES + 5; k++) hold(frames, k / 30);
    expect(frames.length).toBe(BUFFER_FRAMES);
    expect(frames[frames.length - 1]!.t).toBeCloseTo((BUFFER_FRAMES + 4) / 30);
    expect(hold(frames, (BUFFER_FRAMES + 4) / 30).length).toBe(1);
    expect(frames.length).toBe(BUFFER_FRAMES);
  });

  // Staging, after a wake: EC2 renderers streamed against their default scene (epoch 0,
  // scene times near 1.8e9 s) until their scene arrived. Those frames stayed the newest the
  // tile held, every frame on the wall's clock was let go as the oldest, and the tiles
  // never showed a frame again.
  it("lets go of frames from before the renderer's clock moved back", () => {
    const frames: { t: number }[] = [];
    const unix = 1_793_073_096;
    for (let k = 0; k < BUFFER_FRAMES; k++) hold(frames, unix + k / 30);
    const wall = 266_223;
    const gone = hold(frames, wall);
    expect(gone.length).toBe(BUFFER_FRAMES);
    expect(frames.map((h) => h.t)).toEqual([wall]);
    hold(frames, wall + 1 / 30);
    expect(frames[frames.length - 1]!.t).toBeCloseTo(wall + 1 / 30);
  });

  it("keeps frames a stream reorders by less than CLOCK_BACK_S", () => {
    const frames: { t: number }[] = [];
    for (let k = 0; k < 10; k++) hold(frames, 100 + k / 30);
    expect(hold(frames, 100 + 10 / 30 - CLOCK_BACK_S / 2).length).toBe(0);
    expect(frames.length).toBe(11);
  });
});

describe("camera", () => {
  it("interpolates numeric fields between keys and holds at the ends", () => {
    const keys = [{ t: 0, x: 0, zoom: 1 }, { t: 2, x: 1, zoom: 2 }];
    expect(cameraAt(keys, 1)).toEqual({ x: 0.5, zoom: 1.5 });
    expect(cameraAt(keys, -1)).toEqual({ x: 0, zoom: 1 });
    expect(cameraAt(keys, 9)).toEqual({ x: 1, zoom: 2 });
  });

  it("coalesces drag deltas into one intent per interval", () => {
    let acc = addDrag(emptyDrag(), 0.01, 0);
    let r = takeDrag(acc, 1000);
    expect(r.args).toEqual({ drag: { yaw_deg: -0.9, pitch_deg: 0, dive: 0 } });
    acc = addDrag(addDrag(r.acc, 0.02, 0.01), 0.03, 0);
    r = takeDrag(acc, 1020);
    expect(r.args).toBeNull();
    r = takeDrag(r.acc, 1050);
    expect(r.args).toEqual({ drag: { yaw_deg: -4.5, pitch_deg: 0.5, dive: 0 } });
  });
});

describe("review findings, pinned", () => {
  const b = (id: string, ts: number[]) => ({ id, ts });

  it("does not leave a keeping-up tile black behind a slow one whose frames it no longer holds", () => {
    const fast = [0.75, 0.8, 0.85, 0.9, 0.95, 1];
    const slow = [0.45, 0.5, 0.55, 0.6, 0.65, 0.7];
    const c = chooseCommonT([b("fast", fast), b("slow", slow)], null);
    expect(c.show.get("fast")).toEqual({ kind: "sync", t: 1 });
    expect(c.show.get("slow")).toEqual({ kind: "behind", t: 0.7 });
  });

  it("does not depend on the order of the tiles", () => {
    const tiles = [b("new", [3.15]), b("a", [3, 3.05]), b("b", [3, 3.1])];
    for (const order of [tiles, [tiles[1]!, tiles[2]!, tiles[0]!], [tiles[2]!, tiles[0]!, tiles[1]!]]) {
      const c = chooseCommonT(order, null);
      expect(c.T).toBe(3);
      expect(c.show.get("a")).toEqual({ kind: "sync", t: 3 });
      expect(c.show.get("b")).toEqual({ kind: "sync", t: 3 });
    }
  });

  it("leaves no gap between neighbours with seven columns a half", () => {
    const st = fleet(7, 7);
    const L = layoutMosaic({ x: 0, y: 0, w: 707, h: 1080 }, st.tiles, 1);
    for (const a of L.tiles) {
      const right = a.box.x + a.box.w;
      const next = L.tiles.find((o) => Math.abs(o.box.y - a.box.y) < 0.01 && o.box.x > a.box.x && o.box.x - right < 1.5);
      if (next) expect(next.box.x, `${a.id} | ${next.id}`).toBe(right);
    }
  });
});

describe("the renderer's camera", () => {
  const keys = [
    { t: 0, pos: [-16, 0.3, -19], look: [-42, 1.3, -72], fov_deg: 60 },
    { t: 10, pos: [-20, 0.5, -25], look: [-42, 1.3, -72], fov_deg: 50 },
  ];

  it("interpolates pose between keys and holds outside them", () => {
    expect(poseAt(keys, 5)).toEqual({ pos: [-18, 0.4, -22], look: [-42, 1.3, -72], fovDeg: 55 });
    expect(poseAt(keys, 99)!.pos).toEqual([-20, 0.5, -25]);
    expect(poseAt([{ t: 0 }], 0)).toBeNull();
  });

  it("places a dropped light on the clicked point, 2 km ahead", () => {
    for (const [u, v] of [[0.5, 0.5], [0.1, 0.8], [0.93, 0.07]] as const) {
      const w = lightPosition(keys, 3, u, v, 16 / 9)!;
      const p = poseAt(keys, 3)!;
      expect(Math.hypot(w[0] - p.pos[0], w[1] - p.pos[1], w[2] - p.pos[2])).toBeCloseTo(2, 5);
      const back = projectPoint(p, w, 16 / 9)!;
      expect(back.u).toBeCloseTo(u, 5);
      expect(back.v).toBeCloseTo(v, 5);
    }
    // Up on the image is up in the world.
    expect(lightPosition(keys, 3, 0.5, 0.1, 16 / 9)![1]).toBeGreaterThan(lightPosition(keys, 3, 0.5, 0.9, 16 / 9)![1]);
  });
});

describe("stream overlap and bandwidth", () => {
  it("delivers the tile plus up to 16 px inside the image, as the renderer's example", () => {
    const g = tileGeometry({ x: 0.25, y: 0, w: 0.25, h: 0.5 }, 16 / 9, 540);
    expect(g).toMatchObject({ width: 480, height: 540, fullWidth: 1920, fullHeight: 1080, x0: 480, y0: 0 });
    expect(deliveredGeometry(g)).toEqual({ width: 512, height: 556, crop: { left: 16, top: 0, right: 16, bottom: 16 } });
    // A corner tile only overlaps inward; near an edge the overlap is what is there.
    expect(deliveredGeometry({ width: 100, height: 50, fullWidth: 1000, fullHeight: 500, x0: 0, y0: 0 }).crop).toEqual({ left: 0, top: 0, right: 16, bottom: 16 });
    expect(deliveredGeometry({ width: 100, height: 50, fullWidth: 1000, fullHeight: 500, x0: 7, y0: 0 })).toEqual({ width: 122, height: 66, crop: { left: 7, top: 0, right: 15, bottom: 16 } });
  });

  it("prices streams as fleet/PROTOCOL.md's quality table: bits per pixel, floor and cap per q", () => {
    // 0.25 / 0.45 / 0.8 / 4 bits per delivered pixel at 30 fps.
    const r = { x: 0.25, y: 0, w: 0.25, h: 0.5 };
    const px = 512 * 556; // deliveredGeometry at h=540, as the renderer's example
    expect(streamBitrate(r, 16 / 9, 540, "lo")).toBeCloseTo(px * 0.25 * 30, 0);
    expect(streamBitrate(r, 16 / 9, 540, "mid")).toBeCloseTo(px * 0.45 * 30, 0);
    expect(streamBitrate(r, 16 / 9, 540, "std")).toBeCloseTo(px * 0.8 * 30, 0);
    expect(streamBitrate(r, 16 / 9, 540, "hi")).toBeCloseTo(px * 4 * 30, 0);
    // Floors: 0.15, 0.3, 0.6 and 2 Mbit/s.
    expect(MIN_STREAM_BPS).toEqual({ hi: 2_000_000, std: 600_000, mid: 300_000, lo: 150_000 });
    // Caps: 20 Mbit/s for std, mid and lo, 160 for hi.
    const whole = { x: 0, y: 0, w: 1, h: 1 };
    expect(streamBitrate(whole, 16 / 9, 1080, "std")).toBe(20_000_000);
    expect(streamBitrate(whole, 16 / 9, 1080, "lo")).toBeLessThanOrEqual(20_000_000);
    expect(streamBitrate(whole, 16 / 9, 2160, "mid")).toBe(20_000_000);
    expect(streamBitrate(whole, 16 / 9, 2160, "hi")).toBe(160_000_000);
    expect(ENC_BPP).toEqual({ hi: 4, std: 0.8, mid: 0.45, lo: 0.25 });
    expect(MAX_STREAM_BPS).toEqual({ hi: 160_000_000, std: 20_000_000, mid: 20_000_000, lo: 20_000_000 });
  });

  it("moves every tile together: all to q=mid, then lo, then all down a height, keeping the opened one", () => {
    const rect = (x: number, w: number) => ({ x, y: 0, w, h: 1 / 9 });
    const asks = Array.from({ length: 16 }, (_, i) => ({ id: `t${i}`, rect: rect(i / 32, i < 8 ? 1 / 32 : 1 / 16), height: 540, keep: i === 0 }));
    const before = asks.reduce((a, x) => a + streamBitrate(x.rect, 16 / 9, x.height), 0);
    const mild = fitBandwidth(asks, 16 / 9, before * 0.85);
    expect(mild.bps).toBeLessThanOrEqual(before * 0.85);
    // No patchwork: every tile but the opened one is at mid, none at std beside it, and no height changed.
    expect(asks.slice(1).every((a) => mild.quality.get(a.id) === "mid")).toBe(true);
    expect(mild.quality.get("t0")).toBe("std");
    expect([...mild.heights.values()].every((h) => h === 540)).toBe(true);
    // Over what mid costs too: every tile but the opened one is at lo, still at its height.
    const lower = fitBandwidth(asks, 16 / 9, mild.bps - 1);
    expect(asks.slice(1).every((a) => lower.quality.get(a.id) === "lo")).toBe(true);
    expect([...lower.heights.values()].every((h) => h === 540)).toBe(true);
    // A tight budget: everyone but the opened tile at lo, then heights fall.
    const tight = fitBandwidth(asks, 16 / 9, 30e6);
    expect(tight.bps).toBeLessThanOrEqual(30e6);
    expect(tight.quality.get("t0")).toBe("std");
    expect(tight.heights.get("t0")).toBe(540);
    expect(asks.slice(1).every((a) => tight.quality.get(a.id) === "lo")).toBe(true);
    // Every other tile stepped down together, to one height.
    expect(new Set(asks.slice(1).map((a) => tight.heights.get(a.id)!)).size).toBe(1);
    expect(tight.heights.get("t1")!).toBeLessThan(540);
    // Under the budget nothing changes.
    const easy = fitBandwidth(asks, 16 / 9, 1e12);
    expect(easy.heights.get("t5")).toBe(540);
    expect(easy.quality.get("t5")).toBe("std");
  });

  it("keeps a dimmed tile at lo while the others step to mid", () => {
    const rect = { x: 0, y: 0, w: 1 / 4, h: 1 / 4 };
    const asks = Array.from({ length: 4 }, (_, i) => ({ id: `t${i}`, rect, height: 540, keep: false, dim: i === 0 }));
    const std = fitBandwidth(asks, 16 / 9, 1e12);
    const fit = fitBandwidth(asks, 16 / 9, std.bps - 1);
    expect(asks.map((a) => fit.quality.get(a.id))).toEqual(["lo", "mid", "mid", "mid"]);
  });

  it("stops at the smallest height, over budget if it must", () => {
    const asks = Array.from({ length: 100 }, (_, i) => ({ id: `t${i}`, rect: { x: 0, y: 0, w: 0.05, h: 0.1 }, height: 90, keep: false }));
    const fit = fitBandwidth(asks, 16 / 9, 10e6);
    expect([...fit.heights.values()].every((h) => h === 72)).toBe(true);
    expect(fit.bps).toBeGreaterThan(10e6);
    expect(fit.bps).toBeGreaterThanOrEqual(100 * MIN_STREAM_BPS.lo);
  });
});

describe("holding the image for a mode switch", () => {
  const b = (id: string, ts: number[]) => ({ id, ts });
  it("does not choose frames after maxT, and never goes back", () => {
    const c = chooseCommonT([b("a", [1, 1.1, 1.2, 1.3]), b("b", [1, 1.1, 1.2, 1.3])], 1.0, 0.35, 1.1);
    expect(c.T).toBe(1.1);
    expect(c.show.get("a")).toEqual({ kind: "sync", t: 1.1 });
    const held = chooseCommonT([b("a", [1.1, 1.2])], 1.2, 0.35, 1.0);
    expect(held.T).toBe(1.2);
  });
});

describe("whether a frame was rendered for the place a plan draws it", () => {
  const image = { x: 0, y: 0, w: 1920, h: 1080 };
  // A 3 x 2 tiling of one half, as fractions of the image.
  const tile = (c: number, r: number) => ({ x: c / 6, y: r / 2, w: 1 / 6, h: 1 / 2 });
  const boxOf = (r: { x: number; y: number; w: number; h: number }) => ({ x: r.x * image.w, y: r.y * image.h, w: r.w * image.w, h: r.h * image.h });

  it("accepts the renderer's frame at the smallest stream height, however it rounds", () => {
    // Asked for height 72, the renderer raises it to its minimum width: 146 x 244 on an 868 x 488 grid,
    // which draws 3 screen pixels wider than the planned 320.
    for (const dpr of [1, 2]) {
      for (let c = 0; c < 3; c++) {
        for (let r = 0; r < 2; r++) {
          const g = tileGeometry(tile(c, r), 16 / 9, 72);
          expect(g).toMatchObject({ width: 146, height: 244, fullWidth: 868, fullHeight: 488 });
          expect(frameFitsBox(image, g, { sw: g.width, sh: g.height }, boxOf(tile(c, r)), dpr), `dpr ${dpr} tile ${c},${r}`).toBe(true);
        }
      }
    }
  });

  it("still refuses a frame rendered for another tiling", () => {
    const g = tileGeometry(tile(1, 0), 16 / 9, 72);
    // The same stream against the neighbouring column's place, and against a tile half the height.
    expect(frameFitsBox(image, g, { sw: g.width, sh: g.height }, boxOf(tile(2, 0)), 1)).toBe(false);
    expect(frameFitsBox(image, g, { sw: g.width, sh: g.height }, { ...boxOf(tile(1, 0)), h: 270 }, 1)).toBe(false);
  });
});

describe("a frozen picture takes a frame for a tile that had none", () => {
  const b = (id: string, ts: number[]) => ({ id, ts });
  const frozen: SyncChoice = {
    T: 2,
    show: new Map([
      ["a", { kind: "sync", t: 2 }],
      ["b", { kind: "empty" }],
      ["c", { kind: "waiting" }],
    ]),
  };

  it("takes the newest frame at or before T for a tile that shows none, and leaves the others alone", () => {
    const got = acquireFrozen(frozen, [b("a", [2, 2.1, 2.2]), b("b", [1.8, 1.9, 2.5]), b("c", [])]);
    expect(got).not.toBeNull();
    expect(got!.T).toBe(2);
    expect(got!.show.get("a")).toEqual({ kind: "sync", t: 2 });
    expect(got!.show.get("b")).toEqual({ kind: "behind", t: 1.9 });
    expect(got!.show.get("c")).toEqual({ kind: "waiting" });
  });

  it("shows a frame at T as in sync", () => {
    expect(acquireFrozen(frozen, [b("b", [1.9, 2])])!.show.get("b")).toEqual({ kind: "sync", t: 2 });
  });

  it("takes the oldest frame after T, dimmed, when a reopened stream has nothing older", () => {
    expect(acquireFrozen(frozen, [b("b", [3.1, 3.2])])!.show.get("b")).toEqual({ kind: "behind", t: 3.1 });
  });

  it("changes nothing when no tile that shows none has a frame, or every tile shows one", () => {
    expect(acquireFrozen(frozen, [b("a", [2, 2.1]), b("b", []), b("c", [])])).toBeNull();
    expect(acquireFrozen({ T: 2, show: new Map([["a", { kind: "behind", t: 1.9 }]]) }, [b("a", [2.5])])).toBeNull();
  });

  it("does not add a tile the choice never named", () => {
    expect(acquireFrozen(frozen, [b("d", [2])])).toBeNull();
  });
});

describe("a half that arrives late does not strobe", () => {
  // The wall as the page's frame worker runs it: every tile at 30 fps, each stream's
  // frames decoded in order (a decode that takes long delays the ones behind it), the
  // worker keeping at most BUFFER_FRAMES decoded frames per stream and releasing those
  // before the shown t, and a draw every 1/60 s. The second half's frames reach the page
  // 0.13 s after the first's, and one decode in a hundred takes 0.45 to 0.52 s instead of
  // about 0.25 s: what the owner's Mac measured on the staging wall when every fcvm tile
  // flipped between in step and dimmed every few hundred ms.
  function simulate(seconds: number): { onsets: Map<string, number>; lastT: number | null; end: number } {
    let seed = 11;
    const rnd = () => ((seed = (seed * 1103515245 + 12345) % 2 ** 31) / 2 ** 31);
    const FPS = 30;
    const tiles = Array.from({ length: 16 }, (_, i) => ({ id: i < 8 ? `fcvm:${i + 1}` : `ec2:${i - 7}`, late: i < 8 ? 0.13 : 0 }));
    // When each frame k of each tile is decoded and in the worker's buffer.
    const ready = new Map<string, number[]>();
    for (const tile of tiles) {
      const out: number[] = [];
      let last = 0;
      for (let k = 0; k <= seconds * FPS; k++) {
        const arrives = k / FPS + 0.04 + tile.late;
        const decode = rnd() < 0.01 ? 0.45 + rnd() * 0.07 : 0.24 + rnd() * 0.02;
        // Decoded frames come out in order, so a long decode holds back the ones after it.
        last = Math.max(last, arrives + decode);
        out.push(last);
      }
      ready.set(tile.id, out);
    }
    const held = new Map<string, number[]>(tiles.map((t) => [t.id, []]));
    const next = new Map<string, number>(tiles.map((t) => [t.id, 0]));
    const kinds = new Map<string, string>();
    const onsets = new Map<string, number>(tiles.map((t) => [t.id, 0]));
    let prevT: number | null = null;
    let synced = new Set<string>();
    for (let now = 0; now < seconds; now += 1 / 60) {
      for (const tile of tiles) {
        const r = ready.get(tile.id)!;
        const buf = held.get(tile.id)!;
        let k = next.get(tile.id)!;
        while (k < r.length && r[k]! <= now) buf.push(k++ / FPS);
        next.set(tile.id, k);
        while (buf.length > BUFFER_FRAMES) buf.shift();
      }
      const c = chooseCommonT(
        tiles.map((t) => ({ id: t.id, ts: held.get(t.id)! })),
        prevT,
        undefined,
        undefined,
        synced,
      );
      if (c.T !== null) prevT = c.T;
      synced = new Set([...c.show].filter(([, s]) => s.kind === "sync").map(([id]) => id));
      for (const tile of tiles) {
        const kind = c.show.get(tile.id)?.kind ?? "none";
        if (now > 2 && kinds.get(tile.id) === "sync" && kind === "behind") onsets.set(tile.id, onsets.get(tile.id)! + 1);
        kinds.set(tile.id, kind);
        const keep = releaseBefore(c, tile.id);
        const buf = held.get(tile.id)!;
        if (keep !== null) while (buf.length > 1 && buf[0]! < keep) buf.shift();
      }
    }
    return { onsets, lastT: prevT, end: seconds };
  }

  it("keeps every tile in step through decode stalls, waiting for the late half", () => {
    const { onsets, lastT, end } = simulate(12);
    expect(Object.fromEntries(onsets)).toEqual(Object.fromEntries([...onsets.keys()].map((id) => [id, 0])));
    // The image waits for the late half, and only for it: it is never more than a second behind.
    expect(lastT).not.toBeNull();
    expect(lastT!).toBeGreaterThan(end - 1);
  });
});
