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

/** Where server `n` comes among those never read: neighbours far apart, so a run of servers that cannot be read (one host's) does not come first. */
const spread = (n: number) => Math.imul(n, 0x9e3779b1) >>> 0;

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
  /** Its last read failed. */
  retry: boolean;
}

/** What the page knows of a server's picture once `turn`'s read of it has begun: what is not a retry starts the count of failures over, since those before it were of an earlier launch. */
export function readBegun<P extends PictureState>(p: P, turn: SweepTurn, now: number): P {
  return { ...p, tried: now, failed: turn.retry ? p.failed : 0 };
}

/** What the sweep has open and when it last did something, as nextRead needs it. */
export interface SweepNow {
  /** The servers being read, and those in the 3D tiles, whose worlds are here already. */
  reading: ReadonlySet<number>;
  held: ReadonlySet<number>;
  /** When the last read that was not a retry began, and when the last of any kind did. */
  last: number;
  began: number;
  /** When a read last failed, and when one last brought its map. */
  failedAt: number;
  readAt: number;
}

/**
 * Whose turn it is: a server that came back from a reset or a fork since its picture was read,
 * or a moment ago, then one with no picture, then the one whose picture is oldest. A server whose
 * last read failed has a turn when none of the others is due, or when it has waited twice its
 * time, so the others are read again as often as if they were alone. Their first pictures do
 * wait for servers nobody knows to be silent yet: each of those holds a socket for SWEEP_READ_MS once.
 */
export function nextRead(cells: readonly FieldCell[], pictures: ReadonlyMap<number, PictureState>, sweep: SweepNow, now: number): SweepTurn | null {
  // reads that have failed since the server's present launch: a reset or a fork starts over (its age is in whole seconds)
  const failedOf = (c: FieldCell, p: PictureState | undefined) => (p === undefined || (c.ageS !== null && p.tried < now - (c.ageS + 1) * 1000) ? 0 : p.failed);
  let retries = 0;
  for (const n of sweep.reading) if ((pictures.get(n)?.failed ?? 0) > 0) retries++;
  type Best = { n: number; rank: number; tried: number; order: number } | null;
  let best = null as Best;
  let again = null as Best;
  let overdue = false;
  for (const c of cells) {
    if (c.phase !== "running" || sweep.reading.has(c.n) || sweep.held.has(c.n)) continue;
    const p = pictures.get(c.n);
    const at = p?.at ?? null;
    const rank = pictureIsCurrent(c, at, now) ? 2 : at !== null || (c.ageS !== null && c.ageS < JUST_BACK_S) ? 0 : 1;
    const tried = p?.tried ?? 0;
    const failed = failedOf(c, p);
    const order = spread(c.n);
    if (failed > 0 && (retries >= SWEEP_RETRIES || now - tried < retryAfterMs(failed))) continue;
    if (failed > 0 && now - tried >= 2 * retryAfterMs(failed)) overdue = true;
    const over = failed > 0 ? again : best;
    if (over !== null && (rank - over.rank || tried - over.tried || order - over.order) >= 0) continue;
    if (failed > 0) again = { n: c.n, rank, tried, order };
    else best = { n: c.n, rank, tried, order };
  }
  // just after a failed read the retries keep apart, and so do the first reads while none brings its map, so a host that refuses is not asked in a tight loop
  const soon = now - sweep.failedAt < 2 * SWEEP_MIN_GAP_MS ? Math.max(now, sweep.failedAt + SWEEP_MIN_GAP_MS, sweep.began + SWEEP_MIN_GAP_MS) : now;
  const first = now - sweep.readAt < 1000 ? now : soon;
  const turn = best === null ? null : { n: best.n, at: best.rank < 2 ? first : sweep.last + Math.max(SWEEP_MIN_GAP_MS, SWEEP_ROUND_MS / cells.length), retry: false };
  if (again === null || (turn !== null && turn.at <= now && !(overdue && soon <= now))) return turn;
  if (overdue && soon <= now) return { n: again.n, at: soon, retry: true };
  return turn !== null && turn.at <= soon ? turn : { n: again.n, at: soon, retry: true };
}

/** How old a cell's picture is, as its readout says it (it is never called live), and how many columns of that world are not the starting world's, once that is known. */
export function pictureText(p: { ageMs: number; changed: number | null } | null): string {
  if (p === null) return "picture not read yet";
  const age = `picture ${Math.max(1, Math.round(p.ageMs / 1000))} s old`;
  return p.changed === null ? age : `${age}, ${p.changed} column${p.changed === 1 ? "" : "s"} changed`;
}
