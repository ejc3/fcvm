import { describe, expect, it } from "vitest";
import { HOLD_MS, LINK_RUNGS_BPS, LinkBudget, LOW_RUNGS_BPS, PHONES_LINK, PHONES_UP_AFTER_MS, RESTART_WINDOW_MS, UP_AFTER_MS } from "../linkbudget.ts";
import { mockLayout } from "../../mock/layout.ts";
import { BANDWIDTH_BUDGET_BPS, fitBandwidth } from "../bandwidth.ts";
import { streamHeightFor, tileAspectOf } from "../layout.ts";
import { phoneBitrate, phonesQuality } from "../phones.ts";
import { Drawer, overLink, recorded, replay } from "./arrivals.ts";

const tiles = (arrive: number, fps = 30) => Object.fromEntries(Array.from({ length: 16 }, (_, k) => [`t${k}`, { arriveMs: arrive + k, fps }]));
const report = (at: number, arrive: number, behindShare = 0, direct = true, fps = 30) => ({ at, direct, tiles: tiles(arrive, fps), behindShare });

// Reports every 500 ms, as the drawer sends them; returns the budget after the last.
function run(b: LinkBudget, from: number, to: number, arrive: (at: number) => number, behind = 0): number {
  let bps = b.budgetBps;
  for (let at = from; at <= to; at += 500) bps = b.observe(report(at, arrive(at), behind));
  return bps;
}

describe("LinkBudget", () => {
  it("starts at the page's fixed budget", () => {
    expect(new LinkBudget().budgetBps).toBe(BANDWIDTH_BUDGET_BPS);
  });

  it("refuses a policy whose rungs lack its fixed budget", () => {
    const rungs = LOW_RUNGS_BPS;
    expect(() => new LinkBudget({ ...PHONES_LINK, rungs, startBps: rungs[0] })).toThrow(`no rung of ${PHONES_LINK.fixedBps} bits per second`);
  });

  it("steps up a rung after UP_AFTER_MS on time, and on to the top", () => {
    const b = new LinkBudget();
    expect(run(b, 0, UP_AFTER_MS - 500, () => 80)).toBe(LINK_RUNGS_BPS[0]);
    expect(run(b, UP_AFTER_MS, UP_AFTER_MS, () => 80)).toBe(LINK_RUNGS_BPS[1]);
    expect(run(b, UP_AFTER_MS + 500, 2 * UP_AFTER_MS + 500, () => 80)).toBe(LINK_RUNGS_BPS[2]);
    expect(run(b, 2 * UP_AFTER_MS + 1000, 10 * UP_AFTER_MS, () => 80)).toBe(LINK_RUNGS_BPS[2]);
  });

  it("steps back down when frames queue, and holds that rung off", () => {
    const b = new LinkBudget();
    run(b, 0, UP_AFTER_MS, () => 80);
    expect(b.budgetBps).toBe(LINK_RUNGS_BPS[1]);
    // the link cannot carry the higher rung: arrival times grow 400 ms over the lowest
    const t0 = UP_AFTER_MS + 500;
    expect(b.observe(report(t0, 480))).toBe(LINK_RUNGS_BPS[1]);
    expect(b.observe(report(t0 + 500, 480))).toBe(LINK_RUNGS_BPS[0]);
    // on time again, but the failed rung waits HOLD_MS
    expect(run(b, t0 + 1000, t0 + HOLD_MS - 500, () => 80)).toBe(LINK_RUNGS_BPS[0]);
    expect(run(b, t0 + HOLD_MS, t0 + HOLD_MS + 500, () => 80)).toBe(LINK_RUNGS_BPS[1]);
  });

  it("does not step up while tiles fall behind, and steps down when many do", () => {
    const b = new LinkBudget();
    expect(run(b, 0, 3 * UP_AFTER_MS, () => 80, 0.15)).toBe(LINK_RUNGS_BPS[0]);
    run(b, 3 * UP_AFTER_MS + 500, 4 * UP_AFTER_MS + 500, () => 80);
    expect(b.budgetBps).toBe(LINK_RUNGS_BPS[1]);
    expect(run(b, 5 * UP_AFTER_MS, 5 * UP_AFTER_MS + 500, () => 80, 0.5)).toBe(LINK_RUNGS_BPS[0]);
  });

  it("starts a tile's lowest arrival again when its scene clock changes", () => {
    // A renderer streams its default scene before the coordinator's, whose epoch moves
    // every arrival time (local time minus scene time) by the epoch.
    const b = new LinkBudget();
    for (let at = 0; at < 2000; at += 500) b.observe(report(at, 40));
    const epoch = 1_760_000_000_000;
    expect(run(b, 2000, 2000 + UP_AFTER_MS + 500, () => epoch + 80)).toBe(LINK_RUNGS_BPS[1]);
  });

  it("does not count a stretch with no streams reporting as on time, or join late reports across it", () => {
    const b = new LinkBudget();
    const empty = (at: number) => b.observe({ at, direct: true, tiles: {}, behindShare: null });
    b.observe(report(0, 80));
    for (let at = 500; at < 60_000; at += 500) empty(at);
    expect(b.observe(report(60_000, 80))).toBe(LINK_RUNGS_BPS[0]);
    expect(run(b, 60_500, 60_000 + UP_AFTER_MS - 500, () => 80)).toBe(LINK_RUNGS_BPS[0]);
    expect(run(b, 60_000 + UP_AFTER_MS, 60_000 + UP_AFTER_MS, () => 80)).toBe(LINK_RUNGS_BPS[1]);
    // one late report, an outage, one late report: not two in a row
    const t = 60_000 + UP_AFTER_MS + 500;
    b.observe(report(t, 480));
    empty(t + 500);
    expect(b.observe(report(t + 1000, 480))).toBe(LINK_RUNGS_BPS[1]);
  });

  it("does not count stalled streams, whose last arrival times stay on file, as on time", () => {
    const b = new LinkBudget();
    b.observe(report(0, 80));
    // every tile stalls together: no frames, the held p50s unchanged, none behind the others
    for (let at = 500; at <= 3 * UP_AFTER_MS; at += 500) b.observe(report(at, 80, 0, true, 0));
    expect(b.budgetBps).toBe(LINK_RUNGS_BPS[0]);
  });

  it("learns nothing outside direct mode", () => {
    const b = new LinkBudget();
    for (let at = 0; at <= 3 * UP_AFTER_MS; at += 500) b.observe(report(at, 80, 0, false));
    expect(b.budgetBps).toBe(LINK_RUNGS_BPS[0]);
  });

  it("opens the owner's 16-tile wall at 3460 x 1946 at mid, and streams it at std on the second rung", () => {
    const aspect = 16 / 9;
    const asks = [];
    for (let k = 0; k < 16; k++) {
      const rect = { x: (k % 4) / 4, y: Math.floor(k / 4) / 4, w: 0.25, h: 0.25 };
      asks.push({ id: `t${k}`, rect, height: streamHeightFor(1946 / 4, tileAspectOf(rect, aspect)), keep: false });
    }
    const first = fitBandwidth(asks, aspect, LINK_RUNGS_BPS[0]);
    expect(asks.map((a) => first.quality.get(a.id))).toEqual(Array(16).fill("mid"));
    expect(first.heights.get("t0")).toBe(432);
    expect(first.bps).toBeGreaterThan(70_000_000);
    expect(first.bps).toBeLessThanOrEqual(LINK_RUNGS_BPS[0]);
    const up = fitBandwidth(asks, aspect, LINK_RUNGS_BPS[1]);
    expect(asks.map((a) => up.quality.get(a.id))).toEqual(Array(16).fill("std"));
    expect(up.heights.get("t0")).toBe(432);
  });

  it("opens a wall of 12 to 16 tiles at mid in every large window, whatever the tiling", () => {
    const aspect = 16 / 9;
    const opened: Record<string, string[]> = {};
    for (const [w, h] of [[3840, 2160], [3460, 1946], [3456, 1992], [3024, 1700], [2560, 1440]] as const) {
      for (const [fcvm, ec2] of [[6, 6], [6, 8], [7, 8], [8, 8]] as const) {
        const m = mockLayout([{ host: "a", gpus: fcvm }], ec2, aspect);
        const asks = [...m.hosts.flatMap((x) => x.rects), ...m.ec2].map((rect, k) => {
          const height = streamHeightFor(rect.h * Math.min(h, w / aspect), tileAspectOf(rect, aspect));
          return { id: `t${k}`, rect, height, keep: false };
        });
        const first = fitBandwidth(asks, aspect, new LinkBudget().budgetBps);
        opened[`${w}x${h} ${fcvm}+${ec2}`] = [...new Set(first.quality.values())];
        for (const a of asks) expect(first.heights.get(a.id)).toBe(a.height);
      }
    }
    expect(Object.entries(opened).filter(([, q]) => q.join() !== "mid")).toEqual([]);
  });
});

describe("LinkBudget on a link that does not carry the fixed budget", () => {
  // 16 tiles on time, `restarted` of them restarted `times` times so far
  const wall = (at: number, restarted: number, times: number, arrive = 80, behindShare = 0) => ({
    at,
    direct: true,
    tiles: Object.fromEntries(Array.from({ length: 16 }, (_, k) => [`t${k}`, { arriveMs: arrive, fps: 25, restarts: k < restarted ? times : 0 }])),
    behindShare,
  });

  it("steps the wall under its fixed budget when more than half its streams restart twice in the window", () => {
    const b = new LinkBudget();
    b.observe(wall(0, 9, 0));
    expect(b.observe(wall(500, 9, 1))).toBe(BANDWIDTH_BUDGET_BPS);
    expect(b.observe(wall(3000, 9, 2))).toBe(LOW_RUNGS_BPS.at(-1));
    // on time from there on, it comes back once the hold is over
    for (let at = 3500; at < 3000 + HOLD_MS; at += 500) expect(b.observe(wall(at, 9, 2))).toBe(LOW_RUNGS_BPS.at(-1));
    expect(b.observe(wall(3000 + HOLD_MS, 9, 2))).toBe(BANDWIDTH_BUDGET_BPS);
  });

  it("keeps the wall at its fixed budget through one stall, half its streams restarting, and lateness", () => {
    const one = new LinkBudget();
    one.observe(wall(0, 16, 0));
    one.observe(wall(500, 16, 1));
    expect(one.observe(wall(500 + RESTART_WINDOW_MS, 16, 2))).toBeGreaterThanOrEqual(BANDWIDTH_BUDGET_BPS);
    const half = new LinkBudget();
    for (let i = 0; i < 20; i++) expect(half.observe(wall(i * 500, 8, i))).toBe(BANDWIDTH_BUDGET_BPS);
    const late = new LinkBudget();
    late.observe(wall(0, 0, 0));
    for (let i = 1; i < 20; i++) expect(late.observe(wall(i * 500, 0, 0, 480, 0.5))).toBe(BANDWIDTH_BUDGET_BPS);
  });

  it("has rungs the wall can use: the owner's 16 tiles keep their height at lo on the first one down, and get smaller on each after it", () => {
    const aspect = 16 / 9;
    const asks = Array.from({ length: 16 }, (_, k) => {
      const rect = { x: (k % 4) / 4, y: Math.floor(k / 4) / 4, w: 0.25, h: 0.25 };
      return { id: `t${k}`, rect, height: streamHeightFor(1946 / 4, tileAspectOf(rect, aspect)), keep: false };
    });
    const at = (bps: number) => fitBandwidth(asks, aspect, bps);
    const asked = [BANDWIDTH_BUDGET_BPS, ...[...LOW_RUNGS_BPS].reverse()].map((bps) => [at(bps).quality.get("t0"), at(bps).heights.get("t0")]);
    expect(asked).toEqual([["mid", 432], ["lo", 432], ["lo", 360], ["lo", 270], ["lo", 180]]);
    for (const bps of LOW_RUNGS_BPS) expect(at(bps).bps).toBeLessThanOrEqual(bps);
  });
});

describe("LinkBudget for the phones", () => {
  const STD = phoneBitrate("std");
  const phones = (at: number, over: { arriveMs?: number; fps?: number; restarts?: number }[], bestBps = over.length * STD) => ({
    at,
    direct: true,
    tiles: Object.fromEntries(over.map((o, k) => [`d:phone:${k + 1}`, { arriveMs: 40, fps: 30, restarts: 0, ...o }])),
    behindShare: 0,
    bestBps,
  });
  /** A budget that has climbed as far as `n` phones need. */
  function climbed(n: number): { b: LinkBudget; at: number } {
    const b = new LinkBudget(PHONES_LINK);
    let at = 0;
    for (; at <= 4 * PHONES_UP_AFTER_MS; at += 500) b.observe(phones(at, Array.from({ length: n }, () => ({}))));
    return { b, at };
  }

  it("starts them at lo, and climbs only as far as std for all of them needs", () => {
    expect(phonesQuality(1, new LinkBudget(PHONES_LINK).budgetBps)).toBe("lo");
    for (const n of [1, 2, 4]) {
      const { b } = climbed(n);
      expect(b.budgetBps, `${n} phones`).toBe(n * STD);
      expect(phonesQuality(n, b.budgetBps)).toBe("std");
    }
  });

  it("reaches std in three steps with four phones: every step changes what they ask for", () => {
    const b = new LinkBudget(PHONES_LINK);
    const seen: number[] = [];
    for (let at = 0; at <= 3 * PHONES_UP_AFTER_MS; at += 500) seen.push(b.observe(phones(at, [{}, {}, {}, {}])));
    expect([...new Set(seen)]).toEqual([10_000_000, 20_000_000, 40_000_000, PHONES_LINK.fixedBps]);
    expect(phonesQuality(4, b.budgetBps)).toBe("std");
  });

  it("the recorded run of two phones at std over 28 Mbit/s puts them back at lo within two seconds", () => {
    const { b, at } = climbed(2);
    expect(phonesQuality(2, b.budgetBps)).toBe("std");
    let lo: number | null = null;
    const drawer = new Drawer();
    replay(recorded("std2"), at, drawer, (t) => {
      if (phonesQuality(2, b.observe(drawer.report(t, 2 * STD))) === "lo") lo ??= t - at;
    });
    expect(lo).not.toBeNull();
    expect(lo!).toBeLessThanOrEqual(2000);
  });

  it("the same run steps a page at the fixed budget down too, though its lateness alone does not", () => {
    const drawer = new Drawer();
    const b = new LinkBudget();
    const blind = new LinkBudget(PHONES_LINK);
    let low = Infinity;
    replay(recorded("std2"), 0, drawer, (t) => {
      const r = drawer.report(t);
      low = Math.min(low, b.observe(r));
      for (const x of Object.values(r.tiles)) x.restarts = 0;
      blind.observe(r);
    });
    expect(low).toBeLessThan(BANDWIDTH_BUDGET_BPS);
    // without the restarts the same reports read as a link with room to spare
    expect(blind.budgetBps).toBeGreaterThan(LOW_RUNGS_BPS[0]);
  });

  it("the recorded run of four phones at lo over the same link has no restart, and steps up from there", () => {
    const drawer = new Drawer();
    const b = new LinkBudget(PHONES_LINK);
    const seen: number[] = [];
    replay(recorded("lo4"), 0, drawer, (t) => seen.push(b.observe(drawer.report(t, 4 * STD))));
    expect(Object.values(drawer.report(30_000).tiles).map((x) => x.restarts)).toEqual([0, 0, 0, 0]);
    expect([...new Set(seen)]).toEqual([10_000_000, 20_000_000, 40_000_000, PHONES_LINK.fixedBps]);
  });

  it("over 28 Mbit/s two phones try std, are back at lo within two seconds, and try again ever more rarely", () => {
    const b = new LinkBudget(PHONES_LINK);
    let bps = b.budgetBps;
    const tries: { from: number; ms: number }[] = [];
    let since: number | null = null;
    overLink({
      phones: 2,
      bps: 28e6,
      ms: 300_000,
      quality: () => phonesQuality(2, bps),
      report: (at, d) => {
        bps = b.observe(d.report(at, 2 * STD));
        const std = phonesQuality(2, bps) === "std";
        if (std && since === null) since = at;
        if (!std && since !== null) {
          tries.push({ from: since, ms: at - since });
          since = null;
        }
      },
    });
    expect(since).toBeNull();
    expect(tries).toHaveLength(3);
    for (const x of tries) expect(x.ms).toBeLessThanOrEqual(2000);
    expect(tries[1]!.from - tries[0]!.from).toBeGreaterThanOrEqual(HOLD_MS);
    expect(tries[2]!.from - tries[1]!.from).toBeGreaterThanOrEqual(2 * HOLD_MS);
  });

  it("over 100 Mbit/s four phones reach std and stay there", () => {
    const b = new LinkBudget(PHONES_LINK);
    let bps = b.budgetBps;
    const changes: string[] = [];
    overLink({
      phones: 4,
      bps: 100e6,
      ms: 120_000,
      quality: () => phonesQuality(4, bps),
      report: (at, d) => {
        bps = b.observe(d.report(at, 4 * STD));
        const q = phonesQuality(4, bps);
        if (changes.at(-1) !== q) changes.push(q);
      },
    });
    expect(changes).toEqual(["lo", "std"]);
  });

  it("one phone with a slow app, a late picture or a link of its own does not hold the others at lo", () => {
    const b = new LinkBudget(PHONES_LINK);
    b.observe(phones(0, [{}, {}]));
    let n = 0;
    for (let at = 500; at <= 60_000; at += 500) b.observe({ ...phones(at, [{}, { fps: 9, arriveMs: 400, restarts: n++ }]), behindShare: 0.5 });
    expect(phonesQuality(2, b.budgetBps)).toBe("std");
  });

  it("does not hold a restart from before a step up against the new rung", () => {
    const b = new LinkBudget(PHONES_LINK);
    b.observe(phones(0, [{}]));
    // one passing stall on the lowest rung, then on time
    for (let at = 500; at < PHONES_UP_AFTER_MS; at += 500) b.observe(phones(at, [{ restarts: 1 }]));
    expect(phonesQuality(1, b.observe(phones(PHONES_UP_AFTER_MS, [{ restarts: 1 }])))).toBe("std");
    expect(phonesQuality(1, b.observe(phones(PHONES_UP_AFTER_MS + 500, [{ restarts: 1 }])))).toBe("std");
    expect(phonesQuality(1, b.observe(phones(PHONES_UP_AFTER_MS + 1000, [{ restarts: 2 }])))).toBe("lo");
  });

  it("steps down for a phone opened alone, from the rung its stream needs", () => {
    const { b, at } = climbed(4);
    expect(b.budgetBps).toBe(4 * STD);
    // past the first seconds of the last step up, two restarts are needed
    const t = at + RESTART_WINDOW_MS;
    b.observe(phones(t, [{}]));
    b.observe(phones(t + 500, [{ restarts: 1 }]));
    expect(phonesQuality(1, b.budgetBps)).toBe("std");
    b.observe(phones(t + 1000, [{ restarts: 2 }]));
    expect(phonesQuality(1, b.budgetBps)).toBe("lo");
  });
});
