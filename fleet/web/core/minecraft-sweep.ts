// Minecraft mode with a field: each cell is a picture of its server's own world from above. The
// page reads them in turn, a few view sockets at a time (app/_wall/minecraft-sweep.ts opens
// them), and these are the rules: whose turn it is, how often, and which launch a picture is of.
// Pure.

import type { FieldCell } from "./minecraft-field.ts";

/**
 * The most view sockets the sweep has open at once, beside the 3D tiles' own. Measured on a host
 * of 128 servers over the internet: 8 at once read 96 worlds in 2.6 s and none failed; 32 at once
 * took 10.2 s and 3 failed. Over IPv4, where every server is one address, 8 at once took 2.0 s and
 * 3 at once 5.3 s.
 */
export const SWEEP_SOCKETS = 8;
/** Of those, the most that may be reading servers whose last read failed: many silent ones do not take every socket. */
export const SWEEP_RETRIES = 2;
/** Once every server has a picture, each is read again about this often. */
export const SWEEP_ROUND_MS = 60_000;
/**
 * Pictures are read again no closer together than this, in a field too large for SWEEP_ROUND_MS. A
 * server with no picture of its present launch is not held back: it is read as soon as a socket is
 * free, unless the read before it failed, so a host that refuses is not asked in a tight loop.
 */
export const SWEEP_MIN_GAP_MS = 250;
/** A read that has not brought the map in this long is given up; the server's next turn tries again. */
export const SWEEP_READ_MS = 5000;
/** A server up for less than this just came back from a reset or a fork, whether or not the page had read it before. */
const JUST_BACK_S = 15;
/** A row gives a server's age in whole seconds: a picture this much older than the launch can still be of it. */
const AGE_SLACK_MS = 2000;

/** How long a server is left alone after `failed` reads of it failed in a row: twice as long each time, up to a round. */
export function retryAfterMs(failed: number): number {
  return failed === 0 ? 0 : Math.min(SWEEP_ROUND_MS, SWEEP_READ_MS * 2 ** (failed - 1));
}

/** What the page knows of one server's picture. */
export interface PictureState {
  /** When its map was read (local ms); null before one was. */
  at: number | null;
  /** When it was last asked for, read or not. */
  tried: number;
  /** Reads of it that failed in a row, up to the last one. */
  failed: number;
}

/** Whether a picture read at `at` shows the server's present launch: a reset or a fork makes the one before it another world's. */
export function pictureIsCurrent(c: FieldCell, at: number | null, now: number): boolean {
  if (at === null) return false;
  return c.ageS === null || at >= now - c.ageS * 1000 - AGE_SLACK_MS;
}

export interface SweepTurn {
  /** The server (by number) to read next. */
  n: number;
  /** When its read may start. */
  at: number;
}

/**
 * Whose turn it is: a server that came back from a reset or a fork since its picture was read,
 * or a moment ago, then one with no picture, then the one whose picture is oldest. `skip` are the servers being
 * read and those in the 3D tiles, whose worlds are here already. `last` is when the last read
 * began, and `refused` whether the last read to end failed.
 */
export function nextRead(cells: readonly FieldCell[], pictures: ReadonlyMap<number, PictureState>, skip: ReadonlySet<number>, last: number, now: number, refused = false): SweepTurn | null {
  let retries = 0;
  for (const n of skip) if ((pictures.get(n)?.failed ?? 0) > 0) retries++;
  let best: { n: number; rank: number; tried: number } | null = null;
  for (const c of cells) {
    if (c.phase !== "running" || skip.has(c.n)) continue;
    const p = pictures.get(c.n);
    const at = p?.at ?? null;
    const rank = pictureIsCurrent(c, at, now) ? 2 : at !== null || (c.ageS !== null && c.ageS < JUST_BACK_S) ? 0 : 1;
    const tried = p?.tried ?? 0;
    // one that could not be read waits, longer each time, while the others are read
    const failed = p?.failed ?? 0;
    if (failed > 0 && (retries >= SWEEP_RETRIES || now - tried < retryAfterMs(failed))) continue;
    if (best === null || rank < best.rank || (rank === best.rank && tried < best.tried)) best = { n: c.n, rank, tried };
  }
  if (best === null) return null;
  return { n: best.n, at: best.rank < 2 ? (refused ? last + SWEEP_MIN_GAP_MS : now) : last + Math.max(SWEEP_MIN_GAP_MS, SWEEP_ROUND_MS / cells.length) };
}

/** How old a cell's picture is, as its readout says it (it is never called live), and how many columns of that world are not the starting world's, once that is known. */
export function pictureText(p: { ageMs: number; changed: number | null } | null): string {
  if (p === null) return "picture not read yet";
  const age = `picture ${Math.max(1, Math.round(p.ageMs / 1000))} s old`;
  return p.changed === null ? age : `${age}, ${p.changed} column${p.changed === 1 ? "" : "s"} changed`;
}
