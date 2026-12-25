import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { changedSections, DIR, FACE_WORDS, isCube, levelsFor, makeVolume, MAX_RUN, meshSection, topsOf, unpackFace, type McFace, type McSection, type Volume } from "../minecraft-mesh.ts";
import { layer } from "../minecraft-textures.ts";
import { BLOCKS } from "../minecraft.ts";

/** A block's code in a volume: its place in the table plus one. */
const B = (name: (typeof BLOCKS)[number]) => BLOCKS.indexOf(name) + 1;
const FLOOR = 100;

/** A volume `w` x `h` with a floor of stone one block thick (its top at 101), and what `put` adds: [x, height byte, z, block]. */
function volume(put: readonly (readonly [number, number, number, number])[], w = 8, h = 8, high = 16): Volume {
  const v = makeVolume(w, h, FLOOR, high);
  for (let z = 0; z < h; z++) for (let x = 0; x < w; x++) set(v, x, 101, z, B("stone"));
  for (const [x, y, z, b] of put) set(v, x, y, z, b);
  return v;
}
function set(v: Volume, x: number, y: number, z: number, b: number): void {
  v.blocks[((z + 1) * (v.w + 2) + x + 1) * v.high + y - v.floor] = b;
}
const get = (v: Volume, x: number, y: number, z: number) => (x < -1 || z < -1 || x > v.w || z > v.h ? 0 : v.blocks[((z + 1) * (v.w + 2) + x + 1) * v.high + y - v.floor]!);
const mesh = (v: Volume, scale = 1) => meshSection(v, topsOf(v), 0, 0, v.w, v.h, scale);
const facesOf = (s: McSection): McFace[] => Array.from({ length: s.faces.length / FACE_WORDS }, (_, k) => unpackFace(s.faces, k));

/** Every block face a packed face covers: "x,y,z,dir" of the block it belongs to, with its layer. */
function covered(list: readonly McFace[]): Map<string, number> {
  const out = new Map<string, number>();
  for (const f of list) {
    for (let r = 0; r < f.run; r++) {
      const at = f.dir === DIR.up ? [f.x + r, f.y, f.z] : f.dir === DIR.down ? [f.x, f.y + 1, f.z] : [f.x, f.y - r, f.z];
      const key = `${at.join()},${f.dir}`;
      expect(out.has(key), `${key} twice`).toBe(false);
      out.set(key, f.layer);
    }
  }
  return out;
}

const STEP: Record<number, [number, number, number]> = { [DIR.up]: [0, 1, 0], [DIR.down]: [0, -1, 0], [DIR.east]: [1, 0, 0], [DIR.west]: [-1, 0, 0], [DIR.south]: [0, 0, 1], [DIR.north]: [0, 0, -1] };

function random(seed: number): () => number {
  let a = seed;
  return () => {
    a = (Math.imul(a, 1664525) + 1013904223) >>> 0;
    return a / 4294967296;
  };
}

describe("blocks to faces", () => {
  it("draws a lone block's top and four sides, with its own picture on each, and not what lies against the ground", () => {
    const s = mesh(volume([[4, 102, 4, B("grass")]]));
    const own = [...covered(facesOf(s))].filter(([k]) => k.startsWith("4,102,4,"));
    expect(Object.fromEntries(own)).toEqual({
      "4,102,4,0": layer("grass_top"),
      "4,102,4,2": layer("grass_side"),
      "4,102,4,3": layer("grass_side"),
      "4,102,4,4": layer("grass_side"),
      "4,102,4,5": layer("grass_side"),
    });
    // the ground under it is not drawn
    expect(covered(facesOf(s)).has("4,101,4,0")).toBe(false);
  });

  it("draws exactly the faces of solid blocks that touch something open, once each, for any world", () => {
    const kinds = [0, 0, 0, B("stone"), B("dirt"), B("planks"), B("leaves"), B("wood"), B("glass"), B("water"), B("plant")];
    for (let seed = 1; seed <= 40; seed++) {
      const r = random(seed);
      const w = 3 + Math.floor(r() * 6);
      const h = 3 + Math.floor(r() * 6);
      const put: [number, number, number, number][] = [];
      for (let z = 0; z < h; z++) for (let x = 0; x < w; x++) for (let y = 102; y < 108; y++) put.push([x, y, z, kinds[Math.floor(r() * kinds.length)]!]);
      const v = volume(put, w, h);
      const s = mesh(v);
      expect(s.solid + s.cut + s.water).toBe(s.faces.length / FACE_WORDS);
      const have = covered(facesOf(s).slice(0, s.solid));
      const want = new Set<string>();
      for (let z = 0; z < h; z++) {
        for (let x = 0; x < w; x++) {
          for (let y = 101; y < 108; y++) {
            if (!isCube(get(v, x, y, z))) continue;
            for (const [dir, [dx, dy, dz]] of Object.entries(STEP)) {
              if (Number(dir) === DIR.down && y <= 101) continue;
              const beside = get(v, x + dx, y + dy, z + dz);
              // an underside is drawn where it hangs over air; over water, a trunk or leaves nobody sees it
              if (isCube(beside) || beside === get(v, x, y, z)) continue;
              want.add(`${x},${y},${z},${dir}`);
            }
          }
        }
      }
      const missing = [...want].filter((k) => !have.has(k) && !k.endsWith(",1"));
      expect(missing, `seed ${seed}`).toEqual([]);
      expect([...have.keys()].filter((k) => !want.has(k)), `seed ${seed}`).toEqual([]);
      for (const k of want) if (k.endsWith(",1") && get(v, ...(k.split(",").slice(0, 3).map((n, i) => Number(n) - (i === 1 ? 1 : 0)) as [number, number, number])) === 0) expect(have.has(k), k).toBe(true);
    }
  });

  it("joins equal faces in a row into one, up to MAX_RUN, and never across a different picture or light", () => {
    const flat = mesh(volume([], 80, 1));
    const tops = facesOf(flat).filter((f) => f.dir === DIR.up);
    expect(tops.map((f) => [f.x, f.run])).toEqual([[0, MAX_RUN], [MAX_RUN, MAX_RUN], [2 * MAX_RUN, 80 - 2 * MAX_RUN]]);
    const mixed = facesOf(mesh(volume([[3, 101, 0, B("sand")]], 8, 1))).filter((f) => f.dir === DIR.up);
    expect(mixed.map((f) => [f.x, f.run, f.layer])).toEqual([[0, 3, layer("stone")], [3, 1, layer("sand")], [4, 4, layer("stone")]]);
    // a tall wall is one face a side: its lowest block stands in a corner, the rest are alike
    const tower = Array.from({ length: 9 }, (_, k) => [4, 102 + k, 4, B("stone")] as const);
    const east = facesOf(mesh(volume(tower))).filter((f) => f.dir === DIR.east && f.x === 4 && f.z === 4);
    expect(east.map((f) => [f.y, f.run])).toEqual([[102, 1], [110, 8]]);
  });

  it("darkens the corners of the ground where a block stands on it, and only there", () => {
    const list = facesOf(mesh(volume([[4, 102, 4, B("stone")]])));
    const top = (x: number, z: number) => list.find((f) => f.dir === DIR.up && f.y === 101 && f.z === z && f.x <= x && x < f.x + f.run)!;
    // west of the block: its east corners are closed in, one neighbour each
    expect(top(3, 4).ao).toEqual([3, 2, 3, 2]);
    // diagonally beside it: one corner
    expect(top(3, 3).ao).toEqual([3, 2, 3, 3]);
    expect(top(1, 1).ao).toEqual([3, 3, 3, 3]);
    // in a corner between two walls it is as dark as it gets
    const nook = facesOf(mesh(volume([[4, 102, 4, B("stone")], [3, 102, 5, B("stone")]])));
    expect(nook.find((f) => f.dir === DIR.up && f.y === 101 && f.x === 3 && f.z === 4)!.ao).toEqual([2, 0, 3, 2]);
  });

  it("shades the ground under leaves, which let no sky through, and not under glass", () => {
    const roof = (b: number) => {
      const put: [number, number, number, number][] = [];
      for (let x = 2; x <= 5; x++) for (let z = 2; z <= 5; z++) put.push([x, 106, z, b]);
      return facesOf(mesh(volume(put))).find((f) => f.dir === DIR.up && f.y === 101 && f.z === 3 && f.x <= 3 && 3 < f.x + f.run)!;
    };
    expect(roof(B("leaves")).sky).toEqual([0, 0, 0, 0]);
    expect(roof(B("glass")).sky).toEqual([3, 3, 3, 3]);
  });

  it("sorts faces into solid, holed and water, and crosses a plant's two cut-outs on the block below", () => {
    const s = mesh(volume([[1, 102, 1, B("plant")], [3, 102, 3, B("leaves")], [5, 101, 5, B("water")]]));
    const list = facesOf(s);
    const cut = list.slice(s.solid, s.solid + s.cut);
    expect(cut.filter((f) => f.x === 1 && f.z === 1).map((f) => [f.dir, f.y, f.layer])).toEqual([[DIR.crossA, 102, layer("tall_grass")], [DIR.crossB, 102, layer("tall_grass")]]);
    expect(cut.filter((f) => f.x === 3).every((f) => f.canopy && f.layer === layer("leaves"))).toBe(true);
    expect(list.slice(s.solid + s.cut).map((f) => [f.x, f.z, f.layer])).toEqual([[5, 5, layer("water")]]);
    // the ground under a plant is drawn, and the same plants at a coarser step are left out
    expect(covered(list).has("1,101,1,0")).toBe(true);
    const v = volume([[1, 102, 1, B("plant")]]);
    expect(meshSection(v, topsOf(v), 0, 0, 8, 8, 2, [0, 0], false, 1).cut).toBe(0);
  });

  it("marks a tree's leaves and trunk as canopy, which the shader cuts open round what the camera follows, and a log with no leaves over it as no tree", () => {
    const s = mesh(volume([[1, 102, 1, B("plant")], [2, 102, 5, B("flower")], [3, 102, 3, B("leaves")], [5, 102, 5, B("wood")], [5, 103, 5, B("leaves")], [7, 102, 7, B("wood")], [6, 102, 1, B("glass")], [1, 102, 6, B("crop")]]));
    const canopy = new Map<string, Set<boolean>>();
    for (const f of facesOf(s).slice(s.solid, s.solid + s.cut)) canopy.set(`${f.x},${f.z}`, (canopy.get(`${f.x},${f.z}`) ?? new Set()).add(f.canopy));
    expect(Object.fromEntries([...canopy].map(([k, v]) => [k, [...v]]))).toEqual({ "1,1": [false], "2,5": [false], "3,3": [true], "5,5": [true], "7,7": [false], "6,1": [false], "1,6": [false] });
    // and the shader leaves out no other face
    const gl = readFileSync(new URL("../../app/_wall/minecraft-gl.ts", import.meta.url), "utf8");
    const cut = gl.slice(gl.indexOf("Whole blocks of a tree between"), gl.indexOf("discard;"));
    expect(cut).toContain("if (uCut > 0.0 && (vFlags & (uOpen ? 9u : 8u)) != 0u && block.y + 1.5 > uSubject.y)");
  });

  it("joins a fence or a pane to what is beside it, turns it round a corner, and stands it alone as a post", () => {
    const parts = (put: [number, number, number, number][], x: number, z: number) => {
      const s = mesh(volume(put));
      return facesOf(s).slice(s.solid, s.solid + s.cut).filter((f) => f.x === x && f.z === z).map((f) => [f.dir, f.part, f.layer]);
    };
    const F = B("fence");
    const L = layer("fence");
    // a run along x: whole panels between, half ones at its ends
    const line: [number, number, number, number][] = [[2, 102, 4, F], [3, 102, 4, F], [4, 102, 4, F]];
    expect(parts(line, 3, 4)).toEqual([[DIR.crossA, "whole", L]]);
    expect(parts(line, 2, 4)).toEqual([[DIR.crossA, "high", L]]);
    expect(parts(line, 4, 4)).toEqual([[DIR.crossA, "low", L]]);
    // a corner is one half each way; a post alone is seen from every side
    const corner: [number, number, number, number][] = [[2, 102, 4, F], [3, 102, 4, F], [2, 102, 5, F]];
    expect(parts(corner, 2, 4)).toEqual([[DIR.crossA, "high", L], [DIR.crossB, "high", L]]);
    expect(parts([[4, 102, 4, F]], 4, 4)).toEqual([[DIR.crossA, "post", L], [DIR.crossB, "post", L]]);
    // a window joins the wall it is in
    expect(parts([[3, 102, 4, B("brick")], [4, 102, 4, B("pane")], [5, 102, 4, B("brick")]], 4, 4)).toEqual([[DIR.crossA, "whole", layer("pane")]]);
  });

  it("hangs a door in its wall, one leaf of a lower and an upper half", () => {
    for (const [a, b, dir] of [[[3, 4], [5, 4], DIR.crossA], [[4, 3], [4, 5], DIR.crossB]] as const) {
      const wall = [a, b].flatMap(([x, z]) => [102, 103].map((y) => [x, y, z, B("planks")] as const));
      const s = mesh(volume([...wall, [4, 102, 4, B("door")], [4, 103, 4, B("door")]]));
      const door = facesOf(s).slice(s.solid, s.solid + s.cut).filter((f) => f.x === 4 && f.z === 4);
      expect(door.map((f) => [f.dir, f.y, f.layer, f.part])).toEqual([[dir, 102, layer("door_bottom"), "whole"], [dir, 103, layer("door_top"), "whole"]]);
    }
  });

  it("leaves out what stands over byte 255, the highest a face can say", () => {
    const v = makeVolume(4, 4, 250, 16);
    set(v, 1, 255, 1, B("stone"));
    set(v, 1, 256, 1, B("plant"));
    set(v, 2, 256, 2, B("stone"));
    const list = facesOf(mesh(v));
    expect(list.filter((f) => f.x === 1 && f.z === 1 && f.dir === DIR.up).map((f) => f.y)).toEqual([255]);
    expect(list.filter((f) => f.y < 250)).toEqual([]);
  });

  it("carries a lake's depth in its surface, deeper away from the shore", () => {
    const put: [number, number, number, number][] = [];
    for (let x = 0; x < 8; x++) for (let z = 0; z < 8; z++) for (let y = 102; y <= 108; y++) put.push([x, y, z, x < 4 ? B("sand") : B("water")]);
    const v = volume(put);
    for (let z = 0; z < 8; z++) for (let y = 102; y <= 106; y++) set(v, 4, y, z, B("sand"));
    const surface = facesOf(mesh(v)).filter((f) => f.layer === layer("water") && f.dir === DIR.up && f.z === 4);
    const at = (x: number) => surface.find((f) => f.x <= x && x < f.x + f.run)!.sky;
    expect(at(4)[0]).toBeLessThan(at(7)[1]!);
    expect(at(7)[1]).toBe(3);
  });

  it("draws a wall as one face, and no undersides, at the least detail", () => {
    const v = volume([...Array.from({ length: 5 }, (_, k) => [4, 102 + k, 4, B("stone")] as const), [1, 105, 1, B("leaves")]]);
    const list = facesOf(meshSection(v, topsOf(v), 0, 0, 8, 8, 4, [0, 0], false, 0));
    expect(list.filter((f) => f.dir === DIR.west && f.x === 16 && f.z === 16).map((f) => [f.y, f.run])).toEqual([[106, 5]]);
    expect(list.some((f) => f.dir === DIR.down)).toBe(false);
  });

  it("places a coarse section by its scale, and says the box its faces are in", () => {
    const v = volume([[2, 105, 2, B("stone")]], 4, 4);
    const s = mesh(v, 4);
    expect(facesOf(s).some((f) => f.x === 8 && f.z === 8 && f.y === 105 && f.dir === DIR.up)).toBe(true);
    expect([s.min, s.max]).toEqual([[0, 100, 0], [16, 105, 16]]);
    const fine = meshSection(v, topsOf(v), 0, 0, 4, 4, 1, [20, 24], true);
    expect(facesOf(fine).every((f) => f.fine && f.x >= 20 && f.z >= 24)).toBe(true);
  });

  it("finds the sections a change touches, the ones beside its column too", () => {
    const a = volume([], 16, 16);
    const b = volume([[7, 102, 3, B("red")]], 16, 16);
    expect([...changedSections(a, a, 8)!]).toEqual([0, 0, 0, 0]);
    // column 7 is the last of the first section: the second section's sides beside it change too
    expect([...changedSections(a, b, 8)!]).toEqual([1, 1, 0, 0]);
    const c = volume([[3, 102, 12, B("red")]], 16, 16);
    expect([...changedSections(a, c, 8)!]).toEqual([0, 0, 1, 0]);
    b.flags[(12 + 1) * 18 + 12 + 1] = 1;
    expect([...changedSections(a, b, 8)!]).toEqual([1, 1, 0, 1]);
    // another size or another floor: everything
    expect(changedSections(a, volume([], 16, 8), 8)).toBeNull();
  });

  it("gives a volume room over its highest block, in steps, so that a tower's next block keeps its size", () => {
    expect(levelsFor(100, 101)).toBe(16);
    expect(levelsFor(100, 113)).toBe(16);
    expect(levelsFor(100, 115)).toBe(32);
    for (let top = 100; top <= 255; top++) expect(levelsFor(100, top)).toBeGreaterThan(top - 100 + 1);
  });
});
