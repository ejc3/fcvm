// The blocks of each column, as a tile sends them to a view socket that asked (fleet/PROTOCOL.md,
// "Minecraft tile"): runs of equal blocks from the column's top block down to a little below the
// lowest of it that can be seen. Whatever a socket brings is bounded here before it is kept. Pure.

/** One column's runs, top first: a block's code and how many of it, then the next. Code 0 is air. */
export type Runs = Uint8Array;

/** The most runs a column has, and the most different columns a delta or a map may bring is one a column. */
export const MC_MAX_RUNS = 24;
/** The most bytes a map's runs may take for each column of its region; the tile sends 8 at most. */
const MAX_BYTES_A_COLUMN = 16;
/** A column of the world is 256 levels here (a height is a byte). */
const MAX_LEVELS = 256;

/** `map.blocks` read: the different columns there are, and which of them each column is. */
export interface BlockTable {
  table: readonly Runs[];
  of: Uint32Array;
}

/** Why `runs` is not a column, or null. */
function wrongRuns(runs: ArrayLike<number>): string | null {
  if (runs.length % 2 !== 0 || runs.length > MC_MAX_RUNS * 2) return "is not at most 24 runs of a code and a length";
  let levels = 0;
  for (let i = 0; i < runs.length; i += 2) {
    const len = runs[i + 1]!;
    if (len < 1) return "has an empty run";
    levels += len;
  }
  return levels > MAX_LEVELS ? "is higher than the world" : null;
}

/**
 * `map.blocks`, for a region of `columns` columns: how many different columns there are, then each
 * of them (how many runs, then a code and a length each), then for every column of the region
 * which one it is. Counts and places are little-endian base 128. Throws on anything else.
 */
export function decodeBlocks(bytes: Uint8Array, columns: number): BlockTable {
  if (bytes.length > columns * MAX_BYTES_A_COLUMN + 8) throw new Error(`map.blocks holds ${bytes.length} bytes for ${columns} columns`);
  let at = 0;
  const number = (): number => {
    let v = 0;
    // three bytes hold every place there can be (MC_MAX_COLUMNS)
    for (let shift = 0; shift < 21; shift += 7) {
      if (at >= bytes.length) throw new Error("map.blocks ends early");
      const b = bytes[at++]!;
      v |= (b & 127) << shift;
      if (b < 128) return v;
    }
    throw new Error("map.blocks has a number over 21 bits");
  };
  const count = number();
  if (count < 1 || count > columns) throw new Error(`map.blocks names ${count} different columns of ${columns}`);
  const table: Runs[] = [];
  for (let i = 0; i < count; i++) {
    if (at >= bytes.length) throw new Error("map.blocks ends early");
    const n = bytes[at++]! * 2;
    if (at + n > bytes.length) throw new Error("map.blocks ends early");
    const runs = bytes.slice(at, at + n);
    const wrong = wrongRuns(runs);
    if (wrong !== null) throw new Error(`map.blocks: column ${i} of its table ${wrong}`);
    table.push(runs);
    at += n;
  }
  const of = new Uint32Array(columns);
  for (let i = 0; i < columns; i++) {
    const k = number();
    if (k >= count) throw new Error(`map.blocks: column ${i} is not in its table`);
    of[i] = k;
  }
  if (at !== bytes.length) throw new Error("map.blocks goes on after its last column");
  return { table, of };
}

/** One column of `delta.blocks`: its index, then its runs. Throws on anything else. */
export function decodeColumn(v: unknown, columns: number): [number, Runs] {
  if (!Array.isArray(v) || v.length < 1 || v.length > 1 + MC_MAX_RUNS * 2 || !v.every((x): x is number => typeof x === "number" && Number.isInteger(x) && x >= 0)) throw new Error("is not [index, code, length, ...]");
  const [i, ...rest] = v as number[];
  if (i! >= columns || rest.some((x) => x > 255)) throw new Error("is out of range");
  const wrong = wrongRuns(rest);
  if (wrong !== null) throw new Error(wrong);
  return [i!, Uint8Array.from(rest)];
}

/** `runs` with each code looked up in `codes`: a tile's own list of blocks to this page's. */
export function recode(runs: Runs, codes: Uint8Array): Runs {
  const out = runs.slice();
  for (let i = 0; i < out.length; i += 2) out[i] = codes[out[i]!]!;
  return out;
}

/** Levels the runs of a column take. */
function depth(runs: Runs): number {
  let n = 0;
  for (let i = 1; i < runs.length; i += 2) n += runs[i]!;
  return n;
}

/**
 * Whether two columns show the same blocks where both say: a tile sends a column again, a few
 * blocks deeper, when the one beside it was dug, and that is no change to the column. `ha` and
 * `hb` are the height bytes of their top blocks.
 */
export function sameBlocks(a: Runs, ha: number, b: Runs, hb: number): boolean {
  if (ha !== hb) return false;
  let left = Math.min(depth(a), depth(b));
  if (left === 0) return a.length === b.length;
  let i = 0;
  let j = 0;
  let ra = a[1]!;
  let rb = b[1]!;
  while (left > 0) {
    if (a[i] !== b[j]) return false;
    const n = Math.min(ra, rb, left);
    left -= n;
    if ((ra -= n) === 0) ra = a[(i += 2) + 1] ?? 0;
    if ((rb -= n) === 0) rb = b[(j += 2) + 1] ?? 0;
  }
  return true;
}
