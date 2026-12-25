import { describe, expect, it } from "vitest";
import { DIR, FACE_WORDS, unpackFace, type McFace } from "../minecraft-mesh.ts";
import type { Runs } from "../minecraft-blocks.ts";
import { countDiff, groundAt, landAt, McMesher, sceneOf, type McScene } from "../minecraft-scene.ts";
import { layer } from "../minecraft-textures.ts";
import { BLOCKS, MATERIALS, type McWorld } from "../minecraft.ts";

const M = (name: (typeof MATERIALS)[number]) => MATERIALS.indexOf(name);
const SIDE = 16;

/** A flat world of grass at byte 130, with what `put` changes: (x, z) -> [material, height]. */
function world(put: Record<string, [number, number]> = {}, side = SIDE): McWorld {
  const cells = new Uint8Array(side * side * 2);
  for (let i = 0; i < side * side; i++) {
    const at = put[`${i % side},${Math.floor(i / side)}`];
    cells[i * 2] = at?.[0] ?? M("grass");
    cells[i * 2 + 1] = at?.[1] ?? 130;
  }
  return { region: { x0: -8, z0: -8, w: side, h: side }, cells, seq: 1 };
}
const faces = (s: McScene): McFace[] => s.sections.flatMap((q) => Array.from({ length: q.faces.length / FACE_WORDS }, (_, k) => unpackFace(q.faces, k)));
/** The faces upward over column (x, z), lowest first: [height, texture]. */
const tops = (s: McScene, x: number, z: number) =>
  faces(s)
    .filter((f) => f.dir === DIR.up && f.z === z && f.x <= x && x < f.x + f.run * (f.fine ? 1 : s.step))
    .sort((a, b) => a.y - b.y)
    .map((f) => [f.y, f.layer]);
const sides = (s: McScene, x: number, z: number, dir: number) =>
  faces(s)
    .filter((f) => f.dir === dir && f.x === x && f.z === z)
    .sort((a, b) => b.y - a.y);
const T = layer;

describe("a tile's columns as blocks", () => {
  it("fills soil under a column's top and stone under the soil, down to a floor below the lowest", () => {
    const s = sceneOf(world({ "3,3": [M("stone"), 124] }), null);
    expect(s.floor).toBe(114);
    expect(tops(s, 7, 7)).toEqual([[130, T("grass_top")]]);
    // the world's edge: grass, then three or four of dirt, then stone to the floor
    const edge = sides(s, 0, 7, DIR.west);
    expect(edge.map((f) => f.layer)).toEqual([T("grass_side"), T("dirt"), T("stone")]);
    expect(edge[0]!.run).toBe(1);
    expect([3, 4]).toContain(edge[1]!.run + 1);
    expect(edge.reduce((k, f) => k + f.run, 0)).toBe(16);
    // no faces between two columns of one height
    expect(sides(s, 7, 7, DIR.east)).toEqual([]);
  });

  it("stands what someone built on the ground beside it, a wall of its own material", () => {
    const s = sceneOf(world({ "5,5": [M("red"), 136], "6,5": [M("planks"), 133] }), null);
    expect(tops(s, 5, 5)).toEqual([[136, T("wool_red")]]);
    const west = sides(s, 5, 5, DIR.west);
    expect(new Set(west.map((f) => f.layer))).toEqual(new Set([T("wool_red")]));
    expect(west.reduce((k, f) => k + f.run, 0)).toBe(6);
    // a figure stands on what is built
    expect([groundAt(s, 5.5, 5.5), groundAt(s, 6.5, 5.5), groundAt(s, 7.5, 5.5)]).toEqual([136, 133, 130]);
  });

  it("makes a crown a tree: four layers of leaves at most, one trunk under its middle, open air under the rest", () => {
    const put: Record<string, [number, number]> = {};
    // a common tree seen from above: 5 across two under the top, 3 across one under, a cross on top
    for (let x = 4; x <= 8; x++) for (let z = 4; z <= 8; z++) put[`${x},${z}`] = [M("leaves"), Math.max(Math.abs(x - 6), Math.abs(z - 6)) === 2 ? 134 : Math.abs(x - 6) + Math.abs(z - 6) === 2 ? 135 : 136];
    const s = sceneOf(world(put), null);
    const bark = faces(s).filter((f) => f.layer === T("log_side"));
    expect(new Set(bark.map((f) => `${f.x},${f.z}`))).toEqual(new Set(["6,6"]));
    expect(Math.min(...bark.map((f) => f.y - f.run))).toBe(130);
    // the ground goes on under the crown, in its shade, and the leaves have an underside above it
    expect(tops(s, 5, 6)[0]).toEqual([130, T("grass_top")]);
    expect(groundAt(s, 5.5, 6.5)).toBe(130);
    const under = faces(s).filter((f) => f.dir === DIR.down && f.layer === T("leaves"));
    expect(under.length).toBe(24);
    expect(Math.min(...under.map((f) => f.y))).toBe(132);
  });

  it("gives a wide wood many trunks, none beside another", () => {
    const put: Record<string, [number, number]> = {};
    for (let x = 0; x < 32; x++) for (let z = 0; z < 32; z++) put[`${x},${z}`] = [M("leaves"), 137];
    const s = sceneOf(world({ ...put, "0,0": [M("grass"), 130] }, 32), null);
    const trunks = [...new Set(faces(s).filter((f) => f.layer === T("log_side")).map((f) => `${f.x},${f.z}`))].map((k) => k.split(",").map(Number));
    expect(trunks.length).toBeGreaterThan(0);
    for (const [x, z] of trunks) for (const [x2, z2] of trunks) if (x !== x2 || z !== z2) expect(Math.max(Math.abs(x! - x2!), Math.abs(z! - z2!))).toBeGreaterThan(2);
  });

  it("gives a lake a bed: deeper from its shore when the data has none, and a surface over it", () => {
    const put: Record<string, [number, number]> = {};
    for (let x = 3; x <= 12; x++) for (let z = 3; z <= 12; z++) put[`${x},${z}`] = [M("water"), 126];
    const s = sceneOf(world(put), null);
    const bed = (x: number, z: number) => tops(s, x, z).filter(([, l]) => l !== T("water"));
    expect([bed(3, 3), bed(4, 4), bed(5, 5), bed(7, 7)]).toEqual([125, 124, 123, 122].map((y) => [[y, T("sand")]]));
    expect(tops(s, 7, 7).at(-1)).toEqual([126, T("water")]);
    // a figure in it is at the surface
    expect(groundAt(s, 7.5, 7.5)).toBe(126);
  });

  it("stands a plant on the block under it, as two crossed cut-outs", () => {
    const s = sceneOf(world({ "1,1": [M("flower"), 131], "9,9": [M("plant"), 131] }), null);
    expect(faces(s).filter((f) => f.x === 9 && f.z === 9 && f.dir >= DIR.crossA).map((f) => [f.y, f.layer])).toEqual([[131, T("tall_grass")], [131, T("tall_grass")]]);
    expect(tops(s, 1, 1)).toEqual([[130, T("grass_top")]]);
    expect(groundAt(s, 1.5, 1.5)).toBe(130);
  });

  it("uses the tile's ground where it sends one: a lake's bed, the soil and the trunks under leaves", () => {
    const put: Record<string, [number, number]> = { "9,9": [M("leaves"), 140], "9,10": [M("leaves"), 140] };
    for (let x = 2; x <= 5; x++) put[`${x},2`] = [M("water"), 126];
    const w = world(put);
    const ground = w.cells.slice();
    for (let x = 2; x <= 5; x++) ground.set([M("gravel"), 126 - x], (2 * SIDE + x) * 2);
    ground.set([M("wood"), 139], (9 * SIDE + 9) * 2);
    ground.set([M("dirt"), 131], (10 * SIDE + 9) * 2);
    const s = sceneOf(w, null, { ground });
    expect([2, 3, 4, 5].map((x) => tops(s, x, 2)[0])).toEqual([124, 123, 122, 121].map((y) => [y, T("gravel")]));
    expect(tops(s, 9, 10)[0]).toEqual([131, T("dirt")]);
    const trunk = sides(s, 9, 9, DIR.west).filter((f) => f.layer === T("log_side"));
    expect([trunk[0]!.y, Math.min(...trunk.map((f) => f.y - f.run))]).toEqual([139, 130]);
    // a trunk is not ground: the camera and the figures go by the soil it stands on
    expect(groundAt(s, 9.5, 9.5)).toBe(130);
    // a ground of another size is not this map's: the guess stands
    expect(groundAt(sceneOf(w, null, { ground: ground.slice(2) }), 9.5, 10.5)).toBe(130);
  });

  it("draws a material the page does not know as unknown, and a column not read yet as nothing", () => {
    const remap = new Uint8Array(256);
    remap[M("grass")] = M("stone");
    const s = sceneOf(world({ "0,0": [0, 0], "4,4": [77, 131] }), remap);
    expect(tops(s, 7, 4)).toEqual([[130, T("stone")]]);
    expect(tops(s, 4, 4)).toEqual([[131, T("unknown")]]);
    expect(tops(s, 0, 0)).toEqual([]);
  });

  it("draws a column at the bottom of the world, byte 0, land or water, and a plant at the top of it not at all", () => {
    const w = world({ "3,3": [M("stone"), 0], "9,9": [M("water"), 0], "12,3": [M("plant"), 255] });
    const ground = w.cells.slice();
    ground.set([M("stone"), 255], (3 * SIDE + 12) * 2);
    for (const s of [sceneOf(w, null), sceneOf(w, null, { ground })]) {
      expect(tops(s, 3, 3)).toEqual([[0, T("stone")]]);
      expect(tops(s, 9, 9).map((t) => t[1])).toContain(T("water"));
      // the plant's ground is at 254 without the tile's word, and at 255 with it: then nothing is over it
      for (const f of faces(s).filter((q) => q.x === 12 && q.z === 3 && q.dir >= DIR.crossA)) expect(f.y).toBe(255);
    }
    expect(faces(sceneOf(w, null, { ground })).filter((q) => q.x === 12 && q.z === 3 && q.dir >= DIR.crossA)).toEqual([]);
  });

  it("flags the columns that differ from the fork's source and the ones that just changed", () => {
    const src = world();
    const copy = world({ "4,4": [M("red"), 133], "5,4": [M("blue"), 131] });
    const s = sceneOf(copy, null, { diffFrom: src.cells, recent: new Set([4 * SIDE + 5]) });
    expect(s.diff).toBe(2);
    expect(countDiff(src.cells, copy.cells)).toBe(2);
    const of = (x: number) => faces(s).filter((f) => f.x === x && f.z === 4 && f.dir === DIR.south).map((f) => [f.diff, f.recent]);
    expect(of(4)).toContainEqual([true, false]);
    expect(of(5)).toEqual([[true, true]]);
    expect(faces(s).filter((f) => f.diff || f.recent).every((f) => f.z === 4 && (f.x === 4 || f.x === 5))).toBe(true);
    // worlds of different sizes are not compared
    expect(countDiff(src.cells, world({}, 8).cells)).toBe(0);
    expect(sceneOf(copy, null, { diffFrom: world({}, 8).cells }).diff).toBe(0);
  });

  it("draws one column for a square of blocks on a slow device, and keeps what the bots built", () => {
    const w = world({ "5,7": [M("red"), 140], "4,6": [M("stone"), 150] });
    const half = sceneOf(w, null, { step: 2 });
    expect(half.step).toBe(2);
    expect(half.faces).toBeLessThan(sceneOf(w, null).faces);
    // the square holding the tower shows the tower, not its first column (the stone)
    expect(tops(half, 4, 6)).toEqual([[140, T("wool_red")]]);
    expect(tops(half, 0, 0)).toEqual([[130, T("grass_top")]]);
    expect(faces(half).every((f) => f.x % 2 === 0 && f.z % 2 === 0)).toBe(true);
    // the ground a figure stands on keeps every column
    expect(groundAt(half, 4.5, 6.5)).toBe(150);
    expect(sceneOf(w, null, { step: 3 }).step).toBe(1);
  });

  it("draws the blocks round the viewer's bot one for one at the coarsest detail, so what it places or digs shows", () => {
    // (18, 17) is not the first column of its 4 x 4 square, so the coarse picture leaves it out
    // (the lowest column, elsewhere, keeps the world's floor where it is)
    const low: Record<string, [number, number]> = { "1,1": [M("stone"), 120] };
    const before = world(low, 48);
    const after = world({ ...low, "18,17": [M("dirt"), 129] }, 48);
    const near = { x: 4, z: 4 };
    const draw = (w: McWorld, n: typeof near | null) => sceneOf(w, null, { step: 4, near: n }).sections.map((s) => s.faces.join()).join();
    expect(draw(after, null) === draw(before, null)).toBe(true);
    expect(draw(after, near) === draw(before, near)).toBe(false);
    const s = sceneOf(after, null, { step: 4, near, recent: new Set([17 * 48 + 18]) });
    const fine = faces(s).filter((f) => f.fine);
    // five squares of four blocks each way, and no coarse face over them
    expect(fine.filter((f) => f.dir === DIR.up).reduce((k, f) => k + f.run, 0)).toBe(400);
    expect(faces(s).filter((f) => !f.fine && f.dir === DIR.up && f.x + f.run * 4 > 8 && f.x < 28 && f.z >= 8 && f.z < 28)).toEqual([]);
    expect(tops(s, 18, 17)).toEqual([[129, T("dirt")]]);
    expect(new Set(fine.filter((f) => f.recent).map((f) => `${f.x},${f.z}`))).toEqual(new Set(["18,17"]));
    // full detail has no use for it
    expect(faces(sceneOf(after, null, { near })).every((f) => !f.fine)).toBe(true);
  });

  it("outlines a coarse cell when any column in it differs from the fork's source, so the outline agrees with the count", () => {
    const src = world();
    // (5, 5) is not the first column of its 2 x 2 or 4 x 4 square, and holds nothing the bots built
    const copy = world({ "5,5": [M("stone"), 131] });
    for (const step of [2, 4]) {
      const s = sceneOf(copy, null, { diffFrom: src.cells, step });
      expect(s.diff, String(step)).toBe(1);
      expect(faces(s).filter((f) => f.diff && f.dir === DIR.up).map((f) => [f.x, f.z, f.run]), String(step)).toEqual([[4, 4, 1]]);
    }
  });

  it("names where the bots built, the most built-up place first", () => {
    const s = sceneOf(world({ "2,2": [M("red"), 134], "3,2": [M("red"), 133], "2,3": [M("blue"), 132], "13,13": [M("yellow"), 133] }, 32), null);
    expect(s.sites).toHaveLength(2);
    expect([2 * 32 + 2, 2 * 32 + 3, 3 * 32 + 2]).toContain(s.sites[0]);
    expect(s.sites[1]).toBe(13 * 32 + 13);
    expect(sceneOf(world(), null).sites).toEqual([]);
  });
});

describe("a world whose tile sends each column's blocks", () => {
  type Name = (typeof BLOCKS)[number] | "air";
  const run = (...parts: [Name, number][]): Runs => Uint8Array.from(parts.flatMap(([name, n]) => [name === "air" ? 0 : BLOCKS.indexOf(name) + 1, n]));
  const GRASS = run(["grass", 1], ["dirt", 2]);
  /** Grass at byte 130, and other columns by "x,z": its top byte, the material its map says, and its blocks from the top down. */
  function real(put: Record<string, [number, (typeof MATERIALS)[number], Runs]> = {}): McWorld {
    const w = world(Object.fromEntries(Object.entries(put).map(([k, [y, m]]) => [k, [M(m), y]])));
    const runs = Array.from({ length: SIDE * SIDE }, (_, i) => put[`${i % SIDE},${Math.floor(i / SIDE)}`]?.[2] ?? GRASS);
    return { ...w, blocks: { runs, codes: Uint8Array.from({ length: BLOCKS.length + 1 }, (_, i) => i) } };
  }
  const floor = (top: Name): Runs => run([top, 1], ["air", 3], ["planks", 1], ["dirt", 2]);

  it("draws a room under its roof: the roof, the air, the floor and the soil it is on, each once", () => {
    const put: Parameters<typeof real>[0] = {};
    for (let x = 4; x < 9; x++) for (let z = 4; z < 9; z++) put[`${x},${z}`] = x === 4 || x === 8 || z === 4 || z === 8 ? [134, "brick", run(["brick", 4], ["cobblestone", 1], ["dirt", 1])] : [134, "brick", floor("brick")];
    const s = sceneOf(real(put), null);
    expect(tops(s, 6, 6)).toEqual([[129, T("dirt")], [130, T("planks")], [134, T("brick")]]);
    // under the roof is its underside, and the walls show inside the room
    expect(faces(s).some((f) => f.dir === DIR.down && f.x <= 6 && 6 < f.x + f.run && f.z === 6)).toBe(true);
    expect(sides(s, 4, 6, DIR.east).reduce((k, f) => k + f.run, 0)).toBe(3);
    // a guess from the top alone has no room
    const { blocks: _, ...topOnly } = real(put);
    expect(tops(sceneOf(topOnly, null), 6, 6)).toEqual([[134, T("brick")]]);
    // whoever is on the roof stands on it, and the land is the floor's level all through the house
    expect(groundAt(s, 6.5, 6.5)).toBe(134);
    expect([landAt(s, 6.5, 6.5), landAt(s, 4.5, 6.5), landAt(s, 1.5, 1.5)]).toEqual([129, 129, 130]);
  });

  it("puts soil and stone under a column's last block, and nothing it did not send in the open", () => {
    const s = sceneOf(real({ "3,3": [124, "stone", run(["stone", 1])] }), null);
    expect(s.floor).toBe(114);
    const edge = sides(s, 0, 7, DIR.west);
    expect(edge.map((f) => f.layer)).toEqual([T("grass_side"), T("dirt"), T("stone")]);
    expect(edge.reduce((k, f) => k + f.run, 0)).toBe(16);
    expect(tops(s, 3, 3)).toEqual([[124, T("stone")]]);
  });

  it("reads the land under what was put up: a tower whose foot was not sent takes the land beside it, a boulder is land", () => {
    const s = sceneOf(
      real({
        "5,5": [150, "red", run(["red", 8])],
        "6,5": [150, "red", run(["red", 8])],
        "10,10": [140, "stone", run(["stone", 10], ["dirt", 1])],
        "2,10": [134, "stone", run(["stone", 5])],
        "12,3": [135, "leaves", run(["leaves", 2], ["wood", 3], ["dirt", 1])],
        "3,12": [131, "plant", run(["plant", 1], ["grass", 1])],
        "8,14": [130, "water", run(["water", 3], ["sand", 1])],
      }),
      null,
    );
    const at = (x: number, z: number) => [groundAt(s, x, z), landAt(s, x, z)];
    expect(at(5, 5)).toEqual([150, 130]);
    expect(at(6, 5)).toEqual([150, 130]);
    // stone stacked on soil was put there; stone alone is a hill
    expect(at(10, 10)).toEqual([140, 130]);
    expect(at(2, 10)).toEqual([134, 134]);
    // a tree is neither ground nor a build
    expect(at(12, 3)).toEqual([130, 130]);
    expect(at(3, 12)).toEqual([130, 130]);
    expect(at(8, 14)).toEqual([130, 130]);
  });

  it("marks what stands over the land as built and a tree as canopy, for the camera to see past", () => {
    const s = sceneOf(real({ "5,5": [134, "red", run(["red", 4], ["dirt", 1])], "11,11": [135, "leaves", run(["leaves", 2], ["wood", 3], ["dirt", 1])] }), null);
    const all = faces(s);
    expect(all.filter((f) => f.built).every((f) => f.x === 5 && f.z === 5)).toBe(true);
    expect(sides(s, 5, 5, DIR.west).every((f) => f.built && !f.canopy)).toBe(true);
    expect(sides(s, 11, 11, DIR.west).every((f) => f.canopy && !f.built)).toBe(true);
    expect(all.filter((f) => f.y <= 130 && f.dir === DIR.up).every((f) => !f.built)).toBe(true);
  });

  it("draws the land a build stands on and against, and the blocks inside it, so nothing is missing where it is cut open", () => {
    const tower = run(["red", 4], ["grass", 1], ["dirt", 1]);
    const bank = run(["grass", 1], ["dirt", 3]);
    const s = sceneOf(real({ "5,5": [134, "red", tower], "6,5": [132, "grass", bank] }), null);
    // the grass under the tower, and the top of each of its blocks
    expect(tops(s, 5, 5)).toEqual([[130, T("grass_top")], ...[131, 132, 133, 134].map((y) => [y, T("wool_red")])]);
    // the bank's side where the tower leans on it
    expect(sides(s, 6, 5, DIR.west).map((f) => [f.y, f.built])).toEqual([[132, false], [131, false]]);
  });

  it("is meshed again only where a block changed, and is the same as one meshed whole", () => {
    const mesher = new McMesher();
    const before = real({ "5,5": [134, "brick", floor("brick")] });
    mesher.build(before, null);
    // a change that leaves the column's top as it was: the floor alone
    const after = real({ "5,5": [134, "brick", run(["brick", 1], ["air", 3], ["cobblestone", 1], ["dirt", 2])] });
    const s = mesher.build(after, null);
    const whole = sceneOf(after, null);
    expect(tops(s, 5, 5)).toEqual([[129, T("dirt")], [130, T("cobblestone")], [134, T("brick")]]);
    expect(s.sections.map((q) => [...q.faces])).toEqual(whole.sections.map((q) => [...q.faces]));
  });
});

describe("a world of blocks that goes on changing", () => {
  it("is the same after every change as one built from nothing, at every level of detail and round a driven bot", () => {
    let a = 7;
    const r = (n: number) => Math.floor(((a = (Math.imul(a, 1664525) + 1013904223) >>> 0) / 4294967296) * n);
    const side = 40;
    const n = side * side;
    const code = (name: (typeof BLOCKS)[number]) => BLOCKS.indexOf(name) + 1;
    const kinds = ["red", "planks", "leaves", "wood", "glass", "fence", "water", "plant", "stone", "brick"] as const;
    const cells = new Uint8Array(n * 2);
    const runs: Runs[] = [];
    const set = (i: number, top: number, list: number[]) => {
      cells[i * 2] = Math.min(list[0]! - 1, MATERIALS.length - 1);
      cells[i * 2 + 1] = top;
      runs[i] = Uint8Array.from(list);
    };
    for (let i = 0; i < n; i++) set(i, 100, [code("grass"), 1, code("dirt"), 2]);
    const mesher = new McMesher();
    let step = 1;
    let near: { x: number; z: number } | null;
    let fewer = 0;
    for (let k = 0; k < 120; k++) {
      for (let c = r(3); c >= 0; c--) {
        const up = r(12);
        const under = [code("grass"), 1, code("dirt"), 2];
        const over = up === 0 ? [] : up > 4 ? [code(kinds[r(kinds.length)]!), up - 3, 0, 2, code(kinds[r(kinds.length)]!), 1] : [code(kinds[r(kinds.length)]!), up];
        set(r(n), (k % 40 === 39 ? 60 : 100) + up, [...over, ...under]);
      }
      // a column nobody has read yet
      if (k % 25 === 24) set(r(n), 0, [1, 1]);
      if (k % 25 === 24) cells[cells.findIndex((y, j) => j % 2 === 1 && y === 0) - 1] = 0;
      if (k % 20 === 19) step = [1, 2, 4][r(3)]!;
      near = step > 1 && r(3) > 0 ? { x: r(side / step), z: r(side / step) } : null;
      const w: McWorld = { region: { x0: 0, z0: 0, w: side, h: side }, cells: cells.slice(), seq: k, blocks: { runs: runs.slice(), codes: Uint8Array.of(0) } };
      const opts = { step, near, recent: new Set(r(2) ? [r(n), r(n)] : []) };
      const got = mesher.build(w, null, opts);
      if (mesher.meshed < got.sections.length) fewer++;
      const want = sceneOf(w, null, opts);
      expect([got.floor, got.sections.length, got.sites], `${k}`).toEqual([want.floor, want.sections.length, want.sites]);
      got.sections.forEach((q, j) => expect(Buffer.from(q.faces.buffer).equals(Buffer.from(want.sections[j]!.faces.buffer)), `change ${k} step ${step} section ${j}`).toBe(true));
    }
    expect(fewer).toBeGreaterThan(20);
  });
});

describe("a world in which a few blocks changed", () => {
  const side = 128;
  const at = (x: number, z: number) => `${x},${z}`;

  it("is meshed again only where it changed, and is the same as one meshed whole", () => {
    let w = world({ [at(3, 3)]: [M("stone"), 120] }, side);
    const m = new McMesher();
    let s = m.build(w, null);
    expect(m.meshed).toBe(16);
    let seed = 7;
    const r = (n: number) => (seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0) % n;
    for (let k = 0; k < 30; k++) {
      const cells = w.cells.slice();
      for (let q = 0; q < 1 + r(3); q++) cells.set([[M("red"), M("leaves"), M("water"), M("dirt")][r(4)]!, 128 + r(8)], (r(side) * side + r(side)) * 2);
      w = { ...w, cells, seq: w.seq + 1 };
      const next = m.build(w, null);
      const whole = sceneOf(w, null);
      expect(m.meshed, `change ${k}`).toBeLessThan(16);
      next.sections.forEach((q, i) => expect(q.faces.join() === whole.sections[i]!.faces.join(), `change ${k}, section ${i}`).toBe(true));
      // what did not change is the same object: the GPU keeps its buffer
      expect(next.sections.filter((q) => s.sections.includes(q)).length).toBe(16 - m.meshed);
      s = next;
    }
  });

  it("is meshed whole when its detail changes", () => {
    const w = world({}, 64);
    const m = new McMesher();
    m.build(w, null);
    m.build(w, null, { step: 2 });
    expect(m.meshed).toBe(4);
    m.build(w, null, { step: 2 });
    expect(m.meshed).toBe(0);
  });
});
