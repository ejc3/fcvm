// Blocks to faces: a volume of blocks in, the visible faces out, eight bytes each. The volume is
// filled by minecraft-scene.ts; the faces are drawn by app/_wall/minecraft-gl.ts, whose vertex
// shader reads them from a texture. Pure.
//
// A face carries its place, its texture layer, and for each corner how closed in it is (ambient
// occlusion) and how much sky it sees, so the shader needs no other picture of the world. Faces
// between two solid blocks are left out, equal faces in a row become one, and the world is cut
// into sections: one block changed is one section meshed and sent to the GPU again.

import { BLOCK_FACES, layer } from "./minecraft-textures.ts";
import { BLOCKS } from "./minecraft.ts";

/** A section's side, blocks. */
export const SECTION = 32;
/** Words a face takes. */
export const FACE_WORDS = 2;
/** Directions of a face; the last two are cut-outs through the middle of a block: a plant's crossed pair, or a panel along x (crossA) or z (crossB). */
export const DIR = { up: 0, down: 1, east: 2, west: 3, south: 4, north: 5, crossA: 6, crossB: 7 } as const;
/** The longest run of equal faces drawn as one. */
export const MAX_RUN = 32;
/** A column's flags in `Volume.flags`. */
export const COLUMN_RECENT = 1;
export const COLUMN_DIFF = 2;

/** What a cut-out is, in place of the light in its corners: a plant's diagonal, or a panel, whole or the half of it towards 0 or away from it. */
export const CUTOUT = { diagonal: 255, whole: 1, low: 2, high: 3, post: 4 } as const;

/** What a block does to its neighbours' faces and light. */
const CUBE = 1;
const LOG = 2;
const LEAVES = 3;
const GLASS = 4;
const CROSS = 5;
const WATER = 6;
const PANEL = 7;
const KIND_OF = { cube: CUBE, log: LOG, leaves: LEAVES, glass: GLASS, cross: CROSS, panel: PANEL, water: WATER } as const;

// Tables by block code: 0 is air, a block's place in BLOCKS plus one otherwise.
const KIND = new Uint8Array(256);
const TOP = new Uint8Array(256);
const SIDE = new Uint8Array(256);
const BOTTOM = new Uint8Array(256);
/** Closes in the corners beside it, and keeps the sky from what is under it. */
const SHADES = new Uint8Array(256);
const PICKS: number[][] = [];
BLOCKS.forEach((name, m) => {
  const f = BLOCK_FACES[name];
  KIND[m + 1] = KIND_OF[f.shape];
  TOP[m + 1] = layer(f.top);
  SIDE[m + 1] = layer(f.side);
  BOTTOM[m + 1] = layer(f.bottom);
  SHADES[m + 1] = f.shape === "cube" || f.shape === "log" || f.shape === "leaves" ? 1 : 0;
  PICKS[m + 1] = (f.kinds ?? []).map(layer);
});

/**
 * Columns of blocks, `w` x `h` of them with a ring of air round them. A block of height byte b
 * (its top face at y = b) is at `(b - floor)` in its column; level 0 is the bedrock under `floor`.
 */
export interface Volume {
  w: number;
  h: number;
  /** Levels a column has: a multiple of 16, air at the top. */
  high: number;
  floor: number;
  /** Block codes, a column after another: 0 air, else the block's place in BLOCKS plus one. */
  blocks: Uint8Array;
  /** Per column (ring included): COLUMN_RECENT, COLUMN_DIFF. */
  flags: Uint8Array;
  /** Per column: the height byte of the land in it (255: not said). What stands higher was put up there, and is left out where it hides what the camera follows. */
  land: Uint8Array;
}

/** Levels for a world whose highest block's byte is `top`, with room so that a tower's next blocks fit. */
export const levelsFor = (floor: number, top: number): number => ((top - floor + 2 + 15) >> 4) << 4;

export function makeVolume(w: number, h: number, floor: number, high: number, reuse: Volume | null = null): Volume {
  if (reuse !== null && reuse.w === w && reuse.h === h && reuse.high === high) {
    reuse.blocks.fill(0);
    reuse.flags.fill(0);
    reuse.land.fill(255);
    reuse.floor = floor;
    return reuse;
  }
  const n = (w + 2) * (h + 2);
  return { w, h, high, floor, blocks: new Uint8Array(n * high), flags: new Uint8Array(n), land: new Uint8Array(n).fill(255) };
}

export interface McSection {
  /** Blocks from the world's corner, and the height bytes the faces span: for leaving out what the camera cannot see. */
  min: readonly [number, number, number];
  max: readonly [number, number, number];
  /** Solid faces, then faces with holes and logs, then water: FACE_WORDS words each. */
  faces: Uint32Array;
  solid: number;
  cut: number;
  water: number;
}

/** Faces written into one array that grows and is kept between sections. */
class Faces {
  buf = new Uint32Array(1 << 14);
  n = 0;
  put(a: number, b: number): number {
    if (this.n + 2 > this.buf.length) {
      const next = new Uint32Array(this.buf.length * 2);
      next.set(this.buf);
      this.buf = next;
    }
    this.buf[this.n] = a;
    this.buf[this.n + 1] = b;
    this.n += 2;
    return this.n - 2;
  }
  /** Make the face at `at` one longer; with `up`, its top one higher. */
  grow(at: number, up: boolean): void {
    this.buf[at + 1]! += 1 << 23;
    if (up) this.buf[at]! += 1 << 20;
  }
  length(at: number): number {
    return ((this.buf[at + 1]! >>> 23) & 31) + 1;
  }
}
const SOLID = new Faces();
const CUT = new Faces();
const WET = new Faces();

export interface McFace {
  x: number;
  z: number;
  /** The height byte of the face's upper edge. */
  y: number;
  dir: number;
  /** One block wide whatever the scene's step. */
  fine: boolean;
  layer: number;
  /** Which part of its sheet a cut-out or a panel draws; null for a block's side. */
  part: keyof typeof CUTOUT | null;
  /** Per corner, 0 (closed in) to 3; corners are (u, v) = 00, 10, 01, 11. */
  ao: readonly number[];
  sky: readonly number[];
  run: number;
  recent: boolean;
  diff: boolean;
  /** A block over its column's land that is no tree's: left out where it hides what the camera looks at. */
  built: boolean;
  /** A tree's leaves or trunk: left out between the camera and what it looks at. */
  canopy: boolean;
}

const PARTS = Object.keys(CUTOUT) as (keyof typeof CUTOUT)[];

/** Face `k` of a packed list: the layout the vertex shader reads (FACE_VS in minecraft-gl.ts). */
export function unpackFace(faces: Uint32Array, k: number): McFace {
  const a = faces[k * 2]!;
  const b = faces[k * 2 + 1]!;
  const four = (v: number) => [v & 3, (v >> 2) & 3, (v >> 4) & 3, (v >> 6) & 3];
  return {
    x: a & 1023,
    z: (a >>> 10) & 1023,
    y: (a >>> 20) & 255,
    dir: (a >>> 28) & 7,
    fine: a >>> 31 === 1,
    layer: b & 127,
    part: ((a >>> 28) & 7) < DIR.crossA ? null : PARTS.find((p) => CUTOUT[p] === ((b >>> 7) & 255))!,
    ao: four((b >>> 7) & 255),
    sky: four((b >>> 15) & 255),
    run: ((b >>> 23) & 31) + 1,
    built: ((b >>> 28) & 1) === 1,
    recent: ((b >>> 29) & 1) === 1,
    diff: ((b >>> 30) & 1) === 1,
    canopy: b >>> 31 === 1,
  };
}

const BUILT = 1 << 28;
const DOOR = 1 + BLOCKS.indexOf("door");
const OPEN = 255;
const corner = (a: number, b: number, c: number) => (a & b ? 0 : 3 - a - b - c);
/** Sky a corner sees when 0 to 4 of the columns round it have something overhead. */
const SKY4 = [3, 2, 2, 1, 0];
const SKY2 = [3, 2, 0];

/** The highest block of each column: any, and any that keeps the sky out; and how far up from the floor it is unbroken cube. */
export interface Tops {
  any: Uint16Array;
  shade: Uint16Array;
  filled: Uint16Array;
}

export function topsOf(v: Volume): Tops {
  const n = (v.w + 2) * (v.h + 2);
  const t = { any: new Uint16Array(n), shade: new Uint16Array(n), filled: new Uint16Array(n) };
  updateTops(t, v, -1, -1, v.w + 1, v.h + 1);
  return t;
}

/** Look again at the columns [x0, x1) x [z0, z1). */
export function updateTops(t: Tops, v: Volume, x0: number, z0: number, x1: number, z1: number): void {
  const { blocks, high } = v;
  for (let z = z0; z < z1; z++) {
    for (let x = x0; x < x1; x++) {
      const c = (z + 1) * (v.w + 2) + x + 1;
      const o = c * high;
      let k = high - 1;
      while (k > 0 && blocks[o + k] === 0) k--;
      t.any[c] = k;
      while (k > 0 && SHADES[blocks[o + k]!] === 0) k--;
      t.shade[c] = k;
      let f = 0;
      while (f + 1 < high && KIND[blocks[o + f + 1]!] === CUBE) f++;
      t.filled[c] = f;
    }
  }
}

/** Which way each side looks: the column beside it, and the one its u = 0 corners lean to (in units of a row, then a column). */
const SIDES = [
  { dir: DIR.east, n: [0, 1], u: [1, 0] },
  { dir: DIR.west, n: [0, -1], u: [-1, 0] },
  { dir: DIR.south, n: [1, 0], u: [0, -1] },
  { dir: DIR.north, n: [-1, 0], u: [0, 1] },
] as const;

/**
 * The faces of the columns [x0, x1) x [z0, z1) of `v`. `scale` is how many blocks a column spans,
 * `at` the block its corner is at; `fine` marks faces one block wide in a scene of a larger step.
 * `detail` 1 leaves out plants; 0 also undersides, and the light in the corners of walls, so that
 * a wall is one face from top to bottom.
 */
export function meshSection(v: Volume, t: Tops, x0: number, z0: number, x1: number, z1: number, scale: number, at: readonly [number, number] = [0, 0], fine = false, detail: 0 | 1 | 2 = 2): McSection {
  const { blocks, high, floor, flags } = v;
  const row = v.w + 2;
  const { any, shade, filled } = t;
  SOLID.n = CUT.n = WET.n = 0;
  const fineBit = fine ? 0x80000000 : 0;
  const sideN = SIDES.map((s) => s.n[0] * row + s.n[1]);
  const sideU = SIDES.map((s) => s.u[0] * row + s.u[1]);
  let low = 255;
  let top = 0;
  /** 1 when the block at level k of column c closes in the corners beside it. */
  const joins = (code: number) => KIND[code] === CUBE || KIND[code] === LOG || KIND[code] === GLASS || KIND[code] === PANEL;
  const occ = (c: number, k: number) => SHADES[blocks[c * high + k]!]!;
  /** 1 when something over level k of column c keeps the sky out, and it is not a wall right there (that is `occ`). */
  const covered = (c: number, k: number) => (shade[c]! > k && SHADES[blocks[c * high + k]!] === 0 ? 1 : 0);
  const depthAt = (c: number, k: number, w: number) => {
    if (blocks[c * high + k] !== w) return -1;
    let d = 1;
    while (d < 7 && k - d > 0 && blocks[c * high + k - d] === w) d++;
    return d;
  };
  for (let cz = z0; cz < z1; cz++) {
    // the last faces upward in this row, one for ground and one for what hangs over it
    const last = [-1, -1, -1];
    const lastKey = [0, 0, 0];
    const lastX = [-9, -9, -9];
    for (let cx = x0; cx < x1; cx++) {
      const c = (cz + 1) * row + cx + 1;
      const o = c * high;
      // a face says its height in a byte: what stands over the highest one is not drawn
      const hi = Math.min(any[c]!, 255 - floor);
      if (hi === 0) continue;
      const fl = (flags[c]! & COLUMN_RECENT ? 1 << 29 : 0) | (flags[c]! & COLUMN_DIFF ? 1 << 30 : 0);
      const land = v.land[c]!;
      let leaf = -1;
      const place = ((at[0] + cx * scale) | ((at[1] + cz * scale) << 10) | fineBit) >>> 0;
      // below the lowest block a neighbour leaves open, everything is hidden
      let from = filled[c]!;
      for (let s = 0; s < 4; s++) from = Math.min(from, filled[c + sideN[s]!]! + 1);
      // but for what a build stands on or against, which shows where the build is cut open
      from = Math.min(from, land - floor);
      for (let s = 0; s < 4; s++) from = Math.min(from, v.land[c + sideN[s]!]! - floor + 1);
      if (from < 1) from = 1;
      if (floor + from - 1 < low) low = floor + from - 1;
      if (floor + hi > top) top = floor + hi;
      // each side's face being drawn upward: where it is, and what the next must equal
      const run = [-1, -1, -1, -1];
      const runKey = [0, 0, 0, 0];
      const runK = [0, 0, 0, 0];
      const runIn = [SOLID, SOLID, SOLID, SOLID];
      for (let k = from; k <= hi; k++) {
        const b = blocks[o + k]!;
        if (b === 0) continue;
        const kind = KIND[b]!;
        const y = floor + k;
        if (kind === CROSS) {
          if (detail === 2) {
            const picks = PICKS[b]!;
            const px = at[0] + cx;
            const pz = at[1] + cz;
            const pick = picks[((Math.imul(px >> 2, 73856093) ^ Math.imul(pz >> 2, 19349663)) >>> 4) % picks.length]!;
            const sky = covered(c, k) ? 0 : OPEN;
            const w1 = (pick | (CUTOUT.diagonal << 7) | (sky << 15) | fl) >>> 0;
            CUT.put((place | (y << 20) | (DIR.crossA << 28)) >>> 0, w1);
            CUT.put((place | (y << 20) | (DIR.crossB << 28)) >>> 0, w1);
          }
          continue;
        }
        if (kind === PANEL) {
          if (detail === 2) {
            const [east, west, south, north] = sideN.map((d) => joins(blocks[(c + d) * high + k]!));
            const upper = blocks[o + k - 1] === b && blocks[o + k + 1] !== b;
            const sky = covered(c, k) ? 0 : OPEN;
            const put = (dir: number, low: boolean, high: boolean) => {
              const part = low && high ? CUTOUT.whole : !low && !high ? CUTOUT.post : low ? CUTOUT.low : CUTOUT.high;
              CUT.put((place | (y << 20) | (dir << 28)) >>> 0, ((upper ? TOP[b]! : SIDE[b]!) | (part << 7) | (sky << 15) | fl | (y > land ? BUILT : 0)) >>> 0);
            };
            const alongX = east! || west!;
            const alongZ = south! || north!;
            // a door is one leaf; the rest turn a corner, and one that joins nothing is a post
            if (b === DOOR) put(alongX || !alongZ ? DIR.crossA : DIR.crossB, true, true);
            else {
              if (alongX || !alongZ) put(DIR.crossA, west!, east!);
              if (alongZ || !alongX) put(DIR.crossB, north!, south!);
            }
          }
          continue;
        }
        const out = kind === CUBE ? SOLID : kind === WATER ? WET : CUT;
        // a log with leaves over it is a tree's trunk
        if (kind === LOG && leaf < 0) for (leaf = hi; leaf > 0 && KIND[blocks[o + leaf]!] !== LEAVES; ) leaf--;
        const canopy = kind === LEAVES || (kind === LOG && k < leaf) ? 0x80000000 : y > land && kind !== WATER ? BUILT : 0;
        // upward
        const over = blocks[o + k + 1]!;
        if (over === 0 || (KIND[over] !== CUBE && over !== b) || y === land || (y > land && detail > 0 && kind === CUBE)) {
          let ao = OPEN;
          let sky = OPEN;
          const N = c - row;
          const S = c + row;
          const u = k + 1;
          if (kind === WATER) {
            // a surface's corners carry how deep the water is instead
            const own = depthAt(c, k, b);
            const mean = (p: number, q: number, r: number) => {
              let sum = own;
              let m = 1;
              for (const j of [p, q, r]) {
                const d = depthAt(j, k, b);
                if (d > 0) {
                  sum += d;
                  m++;
                }
              }
              return Math.min(3, sum / m / 2) | 0;
            };
            sky = mean(c - 1, S, S - 1) | (mean(c + 1, S, S + 1) << 2) | (mean(c - 1, N, N - 1) << 4) | (mean(c + 1, N, N + 1) << 6);
          } else if (shade[c]! > k || shade[N]! > k || shade[S]! > k || shade[c - 1]! > k || shade[c + 1]! > k || shade[N - 1]! > k || shade[N + 1]! > k || shade[S - 1]! > k || shade[S + 1]! > k) {
            const w = occ(c - 1, u);
            const e = occ(c + 1, u);
            const n = occ(N, u);
            const s = occ(S, u);
            ao = corner(w, s, occ(S - 1, u)) | (corner(e, s, occ(S + 1, u)) << 2) | (corner(w, n, occ(N - 1, u)) << 4) | (corner(e, n, occ(N + 1, u)) << 6);
            const me = covered(c, u);
            const cw = w ? me : covered(c - 1, u);
            const ce = e ? me : covered(c + 1, u);
            const cn = n ? me : covered(N, u);
            const cs = s ? me : covered(S, u);
            sky = SKY4[me + cw + cs + covered(S - 1, u)]! | (SKY4[me + ce + cs + covered(S + 1, u)]! << 2) | (SKY4[me + cw + cn + covered(N - 1, u)]! << 4) | (SKY4[me + ce + cn + covered(N + 1, u)]! << 6);
          }
          const w0 = (place | (y << 20)) >>> 0;
          const w1 = (TOP[b]! | (ao << 7) | (sky << 15) | fl | canopy) >>> 0;
          const flat = (ao === OPEN || ao === 0) && (sky === OPEN || sky === 0 || sky === 0b01010101 || sky === 0b10101010);
          const lane = kind === CUBE ? 0 : kind === WATER ? 1 : 2;
          const key = (w1 ^ Math.imul(y, 0x9e3779b1)) >>> 0;
          if (flat && last[lane]! >= 0 && lastX[lane] === cx - 1 && lastKey[lane] === key && out.length(last[lane]!) < MAX_RUN) out.grow(last[lane]!, false);
          else last[lane] = flat ? out.put(w0, w1) : (out.put(w0, w1), -1);
          lastX[lane] = cx;
          lastKey[lane] = key;
        }
        // downward: only what hangs shows an underside
        if (detail > 0 && k > 1) {
          const under = blocks[o + k - 1]!;
          if (under === 0 || (KIND[under] !== CUBE && under !== b && kind !== WATER && KIND[under] !== WATER && KIND[under] !== LOG)) {
            out.put((place | ((y - 1) << 20) | (DIR.down << 28)) >>> 0, (BOTTOM[b]! | (OPEN << 7) | (0b01010101 << 15) | fl | canopy) >>> 0);
          }
        }
        // the four sides
        for (let s = 0; s < 4; s++) {
          const nc = c + sideN[s]!;
          const nb = blocks[nc * high + k]!;
          if (nb !== 0 && !(y <= land && y > v.land[nc]! && kind !== WATER) && (KIND[nb] === CUBE || nb === b || (kind === WATER && KIND[nb] !== CROSS))) {
            run[s] = -1;
            continue;
          }
          let ao = OPEN;
          let sky = OPEN;
          const p = nc + sideU[s]!;
          const q = nc - sideU[s]!;
          if (detail > 0 && kind !== WATER && (shade[nc]! >= k - 1 || shade[p]! >= k - 1 || shade[q]! >= k - 1)) {
            const a0 = occ(p, k);
            const a1 = occ(q, k);
            const dn = k > 1 ? occ(nc, k - 1) : 0;
            const up = occ(nc, k + 1);
            ao = corner(a0, dn, k > 1 ? occ(p, k - 1) : 0) | (corner(a1, dn, k > 1 ? occ(q, k - 1) : 0) << 2) | (corner(a0, up, occ(p, k + 1)) << 4) | (corner(a1, up, occ(q, k + 1)) << 6);
            const me = covered(nc, k);
            const s0 = SKY2[me + (a0 ? me : covered(p, k))]!;
            const s1 = SKY2[me + (a1 ? me : covered(q, k))]!;
            sky = s0 | (s1 << 2) | (s0 << 4) | (s1 << 6);
          } else if (kind === WATER) sky = 0b01010101;
          const w1 = (SIDE[b]! | (ao << 7) | (sky << 15) | fl | canopy) >>> 0;
          if (run[s]! >= 0 && runK[s] === k - 1 && runKey[s] === w1 && ao === OPEN && runIn[s] === out && out.length(run[s]!) < MAX_RUN) out.grow(run[s]!, true);
          else run[s] = out.put((place | (y << 20) | (SIDES[s]!.dir << 28)) >>> 0, w1);
          runK[s] = k;
          runKey[s] = w1;
          runIn[s] = out;
        }
      }
    }
  }
  const faces = new Uint32Array(SOLID.n + CUT.n + WET.n);
  faces.set(SOLID.buf.subarray(0, SOLID.n));
  faces.set(CUT.buf.subarray(0, CUT.n), SOLID.n);
  faces.set(WET.buf.subarray(0, WET.n), SOLID.n + CUT.n);
  return {
    min: [at[0] + x0 * scale, Math.min(low, top), at[1] + z0 * scale],
    max: [at[0] + x1 * scale, top, at[1] + z1 * scale],
    faces,
    solid: SOLID.n / FACE_WORDS,
    cut: CUT.n / FACE_WORDS,
    water: WET.n / FACE_WORDS,
  };
}

/** Which sections of `side` columns hold a column that differs between two volumes, or stand beside one (its light and its sides reach a block over). */
export function changedSections(a: Volume, b: Volume, side: number): Uint8Array | null {
  if (a.w !== b.w || a.h !== b.h || a.high !== b.high || a.floor !== b.floor) return null;
  const nx = Math.ceil(a.w / side);
  const nz = Math.ceil(a.h / side);
  const out = new Uint8Array(nx * nz);
  const A = new Uint32Array(a.blocks.buffer);
  const B = new Uint32Array(b.blocks.buffer);
  const words = a.high >> 2;
  const row = a.w + 2;
  for (let z = 0; z < a.h; z++) {
    for (let x = 0; x < a.w; x++) {
      const c = (z + 1) * row + x + 1;
      let same = a.flags[c] === b.flags[c] && a.land[c] === b.land[c];
      for (let i = c * words, e = i + words; same && i < e; i++) same = A[i] === B[i];
      if (same) continue;
      for (const zz of [z - 1, z + 1]) {
        for (const xx of [x - 1, x + 1]) {
          const sx = Math.min(nx - 1, Math.max(0, Math.floor(xx / side)));
          const sz = Math.min(nz - 1, Math.max(0, Math.floor(zz / side)));
          out[sz * nx + sx] = 1;
        }
      }
    }
  }
  return out;
}

/** Whether a block code is water, and whether it is something to stand on (or in the way): for whoever fills a volume. */
export const isWater = (code: number): boolean => KIND[code] === WATER;
export const isFirm = (code: number): boolean => KIND[code] === CUBE || KIND[code] === GLASS;
export const isLog = (code: number): boolean => KIND[code] === LOG;
export const isLeaves = (code: number): boolean => KIND[code] === LEAVES;
/** How a block code's faces are drawn: for the tests and for whoever fills a volume. */
export const isCube = (code: number): boolean => KIND[code] === CUBE;
