// Minecraft mode with a field: what a cell's picture shows of its server's world. Every server
// starts from one snapshot, so from above the worlds are one landscape, and what makes a server
// itself is what its bots built. The starting world is what most worlds agree on; a picture is
// cut to where its world departs from that, with what was built bright over a dimmed ground.
// The bots build in natural materials, so what was built is told by how a column departs from
// the start, not by what it is made of.
// Pure.

import { BOT_DYES, MATERIAL_COLORS, MATERIALS, shadeOf } from "./minecraft.ts";

/** Fewer worlds than this do not settle which of two is the starting one: until then a picture is the plain map. */
export const START_MIN_WORLDS = 3;
/** More worlds than this add nothing to the vote. */
export const START_MAX_WORLDS = 15;
/** The shorter side of a picture's window, in blocks: the first that holds nearly all of what was built, else the last, where most of it is. */
export const FOCUS_SIDES = [16, 24, 32] as const;
const NEARLY_ALL = 0.9;
/** How much of its light the ground keeps under what was built. */
const DIM = 0.5;

/** What a column is, set against the starting world. */
export const SAME = 0;
/** The column is lower than it started: something was dug. */
export const CHANGED = 1;
/** Something was put there: the column is higher, or another block lies at its height, or it is a dyed one. */
export const BUILT = 2;

const DYES = new Set(BOT_DYES.map((d) => MATERIALS.indexOf(d)));
const BRIGHT = MATERIAL_COLORS.map((hex) => {
  const v = Number.parseInt(hex.slice(1), 16);
  const rgb = [(v >> 16) & 255, (v >> 8) & 255, v & 255];
  const k = 255 / Math.max(1, ...rgb);
  // brought up to full light, and a little toward white, so a dark block reads on a small dark cell
  return rgb.map((c) => Math.round(c * k * 0.85 + 255 * 0.15));
});

/** The world most of `worlds` are column by column (their cells, all of one grid): bots build in other places in each, so what most agree on is what they started from. */
export function startingCells(worlds: readonly Uint8Array[]): Uint8Array | null {
  if (worlds.length < START_MIN_WORLDS) return null;
  const out = worlds[0]!.slice();
  for (let i = 0; i < out.length; i += 2) {
    // the majority vote of Boyer and Moore, a column's two bytes as one value
    let kept = 0;
    let lead = 0;
    for (const w of worlds) {
      const v = w[i]! | (w[i + 1]! << 8);
      if (lead === 0) kept = v;
      lead += v === kept ? 1 : -1;
    }
    out[i] = kept & 255;
    out[i + 1] = kept >> 8;
  }
  return out;
}

export interface Marks {
  /** SAME, CHANGED or BUILT per column. */
  of: Uint8Array;
  /** Columns that are not SAME. */
  count: number;
  built: number;
}

/** How `cells` depart from the `start` they came from. */
export function marksOf(cells: Uint8Array, start: Uint8Array, remap: Uint8Array | null): Marks {
  const of = new Uint8Array(cells.length / 2);
  let [count, built] = [0, 0];
  for (let k = 0; k < of.length; k++) {
    const raw = cells[2 * k]!;
    if (raw === start[2 * k] && cells[2 * k + 1] === start[2 * k + 1]) continue;
    count++;
    // higher than it was, or ground replaced at its own height (a path, a farm), or a bot's wool.
    // A column the start had not loaded (nothing, at no height) has nothing to be higher than.
    const known = start[2 * k] !== 0 || start[2 * k + 1] !== 0;
    const put = (known && cells[2 * k + 1]! >= start[2 * k + 1]!) || DYES.has(remap ? remap[raw]! : raw);
    if (put) built++;
    of[k] = put ? BUILT : CHANGED;
  }
  return { of, count, built };
}

/** A window onto a world, in columns. */
export interface Window {
  x: number;
  y: number;
  w: number;
  h: number;
}

/** The largest window of `aspect` (width over height) in the middle of a `w` x `h` world. */
export function wholeWindow(w: number, h: number, aspect: number): Window {
  const ww = Math.max(1, Math.min(w, Math.round(h * aspect)));
  const wh = Math.max(1, Math.min(h, Math.round(w / aspect)));
  return { x: (w - ww) >> 1, y: (h - wh) >> 1, w: ww, h: wh };
}

/**
 * The window, `aspect` wide for its height, onto what was built in a `w` x `h` world (or, where
 * the bots built nothing, onto what changed): small enough that a wall is a line and not a dot,
 * and about the middle of what it holds. The whole world while nothing changed.
 */
export function focusOf(m: Marks, w: number, h: number, aspect: number): Window {
  const whole = wholeWindow(w, h, aspect);
  if (m.count === 0) return whole;
  const least = m.built > 0 ? BUILT : CHANGED;
  const total = m.built > 0 ? m.built : m.count;
  // sums over every rectangle from the corner: a window's count is four reads
  const sum = new Uint32Array((w + 1) * (h + 1));
  for (let y = 0; y < h; y++) {
    let row = 0;
    for (let x = 0; x < w; x++) {
      if (m.of[y * w + x]! >= least) row++;
      sum[(y + 1) * (w + 1) + x + 1] = sum[y * (w + 1) + x + 1]! + row;
    }
  }
  let best: Window = whole;
  for (const side of FOCUS_SIDES) {
    const ww = Math.min(whole.w, Math.round(aspect >= 1 ? side * aspect : side));
    const wh = Math.min(whole.h, Math.round(aspect >= 1 ? side : side / aspect));
    let most = -1;
    for (let y = 0; y + wh <= h; y++) {
      for (let x = 0; x + ww <= w; x++) {
        const k = sum[(y + wh) * (w + 1) + x + ww]! - sum[y * (w + 1) + x + ww]! - sum[(y + wh) * (w + 1) + x]! + sum[y * (w + 1) + x]!;
        if (k > most) {
          most = k;
          best = { x, y, w: ww, h: wh };
        }
      }
    }
    if (most >= total * NEARLY_ALL) break;
  }
  // about the middle of what the window holds, inside the world
  let [x0, x1, y0, y1] = [w, 0, h, 0];
  for (let y = best.y; y < best.y + best.h; y++) {
    for (let x = best.x; x < best.x + best.w; x++) {
      if (m.of[y * w + x]! < least) continue;
      x0 = Math.min(x0, x);
      x1 = Math.max(x1, x);
      y0 = Math.min(y0, y);
      y1 = Math.max(y1, y);
    }
  }
  const middle = (lo: number, hi: number, len: number, all: number) => Math.max(0, Math.min(all - len, Math.round((lo + hi + 1 - len) / 2)));
  return { ...best, x: middle(x0, x1, best.w, w), y: middle(y0, y1, best.h, h) };
}

/** Over a world's pixels as `shadeWorld` made them: the ground dimmed, what was dug left as it is, and what was built in its material's colour at full light. Nothing changed: nothing is dimmed. */
export function accent(px: Uint8ClampedArray, m: Marks, cells: Uint8Array, remap: Uint8Array | null): void {
  if (m.count === 0) return;
  for (let k = 0; k < m.of.length; k++) {
    const o = k * 4;
    if (m.of[k] === SAME) {
      px[o] = px[o]! * DIM;
      px[o + 1] = px[o + 1]! * DIM;
      px[o + 2] = px[o + 2]! * DIM;
    } else if (m.of[k] === BUILT) {
      const raw = cells[2 * k]!;
      const rgb = BRIGHT[remap ? remap[raw]! : raw]!;
      const f = Math.max(0.8, Math.min(1, shadeOf(cells[2 * k + 1]!) + 0.15));
      px[o] = rgb[0]! * f;
      px[o + 1] = rgb[1]! * f;
      px[o + 2] = rgb[2]! * f;
    }
  }
}
