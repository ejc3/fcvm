// Recorded frame arrivals of the phones page (fixtures/phone-arrivals.json), the drawer's
// reports made from arrivals, and phones streaming over a link of a given rate.

import { readFileSync } from "node:fs";
import { FrameLog } from "../lag.ts";
import type { LinkReport } from "../linkbudget.ts";
import type { Quality } from "../bandwidth.ts";
import { phoneBitrate } from "../phones.ts";
import { RestartCounter } from "../stream.ts";

export interface Arrival {
  /** Local ms. */
  at: number;
  /** Scene seconds. */
  t: number;
  /** The renderer's frame number. */
  frame: number;
  keyframe: boolean;
}

interface Recorded {
  at0: number;
  k0: number;
  gaps: number[];
  steps: [number, number][];
  keys: number[];
}

/** Each stream's arrivals in a recorded run: `std2` two phones at std, `lo4` four at lo, over one link. */
export function recorded(run: "std2" | "lo4"): Arrival[][] {
  const all = JSON.parse(readFileSync(new URL("./fixtures/phone-arrivals.json", import.meta.url), "utf8")) as Record<string, Recorded[]>;
  return all[run]!.map((r) => {
    const steps = new Map(r.steps);
    const keys = new Set(r.keys);
    let at = r.at0;
    let k = r.k0;
    const out: Arrival[] = [];
    for (let i = 0; i <= r.gaps.length; i++) {
      // The page did not log frame numbers. These phones drew every slot of 1/30 s, one number each.
      out.push({ at, t: k / 60, frame: k / 2, keyframe: keys.has(i) });
      at += r.gaps[i] ?? 0;
      k += steps.get(i) ?? 2;
    }
    return out;
  });
}

/** The page's refreshes in the `lo4` run, local ms on the arrivals' clock. */
export function recordedTicks(): number[] {
  const { lo4Ticks: r } = JSON.parse(readFileSync(new URL("./fixtures/phone-arrivals.json", import.meta.url), "utf8")) as { lo4Ticks: { at0: number; gaps: number[] } };
  const out = [r.at0];
  for (const g of r.gaps) out.push(out.at(-1)! + g);
  return out;
}

/** What frames.worker.ts keeps per stream for its report, and the report. */
export class Drawer {
  private readonly streams = new Map<string, { log: FrameLog; restarts: RestartCounter; times: number[] }>();

  private of(id: string) {
    let s = this.streams.get(id);
    if (!s) this.streams.set(id, (s = { log: new FrameLog(), restarts: new RestartCounter(), times: [] }));
    return s;
  }

  opened(id: string): void {
    this.of(id).restarts.opened();
  }

  arrived(id: string, a: Arrival): void {
    const s = this.of(id);
    s.log.arrived(a.t, a.at);
    s.restarts.arrived(a);
    s.times.push(a.at);
  }

  report(at: number, bestBps?: number): LinkReport {
    const tiles: LinkReport["tiles"] = {};
    for (const [id, s] of this.streams) {
      s.times = s.times.filter((x) => x > at - 2000);
      const lag = s.log.summary();
      if (lag) tiles[id] = { arriveMs: lag.arrive, fps: s.times.length / 2, restarts: s.restarts.count };
    }
    return { at, direct: true, tiles, behindShare: 0, bestBps };
  }
}

/** Replay recorded streams from local time `from`, one report every 500 ms. */
export function replay(streams: Arrival[][], from: number, drawer: Drawer, report: (at: number) => void): void {
  const all = streams.flatMap((s, i) => s.map((a) => ({ id: `d:phone:${i + 1}`, a: { ...a, at: a.at + from } }))).sort((x, y) => x.a.at - y.a.at);
  let next = from + 500;
  for (const { id, a } of all) {
    while (a.at > next) {
      report(next);
      next += 500;
    }
    drawer.arrived(id, a);
  }
}

/** The renderer empties a stream's queue once its oldest frame has waited this long, ms. */
const QUEUE_MAX_MS = 200;
/** The page plans again this often, and a new socket gives its first frame this long after it is opened, ms. */
const PLAN_MS = 250;
const OPEN_MS = 350;

/**
 * Phones streaming at 30 frames a second over one link of `bps`, in steps of 1 ms: each
 * streamer queues its frames and drops them by the renderer's rule, the link carries the
 * streams' oldest frames side by side, and `quality` says what the page asks for.
 */
export function overLink(opts: { phones: number; bps: number; ms: number; quality: () => Quality; report: (at: number, d: Drawer) => void }): void {
  interface Queued extends Arrival {
    bits: number;
  }
  const drawer = new Drawer();
  const phones = Array.from({ length: opts.phones }, (_, i) => ({ id: `d:phone:${i + 1}`, queue: [] as Queued[], needKey: true, frame: 0, lastKey: 0 }));
  let asked = opts.quality();
  let opensAt = OPEN_MS;
  for (let ms = 1; ms <= opts.ms; ms++) {
    if (ms % PLAN_MS === 0 && opts.quality() !== asked) {
      asked = opts.quality();
      opensAt = ms + OPEN_MS;
      for (const p of phones) {
        p.queue = [];
        p.needKey = true;
        drawer.opened(p.id);
      }
    }
    if (ms % 100 === 0 || ms % 100 === 33 || ms % 100 === 67) {
      for (const p of phones) {
        p.frame++;
        if (ms < opensAt) continue;
        if (p.queue.length > 0 && ms - p.queue[0]!.at > QUEUE_MAX_MS) {
          p.queue = [];
          p.needKey = true;
          continue;
        }
        const keyframe = p.needKey || ms - p.lastKey >= 2000;
        p.needKey = false;
        if (keyframe) p.lastKey = ms;
        // constant bit rate: a keyframe is about twice a delta frame, as recorded
        p.queue.push({ at: ms, t: p.frame / 30, frame: p.frame, keyframe, bits: (phoneBitrate(asked) / 30) * (keyframe ? 2 : 1) });
      }
    }
    let left = opts.bps / 1000;
    for (let busy = phones.filter((p) => p.queue.length > 0); busy.length > 0 && left > 1; busy = phones.filter((p) => p.queue.length > 0)) {
      const share = left / busy.length;
      for (const p of busy) {
        const f = p.queue[0]!;
        const sent = Math.min(share, f.bits);
        f.bits -= sent;
        left -= sent;
        if (f.bits < 1) {
          p.queue.shift();
          drawer.arrived(p.id, { at: ms, t: f.t, frame: f.frame, keyframe: f.keyframe });
        }
      }
    }
    if (ms % 500 === 0) opts.report(ms, drawer);
  }
}
