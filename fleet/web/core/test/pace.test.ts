import { describe, expect, it } from "vitest";
import { FrameLog } from "../lag.ts";
import { FramePacer } from "../pace.ts";
import { chooseCommonT, holdFrame, type SyncChoice } from "../sync.ts";
import { recorded, recordedTicks, type Arrival } from "./arrivals.ts";

/** Decoding took about this long in the recorded run, ms. */
const DECODE_MS = 2;

interface Shown {
  ms: number;
  t: number;
}

/** What the drawer puts on screen at each refresh, from each stream's arrivals. */
function draws(streams: Arrival[][], ticks: readonly number[], pacer: FramePacer | null, refreshMs = 1000 / 60): Shown[] {
  const held = streams.map((_, i) => ({ id: `d:phone:${i + 1}`, frames: [] as { t: number }[], log: new FrameLog(), next: 0 }));
  let prevT: number | null = null;
  const shown: Shown[] = [];
  for (const now of ticks) {
    held.forEach((h, i) => {
      for (let a = streams[i]![h.next]; a && a.at + DECODE_MS <= now; a = streams[i]![++h.next]) {
        h.log.arrived(a.t, a.at);
        h.log.decoded(a.t, a.at + DECODE_MS);
        holdFrame(h.frames, { t: a.t }, () => false);
      }
    });
    const buffers = held.map((h) => ({ id: h.id, ts: h.frames.map((f) => f.t) }));
    const pick = (maxT: number) => chooseCommonT(buffers, prevT, undefined, maxT);
    const c: SyncChoice = pacer
      ? pacer.choose({
          now,
          refreshMs,
          prevT,
          maxT: Infinity,
          pick,
          readyMs: (x) => Math.max(...held.map((h) => h.log.decodedAt(x.T!) ?? -Infinity)),
        })
      : pick(Infinity);
    if (c.T !== null && c.T !== prevT) shown.push({ ms: now, t: c.T });
    prevT = c.T;
  }
  return shown;
}

/** Past the first seconds: how unevenly frames were held, and how long after their scene time they were drawn. */
function measure(shown: Shown[]): { p90: number; uneven: number; lateness: number; frames: number } {
  const s = shown.filter((x) => x.ms > 3000);
  const err = s.slice(1).map((b, i) => Math.abs(b.ms - s[i]!.ms - 1000 * (b.t - s[i]!.t))).sort((a, b) => a - b);
  return {
    p90: err[Math.floor(0.9 * err.length)]!,
    uneven: err.filter((e) => e > 8).length / err.length,
    lateness: s.reduce((sum, x) => sum + x.ms - x.t * 1000, 0) / s.length,
    frames: s.length,
  };
}

describe("FramePacer", () => {
  it("holds the recorded run's frames evenly: p90 of |hold - scene advance| from 17 ms to under 2", () => {
    const before = measure(draws(recorded("lo4"), recordedTicks(), null));
    const after = measure(draws(recorded("lo4"), recordedTicks(), new FramePacer()));
    console.log(`arrival: p90 ${before.p90.toFixed(1)} ms, ${(100 * before.uneven).toFixed(1)} percent uneven; paced: ${after.p90.toFixed(1)} ms, ${(100 * after.uneven).toFixed(1)} percent, drawn ${(after.lateness - before.lateness).toFixed(1)} ms later`);
    // the page measured 17.0 ms in that run
    expect(before.p90).toBeGreaterThan(16);
    expect(before.uneven).toBeGreaterThan(0.2);
    expect(after.p90).toBeLessThan(2);
    expect(after.uneven).toBeLessThan(0.03);
    // no frame is given up for it, and it costs about a refresh
    expect(after.frames).toBeGreaterThanOrEqual(before.frames);
    expect(after.lateness - before.lateness).toBeLessThan(20);
  });

  it("does so wherever the display's refreshes fall between the frames, at 60, 59.94 and 120 Hz", () => {
    for (const hz of [60, 59.94, 120]) {
      const r = 1000 / hz;
      for (let phase = 0; phase < 16; phase += 2) {
        const ticks = Array.from({ length: Math.floor(30_000 / r) }, (_, n) => phase + n * r);
        const m = measure(draws(recorded("lo4"), ticks, new FramePacer(), r));
        expect(m.p90, `${hz} Hz, phase ${phase}`).toBeLessThan(2);
        expect(m.uneven, `${hz} Hz, phase ${phase}`).toBeLessThan(0.05);
      }
    }
  });

  const even = (n: number, from = 0, late = 20, k0 = 0): Arrival[] => Array.from({ length: n }, (_, i) => ({ at: from + (i * 1000) / 30 + late, t: (k0 + i) / 30, frame: i, keyframe: i === 0 }));
  const ticksTo = (ms: number) => Array.from({ length: Math.floor((ms * 60) / 1000) }, (_, n) => (n * 1000) / 60 + 3);

  it("draws a frame that comes after it was due at the next refresh", () => {
    const s = even(200);
    s[150]!.at += 90;
    const shown = draws([s], ticksTo(6500), new FramePacer());
    // it or a newer one that came with it
    const next = shown.find((f) => f.t >= s[150]!.t)!;
    expect(next.ms).toBeGreaterThanOrEqual(s[150]!.at);
    expect(next.ms - (s[150]!.at + DECODE_MS)).toBeLessThanOrEqual(1000 / 60 + 0.1);
  });

  it("goes on when the scene clock jumps: a new clock's frames are not held to the old delay", () => {
    const first = even(100);
    const jumped = even(100, (100 * 1000) / 30, 20, 1_000_000);
    const shown = draws([[...first, ...jumped]], ticksTo(6500), new FramePacer());
    const after = shown.filter((x) => x.t > 1000);
    expect(after.length).toBeGreaterThan(80);
    expect(after[0]!.ms - (100 * 1000) / 30).toBeLessThan(60);
  });

  it("follows a link that gets slower and faster again, and is never far behind it", () => {
    const s = even(600);
    for (let i = 200; i < 400; i++) s[i]!.at += 120;
    const shown = draws([s], ticksTo(20_000), new FramePacer());
    const lateness = (from: number, to: number) => shown.filter((x) => x.ms > from && x.ms < to).map((x) => x.ms - x.t * 1000);
    expect(Math.max(...lateness(9_000, 13_000))).toBeLessThan(120 + 20 + 50 + 34);
    expect(Math.max(...lateness(17_000, 20_000))).toBeLessThan(20 + 50);
  });
});
