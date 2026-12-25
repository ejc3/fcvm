import { describe, expect, it } from "vitest";
import { MATERIALS, shadeWorld, type McWorld } from "../minecraft.ts";
import { accent, BUILT, CHANGED, focusOf, marksOf, SAME, startingCells, wholeWindow } from "../minecraft-picture.ts";

const SIDE = 128;
const M = Object.fromEntries(MATERIALS.map((m, i) => [m, i]));
/** The landscape every server starts from: grass, with a lake in it. */
const start = (): Uint8Array => {
  const cells = new Uint8Array(SIDE * SIDE * 2);
  for (let k = 0; k < SIDE * SIDE; k++) {
    const lake = k % SIDE < 30 && k < 40 * SIDE;
    cells[2 * k] = lake ? M["water"]! : M["grass"]!;
    cells[2 * k + 1] = lake ? 126 : 130;
  }
  return cells;
};
/** `cells` with a wall of `dye`, `len` long, its left end at (x, z). */
const wall = (cells: Uint8Array, dye: string, x: number, z: number, len: number): Uint8Array => {
  for (let i = 0; i < len; i++) {
    cells[2 * (z * SIDE + x + i)] = M[dye]!;
    cells[2 * (z * SIDE + x + i) + 1] = 132;
  }
  return cells;
};
const holds = (w: { x: number; y: number; w: number; h: number }, x: number, y: number) => x >= w.x && x < w.x + w.w && y >= w.y && y < w.y + w.h;

describe("the starting world", () => {
  it("is what most worlds agree on, column by column, though each has been built in", () => {
    const worlds = [wall(start(), "red", 40, 60, 6), wall(start(), "blue", 90, 20, 6), wall(start(), "red", 42, 60, 6), wall(start(), "lime", 10, 100, 5), start()];
    expect(startingCells(worlds)).toEqual(start());
  });

  it("is not known from two worlds: which of them was built in cannot be told", () => {
    expect(startingCells([start(), wall(start(), "red", 40, 60, 6)])).toBeNull();
    expect(startingCells([])).toBeNull();
  });
});

describe("what a server changed", () => {
  it("tells the bots' blocks from other changes, by the tile's own material table", () => {
    const cells = wall(start(), "red", 40, 60, 6);
    cells[2 * 8000 + 1] = 129; // dug
    const m = marksOf(cells, start(), null);
    expect([m.count, m.built]).toEqual([7, 6]);
    expect([m.of[60 * SIDE + 40], m.of[8000], m.of[0]]).toEqual([BUILT, CHANGED, SAME]);
    // a tile that numbers red as 200
    const remap = new Uint8Array(256).map((_, i) => (i === 200 ? M["red"]! : i));
    const renamed = cells.map((v, i) => (i % 2 === 0 && v === M["red"] ? 200 : v));
    expect(marksOf(renamed, start(), remap).built).toBe(6);
  });

  it("counts a build of natural blocks as built, by how it departs from the start and not by its dye", () => {
    // a cottage's roof, a farm and a path: no wool anywhere
    const cells = wall(wall(start(), "planks", 80, 90, 5), "cobblestone", 80, 91, 5);
    cells[2 * (50 * SIDE + 50)] = M["farmland"]!; // ground replaced, at its own height
    cells[2 * 8000 + 1] = 129; // dug
    const m = marksOf(cells, start(), null);
    expect([m.count, m.built]).toEqual([12, 11]);
    expect([m.of[90 * SIDE + 80], m.of[50 * SIDE + 50], m.of[8000]]).toEqual([BUILT, BUILT, CHANGED]);
  });

  it("does not count a column the starting world had not loaded as built, only a bot's dye there", () => {
    const from = start();
    from.fill(0, 0, 2 * 100);
    const cells = start();
    cells[2 * 3] = M["red"]!;
    const m = marksOf(cells, from, null);
    expect([m.count, m.built]).toEqual([100, 1]);
    expect([m.of[3], m.of[4]]).toEqual([BUILT, CHANGED]);
  });

  it("is what the picture is cut to, close and in its middle", () => {
    const m = marksOf(wall(start(), "red", 80, 90, 6), start(), null);
    const w = focusOf(m, SIDE, SIDE, 1);
    expect([w.w, w.h]).toEqual([16, 16]);
    for (const x of [80, 85]) expect(holds(w, x, 90)).toBe(true);
    expect(Math.abs(w.x + w.w / 2 - 83)).toBeLessThanOrEqual(1);
    expect(Math.abs(w.y + w.h / 2 - 90.5)).toBeLessThanOrEqual(1);
    // the window has the cell's shape
    const wide = focusOf(m, SIDE, SIDE, 1.5);
    expect([wide.w, wide.h]).toEqual([24, 16]);
    // against the map's edge it stays on the map
    const edge = focusOf(marksOf(wall(start(), "red", 122, 0, 6), start(), null), SIDE, SIDE, 1);
    expect([edge.x + edge.w, edge.y]).toEqual([SIDE, 0]);
  });

  it("is cut to a village of natural builds, not to a lone block of wool", () => {
    let cells = wall(start(), "red", 10, 10, 1);
    for (let z = 90; z < 95; z++) cells = wall(cells, "brick", 80, z, 5);
    const w = focusOf(marksOf(cells, start(), null), SIDE, SIDE, 1);
    expect(holds(w, 80, 90) && holds(w, 84, 94)).toBe(true);
  });

  it("shows where most was built when that is spread over the map, and never from so far off that a wall is a dot", () => {
    const cells = wall(start(), "red", 100, 100, 6);
    for (let k = 0; k < 6; k++) wall(cells, "blue", 40, 40 + 4 * k, 7);
    const w = focusOf(marksOf(cells, start(), null), SIDE, SIDE, 1);
    expect([w.w, w.h]).toEqual([32, 32]);
    expect(holds(w, 40, 40) && holds(w, 46, 60)).toBe(true);
    expect(holds(w, 100, 100)).toBe(false);
  });

  it("is not led off by a change no bot made", () => {
    const cells = wall(start(), "red", 80, 90, 3);
    for (let k = 0; k < 60; k++) cells[2 * (10 * SIDE + 60 + k) + 1] = 129;
    expect(holds(focusOf(marksOf(cells, start(), null), SIDE, SIDE, 1), 80, 90)).toBe(true);
  });

  it("is nothing yet: the whole starting world, undimmed", () => {
    const m = marksOf(start(), start(), null);
    expect(focusOf(m, SIDE, SIDE, 1)).toEqual({ x: 0, y: 0, w: SIDE, h: SIDE });
    expect(wholeWindow(SIDE, SIDE, 2)).toEqual({ x: 0, y: 32, w: 128, h: 64 });
    const world: McWorld = { region: { x0: 0, z0: 0, w: SIDE, h: SIDE }, cells: start(), seq: 1, ground: null };
    const px = shadeWorld(world, null);
    const before = px.slice();
    accent(px, m, world.cells, null);
    expect(px).toEqual(before);
  });

  it("is brighter than the ground it stands on", () => {
    for (const dye of ["red", "blue", "purple", "planks", "cobblestone", "brick", "wood", "stone", "gravel"]) {
      const cells = wall(start(), dye, 80, 90, 6);
      const world: McWorld = { region: { x0: 0, z0: 0, w: SIDE, h: SIDE }, cells, seq: 1, ground: null };
      const plain = shadeWorld(world, null);
      const px = plain.slice();
      accent(px, marksOf(cells, start(), null), cells, null);
      const light = (p: Uint8ClampedArray, k: number) => Math.max(p[4 * k]!, p[4 * k + 1]!, p[4 * k + 2]!);
      const [built, ground] = [90 * SIDE + 82, 95 * SIDE + 82];
      expect(light(px, built)).toBeGreaterThan(200);
      expect(light(px, ground)).toBeLessThan(light(plain, ground) * 0.6);
    }
  });
});
