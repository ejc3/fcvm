// When to draw each frame time, so that every frame stays up equally long.
//
// Drawn on the first refresh after it arrives, a frame inherits the jitter of its arrival: a
// few ms are enough to move it to the next refresh, so at 60 Hz some frames of a 30 fps stream
// stay up 50 ms and others 17. Here a frame time is drawn on a schedule instead: scene time
// plus a delay that nearly every frame arrives within.
//
// The schedule also keeps clear of the refreshes. A frame due just as a refresh happens is
// drawn on it or on the next one by chance, so the delay moves, when it has to, to have frames
// due in the middle between two refreshes.

import { CLOCK_BACK_S, SAME_T_EPS, type SyncChoice } from "./sync.ts";

/** Frame times the delay is chosen over: 3 s at 30 fps. */
export const PACE_FRAMES = 90;
/** The share of them that had arrived when they were due. */
export const PACE_SHARE = 0.95;
/** The delay is at most about this much over the median arrival, ms: a later frame is drawn late, not waited for. */
export const PACE_MAX_EXTRA_MS = 50;
/** Frame times seen before the schedule starts; until then each is drawn as it arrives. */
export const PACE_MIN_FRAMES = 15;
/** The delay may exceed what is needed by this many refreshes before it is set again. */
const SLACK_REFRESHES = 1.25;

const at = (sorted: readonly number[], share: number) => sorted[Math.min(sorted.length - 1, Math.floor(share * sorted.length))]!;

export interface PaceInput {
  /** Local ms. */
  now: number;
  /** The time between two refreshes, ms. */
  refreshMs: number;
  /** The frame time on screen, or null before the first. */
  prevT: number | null;
  /** The choice for the frames held, looking no further than maxT (chooseCommonT). */
  pick: (maxT: number) => SyncChoice;
  /** No frame time after this may be drawn yet. */
  maxT: number;
  /** Local ms from which every stream in step held its frame of the choice, or null when unknown. */
  readyMs: (c: SyncChoice) => number | null;
}

export class FramePacer {
  /** Local ms minus scene ms at which each recent frame time could first be drawn. */
  private ready: number[] = [];
  private newest = -Infinity;
  /** A frame time is due at its scene ms plus this. */
  private delay: number | null = null;

  reset(): void {
    this.ready = [];
    this.newest = -Infinity;
    this.delay = null;
  }

  /** What to draw now: the newest frame time that is due, else the one on screen. */
  choose(i: PaceInput): SyncChoice {
    const c = i.pick(i.maxT);
    if (i.prevT === null || c.T === null || c.T <= i.prevT + SAME_T_EPS) return c;
    const ready = i.readyMs(c);
    if (ready !== null) this.arrived(c.T, ready);
    const due = this.due(i.now, i.refreshMs);
    const out = c.T <= due + SAME_T_EPS ? c : i.pick(Math.min(i.maxT, Math.max(due, i.prevT)));
    if (out.T !== null && out.T > i.prevT + SAME_T_EPS) this.drawn(out.T, i.now, i.refreshMs);
    return out;
  }

  private arrived(t: number, ms: number): void {
    const late = ms - t * 1000;
    // A new scene clock (a renderer's default scene, then the coordinator's): start again.
    const last = this.ready.at(-1);
    if (last !== undefined && Math.abs(late - last) > CLOCK_BACK_S * 1000) this.reset();
    if (t <= this.newest) return;
    this.newest = t;
    this.ready.push(late);
    if (this.ready.length > PACE_FRAMES) this.ready.shift();
  }

  /** The latest scene time (seconds) due at local time `ms`. */
  private due(ms: number, refreshMs: number): number {
    if (this.ready.length < PACE_MIN_FRAMES) return Infinity;
    const s = [...this.ready].sort((a, b) => a - b);
    const need = Math.min(at(s, PACE_SHARE), at(s, 0.5) + PACE_MAX_EXTRA_MS);
    if (this.delay === null || this.delay < need || this.delay > need + SLACK_REFRESHES * refreshMs) this.delay = need + refreshMs / 2;
    return (ms - this.delay) / 1000;
  }

  /** The frame at scene time `t` is first drawn at `ms`: keep the next ones due between refreshes. */
  private drawn(t: number, ms: number, refreshMs: number): void {
    if (this.delay === null) return;
    const after = ms - (t * 1000 + this.delay);
    if (after >= 0 && after < refreshMs && Math.abs(after - refreshMs / 2) > refreshMs / 4) this.delay += after - refreshMs / 2;
  }
}
