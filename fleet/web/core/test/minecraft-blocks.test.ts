import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { encodeBlocks, runsOf } from "../../mock/minecraft-blocks.ts";
import { decodeBlocks, decodeColumn, MC_MAX_RUNS, recode, sameBlocks, type Runs } from "../minecraft-blocks.ts";
import { applyDelta, askForBlocks, blockCodes, BLOCKS, EXTRA_BLOCKS, MATERIALS, parseViewMsg, worldFromMap, type McWorld } from "../minecraft.ts";

const rust = readFileSync(new URL("../../../minecraft/src/blocks.rs", import.meta.url), "utf8");
const B = (name: (typeof BLOCKS)[number]) => BLOCKS.indexOf(name) + 1;
const b64 = (bytes: Uint8Array | number[]) => Buffer.from(bytes).toString("base64");

/** A repeatable stream of numbers in 0..n. */
function dice(seed: number): (n: number) => number {
  let a = seed >>> 0;
  return (n) => {
    a = (Math.imul(a ^ (a >>> 15), 0x2c1b3c6d) + 0x9e3779b9) >>> 0;
    return ((a ^ (a >>> 13)) >>> 0) % n;
  };
}
const someRuns = (r: (n: number) => number): Runs => Uint8Array.from(Array.from({ length: r(8) }, () => [r(64), 1 + r(20)]).flat());

describe("map.blocks", () => {
  it("reads back what a tile writes: columns repeated, columns empty, more of them than a byte counts", () => {
    const r = dice(1);
    const columns = Array.from({ length: 900 }, (_, i) => (i % 3 === 0 ? Uint8Array.from([5, 3]) : i % 7 === 0 ? new Uint8Array(0) : someRuns(r)));
    const bytes = encodeBlocks(columns);
    const { table, of } = decodeBlocks(bytes, columns.length);
    expect(table.length).toBeGreaterThan(128);
    columns.forEach((c, i) => expect([...table[of[i]!]!]).toEqual([...c]));
  });

  it("reads the bytes the tile's own test writes", () => {
    // one table entry of two runs for all four columns
    expect(decodeBlocks(Uint8Array.from([1, 2, 3, 1, 4, 2, 0, 0, 0, 0]), 4).table.map((t) => [...t])).toEqual([[3, 1, 4, 2]]);
  });

  it.each([
    ["nothing", [], 1, /ends early/],
    ["no columns named", [0], 1, /names 0 different/],
    ["more columns named than there are", [3, 0, 0, 0, 0, 0], 2, /names 3 different/],
    ["a column cut short", [1, 2, 3, 1, 4], 1, /ends early/],
    ["an empty run", [1, 1, 3, 0, 0], 1, /empty run/],
    ["too many runs", [1, MC_MAX_RUNS + 1, ...Array<number>(MC_MAX_RUNS * 2 + 2).fill(1), 0], 8, /at most 24 runs/],
    ["a column higher than the world", [1, 2, 3, 200, 4, 200, 0], 1, /higher than the world/],
    ["a column not in the table", [1, 1, 3, 1, 1], 1, /not in its table/],
    ["a number that does not end", [1, 1, 3, 1, 128, 128, 128, 128, 0], 1, /over 21 bits/],
    ["bytes after the last column", [1, 1, 3, 1, 0, 0], 1, /goes on/],
    ["more bytes than the region may take", Array<number>(100).fill(1), 1, /holds 100 bytes/],
  ])("refuses %s", (_, bytes, columns, error) => {
    expect(() => decodeBlocks(Uint8Array.from(bytes), columns)).toThrow(error);
  });

  it("refuses or reads whatever comes, and holds to its bounds when it reads", () => {
    const r = dice(7);
    let read = 0;
    for (let k = 0; k < 20_000; k++) {
      const columns = 1 + r(40);
      // half are written well and then damaged, half are noise
      let bytes: Uint8Array;
      if (k % 2 === 0) {
        bytes = encodeBlocks(Array.from({ length: columns }, () => someRuns(r)));
        for (let n = r(4); n > 0 && bytes.length > 0; n--) bytes[r(bytes.length)] = r(256);
        if (r(4) === 0) bytes = bytes.slice(0, r(bytes.length + 1));
      } else bytes = Uint8Array.from({ length: r(60) }, () => (r(3) === 0 ? r(256) : r(4)));
      let got;
      try {
        got = decodeBlocks(bytes, columns);
      } catch (e) {
        expect((e as Error).message).toMatch(/^map\.blocks/);
        continue;
      }
      read++;
      expect(got.of).toHaveLength(columns);
      expect(got.table.length).toBeLessThanOrEqual(columns);
      for (const i of got.of) expect(i).toBeLessThan(got.table.length);
      for (const t of got.table) {
        expect(t.length).toBeLessThanOrEqual(MC_MAX_RUNS * 2);
        let levels = 0;
        for (let i = 1; i < t.length; i += 2) levels += t[i]!;
        expect(levels).toBeLessThanOrEqual(256);
      }
    }
    expect(read).toBeGreaterThan(1000);
  });
});

describe("the blocks' names", () => {
  it("are the tile's: every one it can send is one the page draws", () => {
    const list = /pub const EXTRA: \[&str; (\d+)\] = \[([^\]]*)\]/.exec(rust)!;
    expect([...list[2]!.matchAll(/"([^"]+)"/g)].map((m) => m[1])).toEqual([...EXTRA_BLOCKS]);
    expect(list[1]).toBe(String(EXTRA_BLOCKS.length));
    expect(/const MAX_RUNS: usize = (\d+);/.exec(rust)![1]).toBe(String(MC_MAX_RUNS));
  });

  it("are looked up by name, and one the page does not know is unknown, not another block", () => {
    const codes = blockCodes(["torch", "marble", "water"]);
    expect([...recode(Uint8Array.from([1, 4, 2, 1, 3, 1, 0, 2, 9, 1]), codes)]).toEqual([B("torch"), 4, B("unknown"), 1, B("water"), 1, 0, 2, B("unknown"), 1]);
    expect(blockCodes(Array<string>(400).fill("stone"))).toHaveLength(256);
  });
});

describe("a world with blocks", () => {
  const S = 4;
  const names = [...MATERIALS, ...EXTRA_BLOCKS];
  const mapText = (extra: object = {}) => {
    const cells = Array.from({ length: S * S }, () => [MATERIALS.indexOf("stone"), 130]).flat();
    return JSON.stringify({ type: "map", seq: 1, region: { x0: 0, z0: 0, w: S, h: S }, cells: b64(cells), ...extra });
  };
  const stone = Array.from({ length: S * S }, () => runsOf([B("stone"), B("stone"), B("stone")]));
  const load = (extra: object, codes: Uint8Array | null = blockCodes(names)): McWorld => {
    const m = parseViewMsg(mapText(extra));
    if (m?.type !== "map") throw new Error("no map");
    return worldFromMap(m, codes);
  };

  it("holds the runs when the tile sends them, and is the world it always was when it does not", () => {
    const w = load({ blocks: b64(encodeBlocks(stone)) });
    expect(w.blocks!.runs).toHaveLength(S * S);
    expect([...w.blocks!.runs[5]!]).toEqual([B("stone"), 3]);
    expect(load({}).blocks).toBeNull();
    // a tile that sent no names said nothing of what the codes are
    expect(load({ blocks: b64(encodeBlocks(stone)) }, null).blocks).toBeNull();
  });

  it("is drawn from its top blocks when its runs cannot be read, and says why", () => {
    for (const blocks of ["!!", b64([9, 9, 9])]) {
      const m = parseViewMsg(mapText({ blocks }));
      if (m?.type !== "map") throw new Error("no map");
      expect(m.blocksError).toMatch(/map\.blocks/);
      expect(worldFromMap(m, blockCodes(names)).blocks).toBeNull();
      expect(worldFromMap(m).cells).toHaveLength(S * S * 2);
    }
  });

  it("takes a delta's columns, and names as changed only those that look different", () => {
    const w = load({ blocks: b64(encodeBlocks(stone)) });
    const delta = (seq: number, cells: number[][], blocks: number[][]) => {
      const d = parseViewMsg(JSON.stringify({ type: "delta", seq, cells, blocks }));
      if (d?.type !== "delta") throw new Error("no delta");
      const cols = new Set<number>();
      const n = applyDelta(w, d, cols);
      return { n, cols: [...cols].sort((a, b) => a - b) };
    };
    // column 5 is dug two deep; its neighbour's side now shows, so it is sent two deeper
    expect(delta(2, [[5, MATERIALS.indexOf("stone"), 128]], [[5, B("stone"), 3], [6, B("stone"), 5]])).toEqual({ n: 3, cols: [5] });
    expect([...w.blocks!.runs[6]!]).toEqual([B("stone"), 5]);
    // a door under a roof: the top block stays
    expect(delta(3, [], [[6, B("stone"), 1, B("door"), 2, B("stone"), 2]])).toEqual({ n: 1, cols: [6] });
    // a block on top of a column whose runs are the same from the top down
    expect(delta(4, [[7, MATERIALS.indexOf("stone"), 131]], [])).toEqual({ n: 1, cols: [7] });
    // an index outside the grid changes nothing
    expect(delta(5, [], [[99, B("stone"), 1]])).toEqual({ n: 0, cols: [] });
    // a world without blocks passes over them
    const bare = load({});
    expect(applyDelta(bare, { type: "delta", seq: 2, cells: [], blocks: [[1, Uint8Array.from([1, 1])]] })).toBe(0);
  });

  it.each([[["x"]], [[1, 2]], [[1, 2, 0]], [[-1, 2, 1]], [[1, 300, 1]], [[1, ...Array<number>(50).fill(1)]], [[512 * 512, 1, 1]], [7]])("refuses a delta whose column is %j", (column) => {
    expect(() => parseViewMsg(JSON.stringify({ type: "delta", seq: 2, cells: [], blocks: [column] }))).toThrow(/delta\.blocks\[0\]/);
    if (Array.isArray(column)) expect(() => decodeColumn(column, 512 * 512)).toThrow();
  });

  it("compares two columns as far down as both say", () => {
    const u = (...v: number[]) => Uint8Array.from(v);
    expect(sameBlocks(u(3, 1, 4, 2), 130, u(3, 1, 4, 5, 6, 2), 130)).toBe(true);
    expect(sameBlocks(u(3, 1, 4, 2), 130, u(3, 1, 4, 5), 131)).toBe(false);
    expect(sameBlocks(u(3, 1, 4, 2), 130, u(3, 1, 0, 1, 4, 5), 130)).toBe(false);
    expect(sameBlocks(u(3, 1, 3, 1, 4, 1), 130, u(3, 2, 4, 1), 130)).toBe(true);
    expect(sameBlocks(u(), 130, u(3, 2), 130)).toBe(false);
    expect(sameBlocks(u(), 130, u(), 130)).toBe(true);
  });

  it("is asked for beside the admission, in the same first message", () => {
    expect(JSON.parse(askForBlocks(JSON.stringify({ admit: "v1.x" })))).toEqual({ admit: "v1.x", blocks: true });
  });
});
