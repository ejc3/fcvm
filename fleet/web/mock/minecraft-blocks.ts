// The writing side of `map.blocks` (core/minecraft-blocks.ts reads it), as fleet/minecraft/src/blocks.rs
// writes it: for the mock's tiles and for the tests.

import type { Runs } from "../core/minecraft-blocks.ts";

function put(out: number[], v: number): void {
  for (; v >= 128; v >>>= 7) out.push((v & 127) | 128);
  out.push(v);
}

/** Every column's runs as `map.blocks` carries them before base64: the different columns, the commonest first, then which one each column is. */
export function encodeBlocks(columns: readonly Runs[]): Uint8Array {
  const seen = new Map<string, { runs: Runs; n: number; at: number }>();
  const of = columns.map((runs) => {
    const key = runs.join();
    let e = seen.get(key);
    if (!e) seen.set(key, (e = { runs, n: 0, at: 0 }));
    e.n++;
    return e;
  });
  const table = [...seen.values()].sort((a, b) => b.n - a.n);
  const out: number[] = [];
  put(out, table.length);
  table.forEach((e, i) => {
    e.at = i;
    out.push(e.runs.length / 2, ...e.runs);
  });
  for (const e of of) put(out, e.at);
  return Uint8Array.from(out);
}

/** The runs of a column given as block codes from its top down; air at its end is left out. */
export function runsOf(codes: readonly number[]): Runs {
  const out: number[] = [];
  for (const c of codes) {
    if (out.length > 0 && out.at(-2) === c && out.at(-1)! < 255) out[out.length - 1]!++;
    else out.push(c, 1);
  }
  while (out.length > 0 && out.at(-2) === 0) out.length -= 2;
  return Uint8Array.from(out);
}
