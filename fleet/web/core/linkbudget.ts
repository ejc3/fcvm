// The direct streams' bandwidth budget, from what this viewer's link carries. The wall
// starts every viewer at BANDWIDTH_BUDGET_BPS (bandwidth.ts). Where that holds it under
// std (a 3460 x 1946 wall of 16 tiles needs 139 Mbit/s at std and 78 at mid), a link that
// carries more should get std: each tile's picture keeps more of its texture. The phones
// start at the lowest rung, and so at lo.
//
// The only measure of a link is the streams themselves. Once they have arrived on time for
// a while (upAfterMs), the budget steps up a rung. The page then asks for what that rung
// allows. If the link cannot carry it, frames queue, and that shows in two ways:
//
// - Restarts. The renderer empties a stream's queue once a frame has waited 200 ms in it and
//   starts the stream again at a keyframe (stream.ts, RestartCounter). This is the evidence at
//   and below the policy's fixed budget, and for the phones on every rung. Two 720 x 1280 phones at
//   std over a link of 28 Mbit/s restarted 161 times in 60 s, and four at lo over the same link
//   never did, while the streams' median lateness, 136 and 175 ms, sat on both sides of LATE_MS.
// - Lateness. Each tile's arrival time (local time minus scene time, lag.ts) grows over the
//   lowest this tile has shown, and tiles fall behind the common time. Two such reports in a
//   row count, on the rungs above the one the page started at.
//
// Either steps the budget back down. The rung that failed is not tried again for HOLD_MS,
// doubling on each failure up to HOLD_MAX_MS.
//
// A frame rate under STREAM_FPS is not evidence: a phone whose app is slow has one on any
// link. Nor is one stream's trouble while the others are well: more than half must have it.

import { BANDWIDTH_BUDGET_BPS } from "./bandwidth.ts";

/** The budget's rungs, bits per second. The first is the wall's fixed budget. */
export const LINK_RUNGS_BPS = [BANDWIDTH_BUDGET_BPS, 160_000_000, 320_000_000] as const;
/**
 * The rungs under it, for a link that does not carry the fixed budget. The highest is what the
 * 16-tile wall needs at lo (43 Mbit/s) with room: a link that carries lo but not mid keeps its heights.
 * The phones' rungs leave the top one out.
 */
export const LOW_RUNGS_BPS = [10_000_000, 20_000_000, 40_000_000, 56_000_000] as const;
const WALL_RUNGS_BPS: readonly number[] = [...LOW_RUNGS_BPS, ...LINK_RUNGS_BPS];
/** The phones' fixed budget: four streams at std, 20 Mbit/s each. */
const PHONES_FIXED_BPS = 80_000_000;
/** Without the wall's step between lo and mid: every count of phones asks the same at 56 as at 40 Mbit/s. */
const PHONES_RUNGS_BPS: readonly number[] = [...LOW_RUNGS_BPS.slice(0, -1), PHONES_FIXED_BPS, ...LINK_RUNGS_BPS.slice(1)];

export interface LinkPolicy {
  /** What the budget steps through, ascending. */
  rungs: readonly number[];
  startBps: number;
  /** The rung at and below which only restarts step the budget down. */
  fixedBps: number;
  /** On time this long before trying the next rung. */
  upAfterMs: number;
  /**
   * The streams are apps of their own (phones), not one picture's tiles: one of them behind the
   * others is that app's doing, so it says nothing about the link and holds nobody back.
   */
  apart: boolean;
}

/** On time this long before the wall tries the next rung. */
export const UP_AFTER_MS = 10_000;
/**
 * The same for the phones. They start at the lowest rung and four of them need three steps to
 * reach std, so they climb faster; a step the link does not carry costs the same either way.
 */
export const PHONES_UP_AFTER_MS = 5_000;
export const WALL_LINK: LinkPolicy = { rungs: WALL_RUNGS_BPS, startBps: BANDWIDTH_BUDGET_BPS, fixedBps: BANDWIDTH_BUDGET_BPS, upAfterMs: UP_AFTER_MS, apart: false };
export const PHONES_LINK: LinkPolicy = { rungs: PHONES_RUNGS_BPS, startBps: LOW_RUNGS_BPS[0], fixedBps: PHONES_FIXED_BPS, upAfterMs: PHONES_UP_AFTER_MS, apart: true };
/**
 * A stream restarted twice within this long is one the link does not carry. For the first
 * RESTART_WINDOW_MS on a new rung one restart is enough: a step that fails must end in a
 * second or two, and at 40 Mbit/s asked of a link of 28 each restart is 0.8 s from the last.
 */
export const RESTART_WINDOW_MS = 10_000;
/**
 * Restarts reported this soon after a step down are not counted: the page takes a moment to
 * ask for less, and until then the streams are still the ones that did not fit.
 */
export const SETTLE_MS = 1_000;
/** A rung that failed is not tried again for this long, doubling per failure. */
export const HOLD_MS = 60_000;
export const HOLD_MAX_MS = 600_000;
/** Queueing over a tile's lowest arrival time that counts as on time, and as late. */
export const ON_TIME_MS = 60;
export const LATE_MS = 150;
/**
 * An arrival time this far from a tile's lowest is a new scene clock (a renderer that
 * streamed its default scene before the coordinator's moves every arrival time by the
 * scene's epoch), not queueing: the lowest starts again.
 */
export const CLOCK_JUMP_MS = 5_000;
/** A tile decoding fewer frames per second than this is not delivering. */
export const MIN_FPS = 5;
/** Share of drawn tiles behind the common time that counts as on time, and as late. */
export const BEHIND_OK = 0.1;
export const BEHIND_LATE = 0.25;

export interface LinkReport {
  /** Local Unix ms of the report. */
  at: number;
  /** The direct streams are what the page shows; any other mode says nothing about the link. */
  direct: boolean;
  /**
   * Per tile: the p50 of local arrival time minus scene time, ms (lag.ts), and the frames
   * per second it decoded lately. A tile under MIN_FPS is not delivering, and its p50 is of
   * frames that arrived before it stalled, so it is no evidence. `restarts` counts the
   * stream's restarts since it was opened (stream.ts, RestartCounter).
   */
  tiles: Record<string, { arriveMs: number; fps: number; restarts?: number }>;
  /** Drawn tiles behind the common time over drawn tiles, or null when none is drawn. */
  behindShare: number | null;
  /**
   * What the page would ask for with every stream at its best, bits per second. No rung above
   * the first that covers it is tried, and a step down starts from that one, so each step
   * changes what is asked. Absent on the wall, which can always use more.
   */
  bestBps?: number;
}

export class LinkBudget {
  private readonly policy: LinkPolicy;
  /** The rung of the policy's fixed budget. */
  private readonly fixed: number;
  /** Lateness steps the budget down above this rung, the one it started at. */
  private readonly start: number;
  private rung: number;
  private readonly lowest = new Map<string, number>();
  private onTimeSince: number | null = null;
  private late = 0;
  private holdUntil = new Map<number, number>();
  private holdMs = HOLD_MS;
  /** Per tile, its restart count as last reported, and when the recent ones were reported. */
  private readonly restarts = new Map<string, { count: number; at: number[] }>();
  private steppedUpAt = -Infinity;
  private steppedDownAt = -Infinity;

  constructor(policy: LinkPolicy = WALL_LINK) {
    this.policy = policy;
    this.fixed = policy.rungs.indexOf(policy.fixedBps);
    if (this.fixed < 0) throw new Error(`no rung of ${policy.fixedBps} bits per second`);
    this.start = policy.rungs.indexOf(policy.startBps);
    if (this.start < 0) throw new Error(`no rung of ${policy.startBps} bits per second`);
    this.rung = this.start;
  }

  get budgetBps(): number {
    return this.policy.rungs[this.rung]!;
  }

  /** The first rung that covers everything the page could ask for. */
  private enough(r: LinkReport): number {
    const i = r.bestBps === undefined ? -1 : this.policy.rungs.findIndex((bps) => bps >= r.bestBps!);
    return i < 0 ? this.policy.rungs.length - 1 : i;
  }

  private stepDown(r: LinkReport): void {
    const failed = Math.min(this.rung, this.enough(r));
    this.late = 0;
    this.onTimeSince = null;
    if (failed === 0) return;
    this.holdUntil.set(failed, r.at + this.holdMs);
    this.holdMs = Math.min(HOLD_MAX_MS, this.holdMs * 2);
    this.rung = failed - 1;
    this.steppedDownAt = r.at;
    this.forgetRestarts();
  }

  /** Restarts are evidence about the rung they happened on, not the next one. */
  private forgetRestarts(): void {
    for (const x of this.restarts.values()) x.at = [];
  }

  /** Whether more than half of the streams restarted lately, more often than a passing stall makes them. */
  private restarting(r: LinkReport): boolean {
    const need = r.at - this.steppedUpAt <= RESTART_WINDOW_MS ? 1 : 2;
    let streams = 0;
    let hit = 0;
    for (const [id, t] of Object.entries(r.tiles)) {
      const count = t.restarts ?? 0;
      const x = this.restarts.get(id) ?? { count, at: [] };
      this.restarts.set(id, x);
      // a count that went down is a stream opened again
      const more = count >= x.count ? count - x.count : count;
      x.count = count;
      if (r.at - this.steppedDownAt >= SETTLE_MS) for (let i = 0; i < more; i++) x.at.push(r.at);
      x.at = x.at.filter((at) => r.at - at < RESTART_WINDOW_MS);
      if (!(t.fps >= MIN_FPS) && x.at.length === 0) continue;
      streams++;
      if (x.at.length >= need) hit++;
    }
    return hit * 2 > streams;
  }

  /** Feed one drawer report; returns the budget to plan with. */
  observe(r: LinkReport): number {
    if (!r.direct) {
      this.onTimeSince = null;
      this.late = 0;
      return this.budgetBps;
    }
    if (this.restarting(r) && (this.policy.apart || this.rung <= this.fixed)) {
      this.stepDown(r);
      return this.budgetBps;
    }
    const queued: number[] = [];
    for (const [id, t] of Object.entries(r.tiles)) {
      if (!(t.fps >= MIN_FPS)) continue;
      const a = t.arriveMs;
      const prev = this.lowest.get(id);
      const low = prev === undefined || Math.abs(a - prev) > CLOCK_JUMP_MS ? a : Math.min(prev, a);
      this.lowest.set(id, low);
      queued.push(a - low);
    }
    if (queued.length === 0) {
      // no stream delivering (a suspended tab, a reconnect, a stall): no evidence either way
      this.onTimeSince = null;
      this.late = 0;
      return this.budgetBps;
    }
    queued.sort((a, b) => a - b);
    // Of two phones, the earlier one: the later may be late on its own account.
    const q = queued[Math.floor((queued.length - (this.policy.apart ? 1 : 0)) / 2)]!;
    const behind = this.policy.apart ? 0 : (r.behindShare ?? 0);
    if (q > LATE_MS || behind > BEHIND_LATE) {
      this.onTimeSince = null;
      this.late++;
      if (this.late >= 2 && this.rung > this.start) this.stepDown(r);
      return this.budgetBps;
    }
    this.late = 0;
    if (q > ON_TIME_MS || behind > BEHIND_OK) {
      this.onTimeSince = null;
      return this.budgetBps;
    }
    this.onTimeSince ??= r.at;
    const next = this.rung + 1;
    if (next <= this.enough(r) && r.at - this.onTimeSince >= this.policy.upAfterMs && r.at >= (this.holdUntil.get(next) ?? 0)) {
      this.rung = next;
      this.onTimeSince = r.at;
      this.steppedUpAt = r.at;
      this.forgetRestarts();
    }
    return this.budgetBps;
  }
}
