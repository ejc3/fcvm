// The Minecraft view's block and figure textures, 16 x 16 pixels each, drawn here in code: every
// pixel comes from the small seeded generators below, in the pixel style block games share. None
// is copied, traced or converted from the game or from a texture pack, and there is no image file.
//
// A layer is one texture. BLOCK_FACES names the layers of every block the tile can send
// (its top, its sides, its underside) and the shape it is drawn as; app/_wall/minecraft-gl.ts puts
// the layers in one texture array with the smaller copies `textureLevels` makes of them.

import { BLOCKS, MATERIAL_COLORS, MATERIALS } from "./minecraft.ts";

export type Material = (typeof MATERIALS)[number];
export type Block = (typeof BLOCKS)[number];

/** Pixels along a texture's side. */
export const TEX = 16;
/** Texture sizes: 16, 8, 4, 2 and 1 pixels. */
export const TEX_LEVELS = 5;

type Rgb = readonly [number, number, number];

const DYES = MATERIALS.slice(MATERIALS.indexOf("white"));

function rng(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function seedOf(name: string): number {
  let h = 2166136261;
  for (let i = 0; i < name.length; i++) h = Math.imul(h ^ name.charCodeAt(i), 16777619);
  return h >>> 0;
}

/** One texture being drawn: RGBA, row 0 at the top. Writes wrap at the edges, so a pattern repeats without a seam. */
class Tile {
  readonly px = new Uint8Array(TEX * TEX * 4);
  readonly r: () => number;
  constructor(name: string) {
    this.r = rng(seedOf(name));
  }
  set(x: number, y: number, c: Rgb, k = 1, a = 255): void {
    const o = (((y % TEX) + TEX) % TEX) * TEX * 4 + (((x % TEX) + TEX) % TEX) * 4;
    for (let i = 0; i < 3; i++) this.px[o + i] = Math.max(0, Math.min(255, Math.round(c[i]! * k)));
    this.px[o + 3] = a;
  }
  each(f: (x: number, y: number) => void): this {
    for (let y = 0; y < TEX; y++) for (let x = 0; x < TEX; x++) f(x, y);
    return this;
  }
  /** Every pixel one of `shades`, the first ones more often. */
  speckle(shades: readonly Rgb[], lean = 1.5): this {
    return this.each((x, y) => this.set(x, y, shades[Math.min(shades.length - 1, Math.floor(this.r() ** lean * shades.length))]!));
  }
  /** `n` short horizontal streaks of `c`. */
  streaks(n: number, c: Rgb, min: number, max: number): this {
    for (let k = 0; k < n; k++) {
      const x = Math.floor(this.r() * TEX);
      const y = Math.floor(this.r() * TEX);
      const len = min + Math.floor(this.r() * (max - min + 1));
      for (let i = 0; i < len; i++) this.set(x + i, y, c);
    }
    return this;
  }
  /** `n` blobs of `c`, two or three pixels each. */
  blobs(n: number, c: Rgb): this {
    for (let k = 0; k < n; k++) {
      const x = Math.floor(this.r() * TEX);
      const y = Math.floor(this.r() * TEX);
      this.set(x, y, c);
      this.set(x + 1, y, c);
      if (this.r() < 0.5) this.set(x + (this.r() < 0.5 ? 0 : 1), y + 1, c);
    }
    return this;
  }
  /** Rounded stones over the whole tile: `n` centres, each stone lit from above left, `gap` between them. */
  stones(n: number, shades: readonly Rgb[], gap: Rgb | null): this {
    const at: { x: number; y: number; c: Rgb }[] = [];
    // spread the centres: each new one is the furthest of a few tries from those placed
    for (let k = 0; k < n; k++) {
      let best = { x: 0, y: 0, d: -1 };
      for (let t = 0; t < 14; t++) {
        const p = { x: this.r() * TEX, y: this.r() * TEX };
        const d = at.length === 0 ? 1 : Math.min(...at.map((q) => wrapDist(p.x, p.y, q.x, q.y)));
        if (d > best.d) best = { ...p, d };
      }
      at.push({ x: best.x, y: best.y, c: shades[k % shades.length]! });
    }
    return this.each((x, y) => {
      const near = at.map((q) => ({ q, d: wrapDist(x + 0.5, y + 0.5, q.x, q.y) })).sort((a, b) => a.d - b.d);
      const edge = near[1]!.d - near[0]!.d;
      const { q } = near[0]!;
      if (gap !== null && edge < 0.9) return this.set(x, y, gap, 0.9 + this.r() * 0.2);
      const lit = (wrapDelta(x + 0.5, q.x) + wrapDelta(y + 0.5, q.y)) / 7;
      this.set(x, y, q.c, 1 - lit * 0.22 + (this.r() - 0.5) * 0.08);
    });
  }
}

const wrapDelta = (a: number, b: number) => {
  const d = a - b;
  return d > TEX / 2 ? d - TEX : d < -TEX / 2 ? d + TEX : d;
};
const wrapDist = (ax: number, ay: number, bx: number, by: number) => Math.hypot(wrapDelta(ax, bx), wrapDelta(ay, by));
const mul = (c: Rgb, k: number): Rgb => [c[0] * k, c[1] * k, c[2] * k];
const hex = (s: string): Rgb => {
  const v = Number.parseInt(s.slice(1), 16);
  return [(v >> 16) & 255, (v >> 8) & 255, v & 255];
};
/** Shades of one colour, darker to lighter, the middle ones first (`speckle` leans on them). */
const shadesOf = (c: Rgb, spread: number): Rgb[] => [1, 1 - spread * 0.5, 1 + spread * 0.5, 1 - spread, 1 + spread].map((k) => mul(c, k));

const DIRT = shadesOf([134, 96, 67], 0.2);
const GRASS: readonly Rgb[] = [[106, 159, 62], [96, 147, 55], [116, 170, 70], [84, 133, 48], [127, 181, 80]];
const LEAF: readonly Rgb[] = [[66, 120, 38], [54, 102, 31], [79, 137, 47], [43, 84, 25], [93, 152, 58]];
const BARK: readonly Rgb[] = [[104, 80, 48], [88, 67, 40], [119, 93, 57], [72, 54, 32]];
const BIRCH_LEAF: readonly Rgb[] = [[112, 146, 66], [98, 130, 56], [126, 162, 78], [80, 108, 44], [142, 178, 92]];
const SPRUCE_LEAF: readonly Rgb[] = [[52, 86, 58], [43, 73, 49], [62, 99, 67], [34, 59, 40], [73, 112, 78]];
const SPRUCE_BARK: readonly Rgb[] = [[68, 46, 28], [57, 38, 23], [80, 55, 34], [44, 29, 17]];
const PALE: Rgb = [178, 143, 88];
const SAND: Rgb = [220, 208, 160];
const SKIN: Rgb = [226, 180, 144];
const HAIR: Rgb = [62, 50, 52];
const CLOTH: Rgb = [58, 66, 98];

function dirt(t: Tile): Tile {
  return t.speckle(DIRT).blobs(3, [150, 132, 116]).blobs(4, [98, 68, 47]);
}

/** Dirt under a ragged fringe of `shades`, `min` to `max` pixels deep. */
function fringed(t: Tile, shades: readonly Rgb[], min: number, max: number): void {
  dirt(t);
  for (let x = 0; x < TEX; x++) {
    const deep = min + Math.floor(t.r() * (max - min + 1));
    for (let y = 0; y < deep; y++) t.set(x, y, shades[Math.floor(t.r() * shades.length)]!, y === deep - 1 ? 0.8 : 1);
  }
}

function planks(t: Tile, base: Rgb): void {
  const joints = [3, 11, 6, 14];
  t.each((x, y) => {
    const board = y >> 2;
    let k = [1, 0.95, 1.04, 0.97][board]!;
    if ((y & 3) === 3) k *= 0.68;
    else if (x === joints[board]) k *= 0.72;
    t.set(x, y, base, k * (0.97 + t.r() * 0.06));
  });
  for (let n = 0; n < 9; n++) {
    const y = Math.floor(t.r() * 4) * 4 + Math.floor(t.r() * 3);
    const x = Math.floor(t.r() * TEX);
    for (let i = 0; i < 3 + t.r() * 4; i++) if ((x + i) % TEX !== joints[y >> 2]) t.set(x + i, y, base, 0.86);
  }
}

const OAK: Rgb = [176, 140, 86];
const BIRCH: Rgb = [212, 196, 140];
const SPRUCE: Rgb = [118, 86, 52];

/** Bark in upright strips of `shades`, the last the darkest. */
function bark(t: Tile, shades: readonly Rgb[]): void {
  for (let x = 0; x < TEX; x++) {
    let c = shades[x % 4 === 3 ? 3 : Math.floor(t.r() * 3)]!;
    for (let y = 0; y < TEX; y++) {
      if (t.r() < 0.18) c = shades[Math.floor(t.r() * 4)]!;
      t.set(x, y, c, 0.95 + t.r() * 0.1);
    }
  }
}

/** A trunk cut across: rings of `pale` inside its bark. */
function rings(t: Tile, shades: readonly Rgb[], pale: Rgb): void {
  t.each((x, y) => {
    const ring = Math.max(Math.abs(x - 7.5), Math.abs(y - 7.5)) + 0.5;
    if (ring > 7) t.set(x, y, shades[Math.floor(t.r() * 3)]!);
    else t.set(x, y, pale, (Math.round(ring) % 2 === 0 ? 0.82 : 1.02) * (0.95 + t.r() * 0.1));
  });
}

function foliage(t: Tile, shades: readonly Rgb[]): void {
  t.each((x, y) => {
    if (t.r() < 0.2) return t.set(x, y, shades[3]!, 0.8, 0);
    t.set(x, y, shades[Math.floor(t.r() ** 1.2 * shades.length)]!);
  });
}

/** Dark boards in a frame, for what a carpenter makes. */
function boxed(t: Tile, base: Rgb): void {
  planks(t, base);
  t.each((x, y) => {
    if (x === 0 || y === 0 || x === 15 || y === 15) t.set(x, y, base, 0.55 + t.r() * 0.08);
  });
}

/** Squared stones with a face: the furnace's body. */
function masonry(t: Tile): void {
  t.each((x, y) => t.set(x, y, [118, 118, 120], (y === 0 || x === 0 ? 1.14 : y === 15 || x === 15 ? 0.72 : 1) * (0.93 + t.r() * 0.12)));
}

/** One half of a door in its place: a leaf of three boards with two bands across, and a window in the upper half. */
function doorHalf(t: Tile, upper: boolean): void {
  t.each((x, y) => {
    if (x < 1 || x > 14) return;
    const edge = x === 1 || x === 14 || (upper ? y === 0 : y === 15);
    const seam = x === 5 || x === 10;
    const band = upper ? y === 13 : y === 3 || y === 11;
    t.set(x, y, [150, 112, 66], (edge ? 0.62 : seam ? 0.74 : band ? 0.84 : 1) * (0.95 + t.r() * 0.08));
    if (upper && y > 2 && y < 9 && x > 2 && x < 13) {
      const bar = x === 7 || x === 8 || y === 5 || y === 6;
      if (!bar) t.set(x, y, [150, 112, 66], 1, 0);
    }
  });
  if (!upper) for (const y of [1, 2]) t.set(12, y, [60, 58, 60]);
}

/** Woven cloth of colour `c`: soft tufts, no hard edge, so a wall of it reads as blocks only by its own grain. */
function wool(t: Tile, c: Rgb): void {
  // a very dark or very light dye still needs a grain that shows
  const lift: Rgb = [c[0] + 8, c[1] + 8, c[2] + 9];
  t.each((x, y) => {
    const tuft = ((x + (y >> 1)) & 3) === 0 ? 0.86 : ((x + y) & 3) === 2 ? 1.07 : 0.98;
    t.set(x, y, lift, tuft * (0.95 + t.r() * 0.1));
  });
  t.streaks(7, mul(lift, 0.82), 1, 3);
  t.streaks(6, mul(lift, 1.1), 1, 3);
}

/** A picture in characters, one a pixel, 16 across: `key` gives each its colour, a space or "." is a hole. */
function drawn(t: Tile, rows: readonly string[], key: Record<string, Rgb>): void {
  t.each((x, y) => {
    const c = key[rows[y]?.[x] ?? "."];
    if (c) t.set(x, y, c, 0.94 + t.r() * 0.12);
  });
}

const FLOWER = [
  "................", "................", "................", "................",
  "................", ".......ab.......", "......abba......", "......bccb......",
  "......abba......", ".......ba.......", ".......s........", "....l..s........",
  "....ll.s..l.....", ".....lls.ll.....", "......lsll......", ".......s........",
] as const;

function blades(t: Tile, n: number, shades: readonly Rgb[], tall: number, head: Rgb | null): void {
  for (let k = 0; k < n; k++) {
    let x = 1 + ((k * 14) / (n - 1) + t.r() * 1.2 - 0.6);
    const lean = (t.r() - 0.5) * 0.5;
    const high = Math.round(tall * (0.55 + t.r() * 0.45));
    const c = shades[Math.floor(t.r() * shades.length)]!;
    for (let i = 0; i < high; i++) {
      const ripe = head !== null && i > high - 6;
      t.set(Math.max(0, Math.min(15, Math.round(x))), 15 - i, ripe ? head : c, (ripe && i % 2 === 0 ? 0.82 : 1) * (0.72 + (i / high) * 0.36));
      if (ripe && i % 2 === 1) t.set(Math.max(0, Math.min(15, Math.round(x) + 1)), 15 - i, head, 0.92);
      x += lean;
    }
  }
}

/** Cloth that takes the figure's own colour: alpha 0 says "tint", the pixel its brightness. */
const TINT = 0;
function shirt(t: Tile, x: number, y: number, k: number): void {
  t.set(x, y, [255, 255, 255], k * (0.9 + (((x >> 1) * 7 + (y >> 1) * 13) % 5) * 0.025), TINT);
}

function head(t: Tile, side: "front" | "side" | "top"): void {
  // 8 x 8 cells of two pixels
  const cell = (cx: number, cy: number, c: Rgb, k = 1) => {
    for (let y = 0; y < 2; y++) for (let x = 0; x < 2; x++) t.set(cx * 2 + x, cy * 2 + y, c, k);
  };
  for (let cy = 0; cy < 8; cy++) {
    for (let cx = 0; cx < 8; cx++) {
      const hair = side === "top" || cy < 2 || (side === "side" && (cy < 3 || (cx < 4 && cy < 6))) || (side === "front" && cy === 2 && (cx === 0 || cx === 7));
      cell(cx, cy, hair ? HAIR : SKIN, (hair ? 0.86 : 0.96) + t.r() * (hair ? 0.3 : 0.07));
    }
  }
  if (side !== "front") return;
  // a parting to one side, two dark eyes two cells high with a light in each, and a short smile
  cell(2, 2, HAIR);
  cell(1, 2, HAIR, 1.12);
  for (const cx of [2, 5]) {
    cell(cx, 3, [38, 34, 40]);
    cell(cx, 4, [38, 34, 40]);
    t.set(cx * 2, 6, [236, 240, 244]);
  }
  cell(1, 5, [226, 146, 118]);
  cell(6, 5, [226, 146, 118]);
  cell(3, 6, [142, 74, 64]);
  cell(4, 6, [142, 74, 64]);
}

/** Every layer, by name, in the order of the texture array. */
const DRAW: Record<string, (t: Tile) => void> = {
  unknown: (t) => t.speckle(shadesOf([44, 50, 60], 0.12)),
  water: (t) => {
    t.speckle(shadesOf([58, 104, 196], 0.05));
    t.streaks(9, [82, 132, 218], 3, 7).streaks(4, [112, 160, 232], 2, 4).streaks(5, [46, 88, 176], 3, 6);
  },
  grass_top: (t) => t.speckle(GRASS, 1.25),
  grass_side: (t) => fringed(t, GRASS, 3, 5),
  dirt: (t) => dirt(t),
  sand: (t) => t.speckle(shadesOf(SAND, 0.07)).blobs(5, mul(SAND, 0.92)).blobs(3, mul(SAND, 1.05)),
  stone: (t) => t.speckle(shadesOf([127, 127, 129], 0.05)).streaks(9, [112, 112, 114], 3, 7).streaks(6, [142, 142, 143], 2, 5).streaks(3, [104, 104, 107], 2, 4),
  gravel: (t) => t.stones(24, [[136, 128, 124], [116, 110, 108], [156, 148, 143], [104, 96, 94], [140, 122, 112]], null),
  snow: (t) => t.speckle(shadesOf([243, 249, 252], 0.025)),
  snow_side: (t) => fringed(t, [[243, 249, 252], [232, 241, 247]], 4, 6),
  ice: (t) => {
    t.speckle(shadesOf([158, 194, 244], 0.05));
    for (let k = 0; k < 5; k++) {
      const x = Math.floor(t.r() * TEX);
      const y = Math.floor(t.r() * TEX);
      for (let i = 0; i < 3 + t.r() * 4; i++) t.set(x + i, y - i, [214, 232, 255]);
    }
  },
  log_side: (t) => bark(t, BARK),
  log_end: (t) => rings(t, BARK, PALE),
  leaves: (t) => foliage(t, LEAF),
  lava: (t) => t.speckle([[214, 92, 22], [222, 110, 28], [204, 78, 18]]).blobs(12, [240, 158, 44]).blobs(6, [252, 206, 88]).streaks(5, [170, 52, 14], 2, 5),
  clay: (t) => t.speckle(shadesOf([160, 166, 180], 0.035)).streaks(5, [150, 156, 171], 2, 5),
  tall_grass: (t) => blades(t, 9, [GRASS[0]!, GRASS[1]!, GRASS[2]!], 14, null),
  planks: (t) => planks(t, OAK),
  brick: (t) =>
    t.each((x, y) => {
      const row = y >> 2;
      const across = (x + (row & 1) * 4) % 8;
      if ((y & 3) === 3 || across === 7) return t.set(x, y, [172, 160, 150], 0.92 + t.r() * 0.12);
      const one = ((row * 5 + ((x + (row & 1) * 4) >> 3) * 3) % 4) * 0.05;
      t.set(x, y, [156, 82, 66], ((y & 3) === 0 ? 1.1 : 0.98) - one + t.r() * 0.06);
    }),
  glass: (t) =>
    t.each((x, y) => {
      const rim = x === 0 || y === 0 || x === 15 || y === 15;
      const shine = (x + y === 8 && x > 1 && y > 1) || (x + y === 10 && x > 2 && y > 3) || (x + y === 23 && x > 9 && y > 9);
      if (rim) t.set(x, y, [186, 216, 224], x === 15 || y === 15 ? 0.8 : 1);
      else if (shine) t.set(x, y, [230, 246, 250]);
      else t.set(x, y, [186, 216, 224], 1, 0);
    }),
  path_top: (t) => t.speckle(shadesOf([156, 128, 74], 0.12)).blobs(5, [136, 108, 62]),
  path_side: (t) => fringed(t, shadesOf([156, 128, 74], 0.1), 2, 3),
  mud: (t) => t.speckle(shadesOf([66, 60, 64], 0.08)).streaks(5, [54, 48, 52], 2, 5),
  deepslate: (t) => t.speckle(shadesOf([80, 80, 86], 0.07)).streaks(11, [64, 64, 70], 4, 9).streaks(6, [98, 98, 104], 3, 6),
  netherrack: (t) => t.speckle(shadesOf([112, 50, 50], 0.16)).blobs(9, [82, 32, 34]).blobs(6, [142, 72, 70]),
  red_sand: (t) => t.speckle(shadesOf([192, 104, 36], 0.07)).blobs(5, [176, 92, 30]),
  flower_red: (t) => drawn(t, FLOWER, { a: [206, 40, 36], b: [232, 62, 50], c: [60, 26, 30], s: [74, 124, 42], l: [88, 146, 52] }),
  flower_yellow: (t) => drawn(t, FLOWER, { a: [244, 204, 48], b: [252, 226, 86], c: [226, 150, 30], s: [74, 124, 42], l: [88, 146, 52] }),
  flower_blue: (t) => drawn(t, FLOWER, { a: [96, 118, 224], b: [140, 160, 244], c: [242, 240, 226], s: [74, 124, 42], l: [88, 146, 52] }),
  crop: (t) => blades(t, 8, [[150, 158, 58], [168, 160, 62]], 15, [214, 178, 78]),
  metal: (t) =>
    t.each((x, y) => {
      const lit = x === 0 || y === 0 ? 1.08 : x === 15 || y === 15 ? 0.78 : y % 4 === 3 ? 0.93 : 1;
      t.set(x, y, [208, 210, 212], lit * (0.98 + t.r() * 0.03));
    }),
  glow: (t) => t.stones(13, [[250, 220, 134], [255, 238, 178], [232, 184, 96]], [156, 110, 58]),
  obsidian: (t) => t.speckle(shadesOf([24, 18, 36], 0.25)).blobs(6, [58, 42, 88]).streaks(4, [40, 30, 62], 2, 4),
  terracotta: (t) => t.speckle(shadesOf([154, 94, 68], 0.03)),
  moss: (t) => t.speckle([[92, 112, 46], [82, 100, 40], [104, 126, 54], [72, 90, 36]], 1.1),
  podzol_top: (t) => t.speckle([[112, 78, 40], [98, 68, 34], [126, 88, 46], [84, 58, 30]], 1.1).streaks(8, [146, 104, 52], 2, 4),
  podzol_side: (t) => fringed(t, [[112, 78, 40], [98, 68, 34], [126, 88, 46]], 3, 4),
  farmland: (t) => t.each((x, y) => t.set(x, y, [104, 72, 46], (x % 4 === 0 ? 0.66 : x % 4 === 2 ? 1.1 : 0.92) * (0.93 + t.r() * 0.14))),
  cobblestone: (t) => t.stones(11, [[132, 132, 134], [116, 116, 118], [146, 146, 147], [124, 124, 126]], [78, 78, 81]),
  ...Object.fromEntries(DYES.map((d) => [`wool_${d}`, (t: Tile) => wool(t, hex(MATERIAL_COLORS[MATERIALS.indexOf(d)]!))])),
  birch_side: (t) => {
    t.speckle([[222, 220, 212], [212, 210, 201], [230, 229, 223], [200, 198, 188]], 1.3);
    for (let k = 0; k < 8; k++) {
      const x = Math.floor(t.r() * TEX);
      const y = (k * 2 + Math.floor(t.r() * 2)) % TEX;
      for (let i = 0; i < 2 + t.r() * 4; i++) t.set(x + i, y, [58, 54, 50], 0.9 + t.r() * 0.3);
    }
  },
  birch_end: (t) => rings(t, [[222, 220, 212], [206, 204, 194], [230, 229, 223]], BIRCH),
  birch_leaves: (t) => foliage(t, BIRCH_LEAF),
  birch_planks: (t) => planks(t, BIRCH),
  spruce_side: (t) => bark(t, SPRUCE_BARK),
  spruce_end: (t) => rings(t, SPRUCE_BARK, [140, 106, 66]),
  spruce_leaves: (t) => foliage(t, SPRUCE_LEAF),
  spruce_planks: (t) => planks(t, SPRUCE),
  stone_bricks: (t) =>
    t.each((x, y) => {
      const row = y >> 3;
      const across = (x + row * 8) % 16;
      if ((y & 7) === 7 || across === 15) return t.set(x, y, [84, 84, 87], 0.94 + t.r() * 0.1);
      const lit = (y & 7) === 0 || across === 0 ? 1.12 : (y & 7) === 6 || across === 14 ? 0.86 : 1;
      t.set(x, y, [126, 126, 128], lit * (0.95 + t.r() * 0.09));
    }),
  bookshelf: (t) => {
    planks(t, OAK);
    const spines: readonly Rgb[] = [[148, 52, 44], [54, 88, 140], [66, 112, 62], [170, 134, 60], [104, 64, 116], [70, 60, 56]];
    for (const top of [2, 9]) {
      let x = 1;
      while (x < 15) {
        const wide = 1 + Math.floor(t.r() * 2);
        const c = spines[Math.floor(t.r() * spines.length)]!;
        const low = t.r() < 0.3 ? 1 : 0;
        for (let i = 0; i < wide && x < 15; i++, x++) for (let y = 0; y < 5; y++) t.set(x, top + y, y < low ? [40, 30, 22] : c, y === low + 1 ? 1.35 : i === 0 ? 1.08 : 0.86);
      }
    }
  },
  workbench_top: (t) => {
    boxed(t, [168, 122, 74]);
    for (const k of [5, 10]) for (let i = 1; i < 15; i++) for (const [x, y] of [[k, i], [i, k]] as const) t.set(x, y, [104, 70, 40]);
  },
  workbench_side: (t) => {
    boxed(t, [150, 108, 64]);
    // a saw and a hammer hung on it
    for (let i = 0; i < 6; i++) for (let w = 0; w < 2; w++) t.set(3 + w, 4 + i, i < 2 ? [92, 60, 36] : [196, 198, 200], w === 0 ? 1 : 0.8);
    for (let i = 0; i < 7; i++) t.set(11, 5 + i, [92, 60, 36]);
    for (let i = 0; i < 4; i++) for (let w = 0; w < 2; w++) t.set(9 + i, 4 + w, [150, 152, 156], w === 0 ? 1.1 : 0.8);
  },
  furnace_top: (t) => masonry(t),
  furnace_side: (t) => {
    masonry(t);
    for (let y = 8; y < 14; y++) for (let x = 4; x < 12; x++) t.set(x, y, y > 11 && t.r() < 0.7 ? [232, 128, 40] : [34, 32, 34]);
    for (let x = 4; x < 12; x++) for (const y of [3, 5]) t.set(x, y, [52, 52, 55]);
  },
  chest_top: (t) => boxed(t, [170, 118, 52]),
  chest_side: (t) => {
    boxed(t, [170, 118, 52]);
    for (let x = 0; x < TEX; x++) t.set(x, 6, [72, 48, 26]);
    for (let y = 5; y < 9; y++) for (const x of [7, 8]) t.set(x, y, [206, 208, 210], y === 8 ? 0.7 : 1);
  },
  fence: (t) =>
    t.each((x, y) => {
      const post = x > 5 && x < 10;
      const rail = (y > 1 && y < 5) || (y > 7 && y < 11);
      if (post || rail) t.set(x, y, OAK, (post ? (x === 6 ? 1.05 : x === 9 ? 0.72 : 0.92) : y === 4 || y === 10 ? 0.66 : 0.9) * (0.95 + t.r() * 0.08));
    }),
  door_top: (t) => doorHalf(t, true),
  door_bottom: (t) => doorHalf(t, false),
  pane: (t) =>
    t.each((x, y) => {
      if (y === 0 || y === 15 || x === 7 || x === 8) t.set(x, y, [198, 222, 228], x === 8 || y === 15 ? 0.82 : 1);
      else if (x + y === 9 || x + y === 11 || x + y === 25) t.set(x, y, [232, 246, 250]);
    }),
  torch: (t) => {
    for (let y = 6; y < TEX; y++) for (const x of [7, 8]) t.set(x, y, y < 8 ? (y === 6 ? [255, 244, 180] : [252, 186, 70]) : [128, 94, 54], x === 8 && y > 7 ? 0.78 : 1);
    for (const [x, y] of [[7, 5], [6, 7], [9, 7]] as const) t.set(x, y, [250, 170, 60]);
  },
  // Figures: three layers a part (front, side and back, top and bottom), in FIGURE_PARTS' order.
  plain_front: (t) => t.each((x, y) => t.set(x, y, [255, 255, 255], 1, TINT)),
  plain_side: (t) => t.each((x, y) => t.set(x, y, [255, 255, 255], 1, TINT)),
  plain_top: (t) => t.each((x, y) => t.set(x, y, [255, 255, 255], 1, TINT)),
  head_front: (t) => head(t, "front"),
  head_side: (t) => head(t, "side"),
  head_top: (t) => head(t, "top"),
  body_front: (t) =>
    t.each((x, y) => {
      if (y < 2 && x > 5 && x < 10) t.set(x, y, SKIN, 0.9);
      else if (y > 13) t.set(x, y, x > 6 && x < 9 ? [206, 182, 96] : [52, 40, 32]);
      else shirt(t, x, y, y > 11 ? 0.88 : 1);
    }),
  body_side: (t) => t.each((x, y) => (y > 13 ? t.set(x, y, [52, 40, 32]) : shirt(t, x, y, 0.96))),
  body_top: (t) => t.each((x, y) => shirt(t, x, y, 1)),
  arm_front: (t) => t.each((x, y) => (y > 8 ? t.set(x, y, SKIN, 0.94 + t.r() * 0.08) : shirt(t, x, y, y > 6 ? 0.82 : 1))),
  arm_side: (t) => t.each((x, y) => (y > 8 ? t.set(x, y, SKIN, 0.92 + t.r() * 0.08) : shirt(t, x, y, y > 6 ? 0.8 : 0.96))),
  arm_top: (t) => t.each((x, y) => shirt(t, x, y, 1)),
  leg_front: (t) => t.each((x, y) => (y > 12 ? t.set(x, y, [70, 62, 58], 0.94 + t.r() * 0.12) : t.set(x, y, CLOTH, 0.94 + t.r() * 0.14))),
  leg_side: (t) => t.each((x, y) => (y > 12 ? t.set(x, y, [64, 56, 52], 0.94 + t.r() * 0.12) : t.set(x, y, CLOTH, 0.88 + t.r() * 0.14))),
  leg_top: (t) => t.each((x, y) => t.set(x, y, CLOTH)),
};

export const LAYERS: readonly string[] = Object.keys(DRAW);

/** The layer named `name`; a name nobody draws is a mistake in this file. */
export function layer(name: string): number {
  const i = LAYERS.indexOf(name);
  if (i < 0) throw new Error(`no texture ${name}`);
  return i;
}

/** How bright a layer is by itself (0 to 1): lava and lamps light their own faces. */
const GLOWS: Readonly<Record<string, number>> = { lava: 0.85, glow: 0.8 };
/** Layers with holes: drawn or not pixel by pixel. */
export const HOLED_LAYERS = ["leaves", "birch_leaves", "spruce_leaves", "tall_grass", "flower_red", "flower_yellow", "flower_blue", "crop", "glass", "fence", "door_top", "door_bottom", "pane", "torch"] as const;
const HOLED = new Set<string>(HOLED_LAYERS);

/** The parts of a figure, in the order of their layers: each has a front, a side and a top. */
export const FIGURE_PARTS = ["plain", "head", "body", "arm", "leg"] as const;
export const FIGURE_LAYER = layer("plain_front");

/**
 * How a block is drawn. `cube` hides what is behind it; `log` is a cube that may be left out
 * near the camera, so what it stands on is drawn too; `leaves` and `glass` have holes; `cross` is
 * two crossed cut-outs standing on the block below; `panel` is one thin sheet upright through the
 * middle of its block, along the blocks it joins; `water` is a surface that shows its bed.
 */
export type Shape = "cube" | "log" | "leaves" | "glass" | "cross" | "panel" | "water";

export interface FaceLayers {
  shape: Shape;
  top: string;
  side: string;
  bottom: string;
  /** Layers a `cross` picks from by its place. */
  kinds?: readonly string[];
}

const all = (name: string, shape: Shape = "cube"): FaceLayers => ({ shape, top: name, side: name, bottom: name });
const cross = (...kinds: string[]): FaceLayers => ({ ...all(kinds[0]!, "cross"), kinds });
const wools = Object.fromEntries(DYES.map((d) => [d, all(`wool_${d}`)])) as Record<Material, FaceLayers>;

/** Every block's faces: one added to `BLOCKS` without them does not type-check. A panel's `top` is for the upper of two, its `side` for the rest. */
export const BLOCK_FACES: Record<Block, FaceLayers> = {
  ...wools,
  unknown: all("unknown"),
  water: all("water", "water"),
  grass: { shape: "cube", top: "grass_top", side: "grass_side", bottom: "dirt" },
  dirt: all("dirt"),
  sand: all("sand"),
  stone: all("stone"),
  gravel: all("gravel"),
  snow: { shape: "cube", top: "snow", side: "snow_side", bottom: "dirt" },
  ice: all("ice"),
  wood: { shape: "log", top: "log_end", side: "log_side", bottom: "log_end" },
  leaves: all("leaves", "leaves"),
  lava: all("lava"),
  clay: all("clay"),
  plant: cross("tall_grass"),
  planks: all("planks"),
  brick: all("brick"),
  glass: all("glass", "glass"),
  path: { shape: "cube", top: "path_top", side: "path_side", bottom: "dirt" },
  mud: all("mud"),
  deepslate: all("deepslate"),
  netherrack: all("netherrack"),
  red_sand: all("red_sand"),
  flower: cross("flower_red", "flower_yellow", "flower_blue"),
  crop: cross("crop"),
  metal: all("metal"),
  glow: all("glow"),
  obsidian: all("obsidian"),
  terracotta: all("terracotta"),
  moss: all("moss"),
  // the tile's name for podzol and mycelium: ground, not a plant (palette.rs)
  mushroom: { shape: "cube", top: "podzol_top", side: "podzol_side", bottom: "dirt" },
  farmland: { shape: "cube", top: "farmland", side: "dirt", bottom: "dirt" },
  cobblestone: all("cobblestone"),
  birch_log: { shape: "log", top: "birch_end", side: "birch_side", bottom: "birch_end" },
  spruce_log: { shape: "log", top: "spruce_end", side: "spruce_side", bottom: "spruce_end" },
  birch_leaves: all("birch_leaves", "leaves"),
  spruce_leaves: all("spruce_leaves", "leaves"),
  birch_planks: all("birch_planks"),
  spruce_planks: all("spruce_planks"),
  stone_bricks: all("stone_bricks"),
  bookshelf: { shape: "cube", top: "planks", side: "bookshelf", bottom: "planks" },
  workbench: { shape: "cube", top: "workbench_top", side: "workbench_side", bottom: "planks" },
  furnace: { shape: "cube", top: "furnace_top", side: "furnace_side", bottom: "furnace_top" },
  chest: { shape: "cube", top: "chest_top", side: "chest_side", bottom: "chest_top" },
  fence: all("fence", "panel"),
  door: { shape: "panel", top: "door_top", side: "door_bottom", bottom: "door_bottom" },
  pane: all("pane", "panel"),
  torch: cross("torch"),
};

const toLinear = Array.from({ length: 256 }, (_, v) => (v / 255) ** 2.2);
const toByte = (v: number) => Math.round(Math.min(1, Math.max(0, v)) ** (1 / 2.2) * 255);

/** Give a hole with no colour of its own the mean of the pixels that are there: a blend across its edge takes from both. */
function underHoles(px: Uint8Array): void {
  const sum = [0, 0, 0];
  let k = 0;
  for (let o = 0; o < px.length; o += 4) {
    if (px[o + 3] === 0) continue;
    for (let c = 0; c < 3; c++) sum[c]! += px[o + c]!;
    k++;
  }
  for (let o = 0; o < px.length; o += 4) if (px[o + 3] === 0 && px[o]! + px[o + 1]! + px[o + 2]! === 0) for (let c = 0; c < 3; c++) px[o + c] = Math.round(sum[c]! / k);
}

/**
 * The texture array's contents: for each size (16 down to 1 pixel) every layer's RGBA, one layer
 * after another. Alpha is a hole at 0 in a layer with holes; in the others 255 less how much the
 * pixel lights itself (blocks), or 0 where the figure's own colour shows (figures). A smaller copy
 * averages light, not bytes, takes a holed layer's colour from the pixels that are there, and
 * keeps as much of it as the size above shows, so a far tree is not thinner than a near one.
 */
export function textureLevels(): Uint8Array[] {
  const levels: Uint8Array[] = [];
  const first = new Uint8Array(LAYERS.length * TEX * TEX * 4);
  LAYERS.forEach((name, i) => {
    const t = new Tile(name);
    DRAW[name]!(t);
    const glow = GLOWS[name];
    if (glow !== undefined) for (let o = 3; o < t.px.length; o += 4) t.px[o] = Math.round(255 * (1 - glow));
    if (HOLED.has(name)) underHoles(t.px);
    first.set(t.px, i * t.px.length);
  });
  levels.push(first);
  for (let size = TEX >> 1; size >= 1; size >>= 1) {
    const from = levels.at(-1)!;
    const big = size * 2;
    const out = new Uint8Array(LAYERS.length * size * size * 4);
    LAYERS.forEach((name, i) => {
      const holed = HOLED.has(name);
      for (let y = 0; y < size; y++) {
        for (let x = 0; x < size; x++) {
          const sum = [0, 0, 0];
          let weight = 0;
          let alpha = 0;
          for (const [dx, dy] of [[0, 0], [1, 0], [0, 1], [1, 1]] as const) {
            const o = (i * big * big + (y * 2 + dy) * big + x * 2 + dx) * 4;
            const a = from[o + 3]!;
            // a hole gives a trace of its colour, so a square of four holes still has one
            const k = holed ? a + 1 : 256;
            for (let c = 0; c < 3; c++) sum[c]! += toLinear[from[o + c]!]! * k;
            weight += k;
            alpha += a / 4;
          }
          const o = (i * size * size + y * size + x) * 4;
          for (let c = 0; c < 3; c++) out[o + c] = toByte(sum[c]! / weight);
          out[o + 3] = Math.round(Math.min(255, holed ? alpha * 1.35 : alpha));
        }
      }
    });
    levels.push(out);
  }
  return levels;
}
