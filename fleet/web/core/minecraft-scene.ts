// A tile's columns as a world of blocks, meshed into faces (minecraft-mesh.ts). The view socket
// carries one top block a column, and the ground under what grows or floats; the rest is filled in
// here from how such worlds are made: soil over stone, a tree's crown a few blocks thick round
// its trunk, a lake's bed, a built block standing on the ground beside it. A tile that sends each
// column's blocks (minecraft-blocks.ts) leaves nothing to fill in but what is under them. Pure.
//
// Scene coordinates: x and z are a column's place in the grid, y is the height byte of the view
// socket (`y + 64`), so a column whose byte is h has its top face at y = h.

import { changedSections, COLUMN_DIFF, COLUMN_RECENT, isCube, isFirm, isLeaves, isLog, isWater, levelsFor, makeVolume, meshSection, SECTION, topsOf, type McSection, type Tops, type Volume, updateTops } from "./minecraft-mesh.ts";
import type { Runs } from "./minecraft-blocks.ts";
import { BLOCKS, MATERIALS, type McWorld } from "./minecraft.ts";

const idx = (name: (typeof MATERIALS)[number]) => MATERIALS.indexOf(name);
const WATER = idx("water");
const GRASS = idx("grass");
const DIRT = idx("dirt");
const SAND = idx("sand");
const RED_SAND = idx("red_sand");
const STONE = idx("stone");
const GRAVEL = idx("gravel");
const CLAY = idx("clay");
const LEAVES = idx("leaves");
const WOOD = idx("wood");
/** The first of the 16 dye colours: what the bots build with. */
const FIRST_DYE = idx("white");

/** What a column's top block says about the blocks under it. */
const LAND = 0;
const WET = 1;
const LEAFY = 2;
/** Stands on the ground without filling its block. */
const SMALL = 3;
/** Placed by someone, or a trunk: it stands on ground the column does not name. */
const BUILT = 4;
const CLASS = new Uint8Array(MATERIALS.length);
CLASS[WATER] = WET;
CLASS[LEAVES] = LEAFY;
for (const m of ["plant", "flower", "crop"] as const) CLASS[idx(m)] = SMALL;
for (const m of ["wood", "planks", "brick", "glass", "metal", "glow"] as const) CLASS[idx(m)] = BUILT;
for (let m = FIRST_DYE; m < MATERIALS.length; m++) CLASS[m] = BUILT;

/** Squares of `step` blocks drawn one for one each way from the driven bot's own: 4 blocks or more, past what it reaches looking down at DRIVE_PITCH. */
export const NEAR_SQUARES = 2;
/** How far the world's edge reaches below its lowest column. */
const FLOOR_DEPTH = 10;
/** A lake with no ground in the data deepens this far from its shore; with ground, to its true depth, down to MAX_DEPTH. */
const GUESSED_DEPTH = 4;
const MAX_DEPTH = 12;
/** A crown's lowest leaves are this far under its top one: four layers, as a common tree has. */
const CROWN = 4;

function hash2(x: number, z: number): number {
  let h = Math.imul(x, 374761393) + Math.imul(z, 668265263);
  h = Math.imul(h ^ (h >>> 13), 1274126177);
  return ((h ^ (h >>> 16)) >>> 0) / 4294967296;
}

export interface McScene {
  w: number;
  h: number;
  /** Per column, its highest block, leaves and all. */
  top: Uint8Array;
  /** Per column, where a figure stands: the ground, a build's top, or a lake's surface. */
  ground: Uint8Array;
  /** Per column, the land or the lake's surface under what was put up on it; `ground` where the tile does not say what is under a build. */
  land: Uint8Array;
  /** Blocks a drawn column spans each way: 1, or more on a device that draws slowly. */
  step: number;
  /** The world's faces, cut into squares; a rebuild hands back the squares that did not change. */
  sections: readonly McSection[];
  /** Faces in all sections. */
  faces: number;
  floor: number;
  /** Up to six columns the bots built on, the most built-up neighbourhoods first. */
  sites: number[];
  /** Columns that differ from `diffFrom`. */
  diff: number;
}

export interface SceneOpts {
  /** `map.ground`: two bytes a column, the highest block that is not leaves, a plant or water. Without it the ground under those is guessed. */
  ground?: Uint8Array | null;
  /** The cells of the world this one was forked from: columns that differ are flagged. */
  diffFrom?: Uint8Array | null;
  /** Columns that changed a moment ago. */
  recent?: ReadonlySet<number> | null;
  /** Draw one column for every `step` x `step` blocks (1, 2 or 4): a quarter or a sixteenth of the work. */
  step?: number;
  /** The square of `step` blocks the viewer's bot stands in: the ones round it (NEAR_SQUARES) are drawn block for block. */
  near?: { x: number; z: number } | null;
}

/** What stands in each column, from the ground up: the soil, then up to four runs over it. */
interface Columns {
  /** The natural ground: its material, and the height byte of its top. */
  soilM: Uint8Array;
  soilH: Uint8Array;
  /** Water over the soil up to this byte (0: none). */
  wet: Uint8Array;
  /** A build or a trunk over the soil: its material, and its top (0: none). */
  builtM: Uint8Array;
  builtH: Uint8Array;
  /** Leaves above `leafB` up to `leafH` (0: none). */
  leafB: Uint8Array;
  leafH: Uint8Array;
  /** A plant on top of the soil: material plus one (0: none). */
  small: Uint8Array;
}

/**
 * Fill in what one top block a column leaves out. Ground under leaves and builds comes from the
 * tile's `ground` where it says so, else from the columns beside them, spreading inward. A trunk
 * stands where the tile's ground is wood under leaves; without `ground`, under the middle of each
 * crown's top.
 */
function columnsOf(top: Uint8Array, high: Uint8Array, g: { m: Uint8Array; h: Uint8Array } | null, w: number, h: number): Columns {
  const n = w * h;
  const soilM = new Uint8Array(n);
  const soilH = new Uint8Array(n);
  const wet = new Uint8Array(n);
  const builtM = new Uint8Array(n);
  const builtH = new Uint8Array(n);
  const leafB = new Uint8Array(n);
  const leafH = new Uint8Array(n);
  const small = new Uint8Array(n);
  const known = new Uint8Array(n);
  let left = 0;
  const land = (i: number, m: number, y: number) => {
    // ground the tile names can itself be a build or a trunk: the soil under it is not said
    if (CLASS[m] === BUILT) {
      builtM[i] = m;
      builtH[i] = y;
      left++;
    } else {
      soilM[i] = CLASS[m] === LAND ? m : GRASS;
      soilH[i] = y;
      known[i] = 1;
    }
  };
  for (let i = 0; i < n; i++) {
    const m = top[i]!;
    const y = high[i]!;
    switch (CLASS[m]) {
      case WET:
        // byte 0 is the bottom of the world: there is still water in the lake
        wet[i] = Math.max(1, y);
        if (g !== null) {
          soilM[i] = CLASS[g.m[i]!] === LAND && g.m[i] !== 0 ? g.m[i]! : SAND;
          soilH[i] = Math.max(0, Math.max(y - MAX_DEPTH, Math.min(y - 1, g.h[i]!)));
        } else soilM[i] = SAND;
        known[i] = 1;
        break;
      case LEAFY:
        leafH[i] = y;
        if (g !== null) land(i, g.m[i]!, Math.min(y, g.h[i]!));
        else left++;
        break;
      case SMALL:
        small[i] = m + 1;
        if (g !== null) land(i, g.m[i]!, Math.min(y, g.h[i]!));
        else {
          soilM[i] = GRASS;
          soilH[i] = Math.max(0, y - 1);
          known[i] = 1;
        }
        break;
      default:
        land(i, m, y);
    }
  }
  // A lake's bed where the tile does not say it: it deepens from the shore.
  if (g === null) {
    const depth = new Uint8Array(n);
    for (let i = 0; i < n; i++) depth[i] = wet[i] ? GUESSED_DEPTH : 0;
    for (let pass = 1; pass < GUESSED_DEPTH; pass++) {
      for (let i = 0; i < n; i++) {
        if (!depth[i]) continue;
        const x = i % w;
        let d = GUESSED_DEPTH;
        if (x > 0) d = Math.min(d, depth[i - 1]!);
        if (x < w - 1) d = Math.min(d, depth[i + 1]!);
        if (i >= w) d = Math.min(d, depth[i - w]!);
        if (i < n - w) d = Math.min(d, depth[i + w]!);
        depth[i] = Math.min(depth[i]!, d + 1);
      }
    }
    for (let i = 0; i < n; i++) if (wet[i]) soilH[i] = Math.max(0, wet[i]! - depth[i]!);
  }
  // Soil nobody named, a ring at a time inward from the columns that have it.
  if (left > 0) spread(soilM, soilH, wet, known, (i) => (leafH[i] || 255) - 1, (i) => (builtH[i] || 255) - 1, w, h);
  for (let i = 0; i < n; i++) {
    if (known[i]) continue;
    soilH[i] = Math.max(0, high[i]! - 4);
    soilM[i] = GRASS;
  }
  // Crowns: each column's leaves reach down to the level the tree's lowest leaves are at.
  const peak = new Uint8Array(n);
  for (let i = 0; i < n; i++) {
    if (!leafH[i]) continue;
    const x = i % w;
    const z = (i - x) / w;
    let p = 0;
    for (let zz = Math.max(0, z - 2); zz <= Math.min(h - 1, z + 2); zz++) for (let xx = Math.max(0, x - 2); xx <= Math.min(w - 1, x + 2); xx++) p = Math.max(p, leafH[zz * w + xx]!);
    peak[i] = p;
  }
  for (let i = 0; i < n; i++) {
    const y = leafH[i]!;
    if (!y) continue;
    const x = i % w;
    const z = (i - x) / w;
    const soil = Math.max(soilH[i]!, wet[i]!);
    if (y - soil <= 2) {
      // a bush: leaves down to the ground
      leafB[i] = Math.min(soil, y - 1);
      continue;
    }
    let base = Math.max(peak[i]! - CROWN, soil + 2);
    // no gap between these leaves and lower ones beside them
    for (const j of [x > 0 ? i - 1 : -1, x < w - 1 ? i + 1 : -1, i - w, i + w]) if (j >= 0 && j < n && leafH[j] && leafH[j]! >= y - CROWN) base = Math.min(base, Math.max(leafH[j]! - 1, soil + 2));
    leafB[i] = Math.min(base, y - 1);
    if (g !== null || builtH[i]) continue;
    // the middle of a crown's top: more of its neighbours are as high than any other's near it
    if (peak[i] !== y) continue;
    const level = (j: number) => {
      const jx = j % w;
      let k = 0;
      for (const [q, ok] of [[j - 1, jx > 0], [j + 1, jx < w - 1], [j - w, j >= w], [j + w, j < n - w]] as const) if (ok && leafH[q] === y) k++;
      return k;
    };
    const mine = level(i);
    let trunk = true;
    for (let zz = Math.max(0, z - 2); zz <= Math.min(h - 1, z + 2) && trunk; zz++) {
      for (let xx = Math.max(0, x - 2); xx <= Math.min(w - 1, x + 2); xx++) {
        const j = zz * w + xx;
        if (j === i || leafH[j] !== y) continue;
        const theirs = level(j);
        if (theirs > mine || (theirs === mine && j < i)) {
          trunk = false;
          break;
        }
      }
    }
    if (trunk) {
      builtM[i] = WOOD;
      builtH[i] = Math.max(leafB[i]!, y - 1);
    }
  }
  return { soilM, soilH, wet, builtM, builtH, leafB, leafH, small };
}

/** Blocks that are put up and not found, by code: what stands on the land and is none of it. */
const PUT_UP = new Uint8Array(256);
for (const [i, name] of BLOCKS.entries()) {
  const made = ["brick", "metal", "glow", "glass", "cobblestone", "bookshelf", "workbench", "furnace", "chest"].includes(name) || name.endsWith("planks") || name.endsWith("bricks");
  if (made || (i >= FIRST_DYE && i < MATERIALS.length)) PUT_UP[i + 1] = 1;
}
/** Soil, by code: stone over it was put there. */
const SOIL = new Uint8Array(256);
for (const name of ["grass", "dirt", "path", "farmland", "sand", "gravel", "moss", "mushroom", "mud"] as const) SOIL[idx(name) + 1] = 1;

/** What a column's runs say of it, as height bytes; `land` is -1 where a build goes on below the last run. */
interface Read {
  ground: number;
  land: number;
  /** The highest full block: a lake's bed, a roof. */
  firm: number;
}

/** Read one column's runs, whose top block is at byte `h`. */
function readRuns(runs: Runs, h: number): Read {
  let y = h;
  let ground = -1;
  let land = -1;
  let firm = -1;
  let leaves = false;
  let built = false;
  let above = 0;
  for (let i = 0; i < runs.length; i += 2) {
    const c = runs[i]!;
    const log = isLog(c);
    if (isLeaves(c)) leaves = true;
    const cube = isFirm(c) || (log && !leaves);
    if (cube && firm < 0) firm = y;
    if (cube || isWater(c)) {
      if (ground < 0) ground = y;
      // the land is the first run with nothing put up under it
      if (PUT_UP[c] || log) {
        built = true;
        land = -1;
      } else {
        if (SOIL[c] && above === STONE + 1) {
          built = true;
          land = y;
        } else if (land < 0) land = y;
      }
    }
    above = c;
    y -= runs[i + 1]!;
  }
  if (ground < 0) ground = Math.max(0, y);
  return { ground, land: built ? land : ground, firm: firm < 0 ? ground : firm };
}

/** Give each column marked -1 the value of one beside it that has one, a ring further in each time. */
function fillIn(v: Int16Array, w: number): void {
  let left: number[] = [];
  v.forEach((x, i) => {
    if (x < 0) left.push(i);
  });
  while (left.length > 0) {
    const found: [number, number][] = [];
    const rest: number[] = [];
    for (const i of left) {
      const x = i % w;
      const got = Math.max(x > 0 ? v[i - 1]! : -1, x < w - 1 ? v[i + 1]! : -1, v[i - w] ?? -1, v[i + w] ?? -1);
      if (got < 0) rest.push(i);
      else found.push([i, got]);
    }
    if (found.length === 0) break;
    for (const [i, y] of found) v[i] = y;
    left = rest;
  }
}

/** Give each column without soil the mean height of its neighbours that have it, and their material: a ring further in each time. */
function spread(soilM: Uint8Array, soilH: Uint8Array, wet: Uint8Array, known: Uint8Array, capA: (i: number) => number, capB: (i: number) => number, w: number, h: number): void {
  const n = w * h;
  let front: number[] = [];
  const beside = (i: number): number[] => {
    const x = i % w;
    const out: number[] = [];
    if (x > 0) out.push(i - 1);
    if (x < w - 1) out.push(i + 1);
    if (i >= w) out.push(i - w);
    if (i < n - w) out.push(i + w);
    return out;
  };
  for (let i = 0; i < n; i++) if (!known[i] && beside(i).some((j) => known[j])) front.push(i);
  // a tower's own neighbours can be towers: every column is reached that touches one with soil
  while (front.length > 0) {
    const add: [number, number, number][] = [];
    for (const i of front) {
      let sum = 0;
      let k = 0;
      let m = GRASS;
      for (const j of beside(i)) {
        if (!known[j]) continue;
        sum += wet[j] ? wet[j]! + 1 : soilH[j]!;
        k++;
        if (!wet[j]) m = soilM[j]!;
      }
      add.push([i, Math.max(0, Math.min(Math.round(sum / k), capA(i), capB(i))), m]);
    }
    for (const [i, y, m] of add) {
      soilH[i] = y;
      soilM[i] = m;
      known[i] = 1;
    }
    const next = new Set<number>();
    for (const [i] of add) for (const j of beside(i)) if (!known[j]) next.add(j);
    front = [...next];
  }
}

/** The block `down` blocks under a soil's top: a skin of soil, then stone. */
function under(m: number, down: number, deep: number): number {
  if (down === 0) return m;
  if (m === SAND || m === RED_SAND || m === GRAVEL || m === CLAY || m === DIRT) return down < deep ? m : STONE;
  if (m === STONE || CLASS[m] !== LAND) return m;
  const soft = MATERIALS[m]!;
  if (soft === "grass" || soft === "path" || soft === "farmland" || soft === "mushroom" || soft === "moss" || soft === "snow" || soft === "mud") return down < deep ? DIRT : STONE;
  return m;
}

/**
 * Builds a tile's scenes. It keeps the last volume, so a world in which a few columns changed is
 * meshed again only round them.
 */
export class McMesher {
  private volume: Volume | null = null;
  private spare: Volume | null = null;
  private tops: Tops | null = null;
  /** What each column of `volume` was filled from, when its tile sends blocks: its runs (null: left empty), its top byte and its place in the world. */
  private from: { runs: (Runs | null)[]; high: Uint8Array; pick: Int32Array } | null = null;
  /** What the runs of each column said at the last build: read again only where they are others. */
  private read: { runs: (Runs | null)[]; high: Uint8Array; ground: Uint8Array; land: Int16Array; firm: Uint8Array } | null = null;
  private last: { step: number; w: number; h: number; sections: McSection[] } | null = null;
  /** Sections meshed by the last build. */
  meshed = 0;

  build(world: McWorld, remap: Uint8Array | null, opts: SceneOpts = {}): McScene {
    const { w, h } = world.region;
    const n = w * h;
    const cells = world.cells;
    const matOf = (raw: number) => (remap ? remap[raw]! : raw < MATERIALS.length ? raw : 0);
    const split = (c: Uint8Array) => {
      const m = new Uint8Array(n);
      const y = new Uint8Array(n);
      for (let i = 0; i < n; i++) {
        m[i] = matOf(c[i * 2]!);
        y[i] = c[i * 2 + 1]!;
      }
      return { m, h: y };
    };
    const { m: top, h: high } = split(cells);
    const runs = world.blocks?.runs.length === n ? world.blocks.runs : null;
    const g = runs === null && opts.ground && opts.ground.length === n * 2 ? split(opts.ground) : null;
    const cols = runs === null ? columnsOf(top, high, g, w, h) : null;

    const src = opts.diffFrom && opts.diffFrom.length === cells.length ? opts.diffFrom : null;
    let diff = 0;
    const builds: number[] = [];
    const flags = new Uint8Array(n);
    const ground = new Uint8Array(n);
    let land = ground;
    const lands = new Int16Array(runs === null ? 0 : n);
    if (runs === null) this.read = null;
    else if (this.read?.runs.length !== n) this.read = { runs: new Array<Runs | null>(n).fill(null), high: new Uint8Array(n), ground: new Uint8Array(n), land: new Int16Array(n), firm: new Uint8Array(n) };
    const known = this.read;
    let lowest = 255;
    let highest = 0;
    for (let i = 0; i < n; i++) {
      if (src !== null && (src[i * 2] !== cells[i * 2] || src[i * 2 + 1] !== cells[i * 2 + 1])) {
        flags[i] = COLUMN_DIFF;
        diff++;
      }
      if (high[i]! > highest) highest = high[i]!;
      let bed: number;
      if (cols === null) {
        if (known!.runs[i] !== runs![i] || known!.high[i] !== high[i]) {
          const read = readRuns(runs![i]!, high[i]!);
          known!.runs[i] = runs![i]!;
          known!.high[i] = high[i]!;
          known!.ground[i] = read.ground;
          known!.land[i] = read.land;
          known!.firm[i] = read.firm;
        }
        ground[i] = known!.ground[i]!;
        lands[i] = known!.land[i]!;
        bed = known!.firm[i]!;
        if (lands[i]! >= 0 && ground[i]! > lands[i]! + 1) builds.push(i);
      } else {
        // a trunk is not ground: nobody stands in it, and the camera leaves it out of its way
        ground[i] = cols.wet[i]! || (CLASS[top[i]!] === BUILT || (cols.builtH[i] && cols.builtM[i] !== WOOD) ? cols.builtH[i]! : cols.soilH[i]!);
        bed = cols.soilH[i]!;
        if (top[i]! >= FIRST_DYE) builds.push(i);
      }
      if (bed < lowest && !(top[i] === 0 && high[i] === 0)) lowest = bed;
    }
    if (cols === null) {
      fillIn(lands, w);
      land = Uint8Array.from(lands, (y, i) => (y < 0 ? ground[i]! : Math.min(y, ground[i]!)));
    }
    for (const i of opts.recent ?? []) if (i >= 0 && i < n) flags[i]! |= COLUMN_RECENT;
    // the lowest block drawn stands one over the floor, and byte 0 is a block
    const floor = Math.max(-1, (lowest === 255 ? 0 : lowest) - FLOOR_DEPTH);

    const step = opts.step === 2 || opts.step === 4 ? opts.step : 1;
    const near = step > 1 ? (opts.near ?? null) : null;
    const dw = Math.ceil(w / step);
    const dh = Math.ceil(h / step);
    const isNear = (dx: number, dz: number) => near !== null && Math.abs(dx - near.x) <= NEAR_SQUARES && Math.abs(dz - near.z) <= NEAR_SQUARES;
    const levels = levelsFor(floor, highest);
    const side = SECTION / step;
    const nx = Math.ceil(dw / side);
    const nz = Math.ceil(dh / side);
    const cur = this.last;
    const same = cur !== null && this.volume !== null && cur.step === step && cur.w === w && cur.h === h;
    // With real blocks a column is its runs: the last volume is changed where they are others. A
    // guessed column leans on those round it, so that volume is filled anew and compared.
    const kept = runs !== null && same && this.from !== null && this.volume!.floor === floor && this.volume!.high === levels ? this.from : null;
    const v = kept !== null ? this.volume! : makeVolume(dw, dh, floor, levels, this.spare);
    const columns = (dw + 2) * (dh + 2);
    const from = kept ?? (runs === null ? null : { runs: new Array<Runs | null>(columns).fill(null), high: new Uint8Array(columns), pick: new Int32Array(columns) });
    const changed = kept === null ? null : new Uint8Array(nx * nz);
    const stand = (vol: Volume, c: number, i: number) => {
      const unknown = top[i] === 0 && high[i] === 0;
      vol.land[c] = land[i]!;
      if (unknown) return;
      if (cols === null) fillRuns(vol, c, runs![i]!, high[i]!, i % w, Math.floor(i / w));
      else fillColumn(vol, c, cols, i, i % w, Math.floor(i / w));
    };
    /** Column `i` of the world (-1: nothing) into column c of the volume, unless it is there already. */
    const put = (dx: number, dz: number, c: number, i: number, fl: number) => {
      const own = i < 0 || (top[i] === 0 && high[i] === 0) ? null : (runs?.[i] ?? null);
      if (from !== null) {
        const on = i < 0 ? 255 : land[i]!;
        const y = i < 0 ? 0 : high[i]!;
        if (kept !== null) {
          if (from.runs[c] === own && from.high[c] === y && from.pick[c] === i && v.flags[c] === fl && v.land[c] === on) return;
          v.blocks.fill(0, c * v.high, (c + 1) * v.high);
          v.land[c] = 255;
          // its light and its sides reach a block over
          for (const zz of [dz - 1, dz + 1]) for (const xx of [dx - 1, dx + 1]) changed![Math.min(nz - 1, Math.max(0, Math.floor(zz / side))) * nx + Math.min(nx - 1, Math.max(0, Math.floor(xx / side)))] = 1;
        }
        from.runs[c] = own;
        from.high[c] = y;
        from.pick[c] = i;
      }
      v.flags[c] = fl;
      if (i >= 0) stand(v, c, i);
    };
    for (let dz = 0; dz < dh; dz++) {
      for (let dx = 0; dx < dw; dx++) {
        const c = (dz + 1) * (dw + 2) + dx + 1;
        let pick = dz * step * w + dx * step;
        let fl = flags[pick]!;
        if (step > 1) {
          // a square stands as the column the bots built highest on, else as its first; what
          // changed or differs in any of its columns shows, so the outline agrees with the count
          let best = -1;
          for (let z = dz * step; z < Math.min(h, (dz + 1) * step); z++) {
            for (let x = dx * step; x < Math.min(w, (dx + 1) * step); x++) {
              const i = z * w + x;
              fl |= flags[i]!;
              if (top[i]! >= FIRST_DYE && high[i]! > best) {
                best = high[i]!;
                pick = i;
              }
            }
          }
          // the squares round the driven bot are drawn a block at a time, below
          if (isNear(dx, dz)) {
            put(dx, dz, c, -1, 0);
            continue;
          }
        }
        put(dx, dz, c, pick, fl);
      }
    }

    // Mesh what changed since the last build, and keep the rest.
    const dirty = changed ?? (same ? changedSections(this.volume!, v, side) : null);
    this.meshed = 0;
    const box = (sx: number, sz: number) => [sx * side, sz * side, Math.min(dw, (sx + 1) * side), Math.min(dh, (sz + 1) * side)] as const;
    // a column that changed is in a section to mesh; the tops of the rest are as they were
    let tops = this.tops;
    if (dirty === null || tops === null) this.tops = tops = topsOf(v);
    else for (let k = 0; k < dirty.length; k++) if (dirty[k]) updateTops(tops, v, ...box(k % nx, Math.floor(k / nx)));
    const sections: McSection[] = [];
    for (let sz = 0; sz < nz; sz++) {
      for (let sx = 0; sx < nx; sx++) {
        const k = sz * nx + sx;
        if (dirty !== null && dirty[k] === 0) {
          sections.push(cur!.sections[k]!);
          continue;
        }
        this.meshed++;
        sections.push(meshSection(v, tops, ...box(sx, sz), step, [0, 0], false, step === 1 ? 2 : step === 2 ? 1 : 0));
      }
    }
    if (near !== null) {
      const x0 = Math.max(0, (near.x - NEAR_SQUARES) * step);
      const z0 = Math.max(0, (near.z - NEAR_SQUARES) * step);
      const x1 = Math.min(w, (near.x + NEAR_SQUARES + 1) * step);
      const z1 = Math.min(h, (near.z + NEAR_SQUARES + 1) * step);
      if (x1 > x0 && z1 > z0) {
        const fine = makeVolume(x1 - x0, z1 - z0, floor, levels);
        for (let z = z0; z < z1; z++) {
          for (let x = x0; x < x1; x++) {
            const c = (z - z0 + 1) * (fine.w + 2) + x - x0 + 1;
            fine.flags[c] = flags[z * w + x]!;
            stand(fine, c, z * w + x);
          }
        }
        sections.push(meshSection(fine, topsOf(fine), 0, 0, fine.w, fine.h, 1, [x0, z0], true));
        this.meshed++;
      }
    }
    if (kept === null) this.spare = this.volume;
    this.volume = v;
    this.from = from;
    this.last = { step, w, h, sections: sections.slice(0, nx * nz) };
    return { w, h, top: high, ground, land, step, sections, faces: sections.reduce((k, s) => k + s.solid + s.cut + s.water, 0), floor, sites: sitesOf(builds, w), diff };
  }
}

/** Put column `i` of the world into column `c` of a volume, from the floor up. */
function fillColumn(v: Volume, c: number, cols: Columns, i: number, x: number, z: number): void {
  const b = v.blocks;
  const o = c * v.high - v.floor;
  const soil = cols.soilH[i]!;
  const m = cols.soilM[i]!;
  const deep = 3 + (hash2(x, z) < 0.5 ? 1 : 0);
  if (soil > v.floor) {
    const skin = Math.max(v.floor + 1, soil - 4);
    if (skin > v.floor + 1) b.fill(under(m, 5, deep) + 1, o + v.floor + 1, o + skin);
    for (let y = skin; y <= soil; y++) b[o + y] = under(m, soil - y, deep) + 1;
  }
  // soil with something solid standing on it is not grown over
  for (let y = Math.max(soil, v.floor) + 1; y <= cols.wet[i]!; y++) b[o + y] = WATER + 1;
  const from = Math.max(soil, cols.wet[i]!, v.floor);
  for (let y = from + 1; y <= cols.builtH[i]!; y++) b[o + y] = cols.builtM[i]! + 1;
  for (let y = Math.max(cols.leafB[i]!, from, cols.builtH[i]!) + 1; y <= cols.leafH[i]!; y++) b[o + y] = LEAVES + 1;
  if (cols.small[i] && !cols.leafH[i]) {
    const y = Math.max(from, cols.builtH[i]!) + 1;
    if (y < v.floor + v.high) b[o + y] = cols.small[i]!;
  }
  if (m === GRASS && soil > v.floor && isCube(b[o + soil + 1]!)) b[o + soil] = DIRT + 1;
}

/** Put a column's own blocks into column `c` of a volume, and under the last of them what is under such a block. */
function fillRuns(v: Volume, c: number, runs: Runs, h: number, x: number, z: number): void {
  const b = v.blocks;
  const o = c * v.high - v.floor;
  let y = h;
  /** The last block, and how many of it in a row. */
  let last = 0;
  let len = 0;
  for (let i = 0; i < runs.length && y > v.floor; i += 2) {
    last = runs[i]!;
    len = runs[i + 1]!;
    const to = Math.max(v.floor, y - len);
    if (last !== 0) b.fill(last, o + to + 1, o + y + 1);
    y -= len;
  }
  if (last === 0 || y <= v.floor) return;
  const m = last <= MATERIALS.length ? last - 1 : STONE;
  const deep = 4 + (hash2(x, z) < 0.5 ? 1 : 0);
  // a build that goes on below its last run stands on soil somewhere under it
  const base = CLASS[m] === LAND && m !== 0 ? m : DIRT;
  for (let k = len; y > v.floor; k++, y--) {
    const code = under(base, k, deep) + 1;
    if (code === STONE + 1 || base === STONE) {
      b.fill(code, o + v.floor + 1, o + y + 1);
      return;
    }
    b[o + y] = code;
  }
}

/** A world's scene built from nothing: for one picture, and for the tests. */
export function sceneOf(world: McWorld, remap: Uint8Array | null, opts: SceneOpts = {}): McScene {
  return new McMesher().build(world, remap, opts);
}

function sitesOf(builds: readonly number[], w: number): number[] {
  if (builds.length === 0) return [];
  const sample = builds.length > 400 ? builds.filter((_, k) => k % Math.ceil(builds.length / 400) === 0) : builds;
  const near = (i: number) => {
    let k = 0;
    for (const j of sample) if (Math.abs((j % w) - (i % w)) <= 5 && Math.abs(Math.floor(j / w) - Math.floor(i / w)) <= 5) k++;
    return k;
  };
  const ranked = sample.map((i) => [near(i), i] as const).sort((a, b) => b[0] - a[0] || a[1] - b[1]);
  const out: number[] = [];
  for (const [, i] of ranked) {
    if (out.every((j) => Math.abs((j % w) - (i % w)) > 8 || Math.abs(Math.floor(j / w) - Math.floor(i / w)) > 8)) out.push(i);
    if (out.length === 6) break;
  }
  return out;
}

/** How many columns of two worlds of one size differ (0 when the sizes do not match). */
export function countDiff(a: Uint8Array, b: Uint8Array): number {
  if (a.length !== b.length) return 0;
  let k = 0;
  for (let i = 0; i < a.length; i += 2) if (a[i] !== b[i] || a[i + 1] !== b[i + 1]) k++;
  return k;
}

/** The column under a point; outside the grid, the nearest one. */
const columnAt = (s: McScene, x: number, z: number): number => Math.max(0, Math.min(s.h - 1, Math.floor(z))) * s.w + Math.max(0, Math.min(s.w - 1, Math.floor(x)));

/** The ground (or lake surface, or roof) under a point. */
export function groundAt(s: McScene, x: number, z: number): number {
  return s.ground[columnAt(s, x, z)]!;
}

/** The highest block at a point, leaves and all. */
export function topAt(s: McScene, x: number, z: number): number {
  return s.top[columnAt(s, x, z)]!;
}

/** The land (or lake surface) under a point, whatever is built on it. */
export function landAt(s: McScene, x: number, z: number): number {
  return s.land[columnAt(s, x, z)]!;
}
