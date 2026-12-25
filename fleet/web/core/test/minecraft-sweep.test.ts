import { describe, expect, it } from "vitest";
import { nextRead, pictureIsCurrent, pictureText, retryAfterMs, SWEEP_MIN_GAP_MS, SWEEP_READ_MS, SWEEP_ROUND_MS, SWEEP_SOCKETS, type PictureState, type SweepNow, readBegun } from "../minecraft-sweep.ts";
import { fieldKey, type FieldCell } from "../minecraft-field.ts";

const NOW = 1_000_000_000;
const cell = (n: number, over: Partial<FieldCell> = {}): FieldCell => ({ n, slot: `mc-${n}`, id: fieldKey(n), frame: null, frameV4: null, phase: "running", tps: 20, players: 3, ageS: 3600, launchMs: 410, seenAt: null, ...over });
const idle = (over: Partial<SweepNow> = {}): SweepNow => ({ reading: new Set(), held: new Set(), last: 0, began: 0, failedAt: 0, readAt: 0, ...over });
const read = (at: number): PictureState => ({ at, tried: at, failed: 0 });

describe("whose world is read next", () => {
  it("reads every server once, soon, then each about once a minute, the oldest first", () => {
    const cells = Array.from({ length: 128 }, (_, i) => cell(i + 1));
    const pictures = new Map<number, PictureState>();
    const order: number[] = [];
    const began: number[] = [];
    let [now, last] = [NOW, 0];
    for (let k = 0; k < 3 * 128; k++) {
      const turn = nextRead(cells, pictures, idle({ last }), now)!;
      now = Math.max(now, turn.at);
      order.push(turn.n);
      began.push(now);
      pictures.set(turn.n, read(now));
      last = now;
    }
    const first = order.slice(0, 128);
    expect([...first].sort((a, b) => a - b)).toEqual(cells.map((c) => c.n));
    for (const round of [1, 2]) expect(order.slice(round * 128, (round + 1) * 128)).toEqual(first);
    // the first round as fast as the sockets allow, the later ones over a minute
    expect(began[127]! - began[0]!).toBe(0);
    expect(SWEEP_ROUND_MS / 128).toBeGreaterThan(SWEEP_MIN_GAP_MS);
    expect(began[383]! - began[255]!).toBeCloseTo(SWEEP_ROUND_MS, -2);
  });

  /** 300 s of sweeping `count` servers, the first `bad` of which fail every read after `failMs`; a good read takes 100 ms. */
  const sweep = (count: number, bad: number, failMs: number, frame = 16) => {
    const cells = Array.from({ length: count }, (_, i) => cell(i + 1));
    const pictures = new Map<number, PictureState>();
    const reading = new Map<number, number>();
    const [begun, came]: [{ n: number; t: number }[], { n: number; t: number }[]] = [[], []];
    let [last, began, failedAt, readAt] = [0, 0, 0, 0];
    for (let t = 0; t < 300_000; t += frame) {
      for (const [n, ends] of reading) {
        if (t < ends) continue;
        reading.delete(n);
        const p = pictures.get(n)!;
        if (n <= bad) [failedAt, p.failed] = [NOW + t, p.failed + 1];
        else pictures.set(n, read(NOW + t));
        if (n > bad) [readAt, came[came.length]] = [NOW + t, { n, t }];
      }
      if (reading.size >= SWEEP_SOCKETS) continue;
      const turn = nextRead(cells, pictures, idle({ reading: new Set(reading.keys()), last, began, failedAt, readAt }), NOW + t);
      if (turn === null || NOW + t < turn.at) continue;
      began = NOW + t;
      if (!turn.retry) last = began;
      pictures.set(turn.n, readBegun(pictures.get(turn.n) ?? { at: null, tried: 0, failed: 0 }, turn, NOW + t));
      begun.push({ n: turn.n, t });
      reading.set(turn.n, t + (turn.n <= bad ? failMs : 100));
    }
    const late = (xs: { t: number }[]) => xs.filter((x) => x.t >= 240_000).length;
    return { good: new Set(came.map((x) => x.n)).size, lastMinute: late(came), triedLastMinute: late(begun), firstTen: begun.filter((x) => x.t < 10_000).length, firstPicture: came[0]?.t, triedOf: (n: number) => begun.filter((x) => x.n === n).length };
  };

  it("servers that cannot be read do not keep the others from being read, first or again, silent or refusing at once", () => {
    const healthy = sweep(512, 0, 0);
    expect(healthy.good).toBe(512);
    for (const failMs of [SWEEP_READ_MS, 30, 0]) {
      for (const bad of [1, 2, 128, 256]) {
        const s = sweep(512, bad, failMs);
        expect(s.good, `${bad} fail after ${failMs} ms`).toBe(512 - bad);
        expect(s.lastMinute, `${bad} fail after ${failMs} ms`).toBeGreaterThan(healthy.lastMinute * 0.9);
        // a whole host's servers, one after another in number, do not come before all the rest
        expect(s.firstPicture, `${bad} fail after ${failMs} ms`).toBeLessThan(1000);
      }
    }
  });

  it("a server that failed has its turn on a page that draws so slowly that another is always due", () => {
    expect(sweep(512, 1, 30, 300).triedOf(1)).toBeGreaterThan(3);
  });

  it("a reset server that fails once more waits as after one failure, not as after all those before the reset", () => {
    const before = { at: null, tried: NOW - 60_000, failed: 5 };
    const turn = nextRead([cell(1, { ageS: 3 })], new Map([[1, before]]), idle(), NOW)!;
    const p = readBegun(before, turn, NOW);
    p.failed++;
    expect(retryAfterMs(p.failed)).toBe(retryAfterMs(1));
    // and a retry that fails goes on counting
    expect(readBegun({ at: null, tried: 0, failed: 2 }, { n: 1, at: NOW, retry: true }, NOW).failed).toBe(2);
  });

  it("counts a server's failures from its launch, which its age gives only to the second", () => {
    // launched 1.9 s ago: "1 s old"
    const one = cell(1, { ageS: 1 });
    const tried = (ago: number) => new Map([[1, { at: null, tried: NOW - ago, failed: 1 }]]);
    expect(nextRead([one], tried(1800), idle(), NOW)).toBeNull();
    expect(nextRead([one], tried(2100), idle(), NOW)).toMatchObject({ n: 1, retry: false });
  });

  it("a host that refuses at once is asked a few times a second, not as fast as it refuses", () => {
    const s = sweep(512, 512, 30);
    expect(s.firstTen).toBeLessThanOrEqual(1 + 10_000 / SWEEP_MIN_GAP_MS);
    expect(s.triedLastMinute).toBeLessThanOrEqual(60_000 / SWEEP_MIN_GAP_MS);
    // a few servers that refuse are each asked about once a round
    expect(sweep(128, 4, 30).good).toBe(124);
  });

  it("leaves a server alone longer after each read of it that fails, up to a round", () => {
    expect([0, 1, 2, 3, 4, 5, 40].map(retryAfterMs)).toEqual([0, 5000, 10_000, 20_000, 40_000, 60_000, 60_000]);
    const three = new Map([[1, { at: null, tried: NOW - 15_000, failed: 3 }]]);
    expect(nextRead([cell(1)], three, idle(), NOW)).toBeNull();
    expect(nextRead([cell(1)], three, idle(), NOW + 5000)).toMatchObject({ n: 1, retry: true });
    // unless it was reset or forked since: its failures were of the launch before
    expect(nextRead([cell(1, { ageS: 3 })], three, idle(), NOW)).toMatchObject({ n: 1, retry: false });
  });

  it("gives servers that failed at most two sockets, and does not count those in the 3D tiles", () => {
    const failed = new Map([1, 2, 3].map((n) => [n, { at: null, tried: NOW - 60_000, failed: 1 }]));
    const cells = [cell(1), cell(2), cell(3)];
    expect(nextRead(cells, failed, idle({ reading: new Set([1, 2]) }), NOW)).toBeNull();
    expect(nextRead(cells, failed, idle({ held: new Set([1, 2]) }), NOW)).toMatchObject({ n: 3, retry: true });
  });

  it("puts a server that was reset or forked first, and takes its old picture off its cell", () => {
    const cells = [cell(1), cell(2), cell(3, { ageS: 4 }), cell(4)];
    const pictures = new Map([[1, read(NOW - 50_000)], [2, read(NOW - 40_000)], [3, read(NOW - 30_000)]]);
    // 3 came back 4 s ago, after its picture was read; 4 has none
    expect(pictureIsCurrent(cells[2]!, NOW - 30_000, NOW)).toBe(false);
    expect(nextRead(cells, pictures, idle(), NOW)!.n).toBe(3);
    pictures.set(3, read(NOW));
    expect(pictureIsCurrent(cells[2]!, NOW, NOW)).toBe(true);
    expect(nextRead(cells, pictures, idle(), NOW)!.n).toBe(4);
    // one the page had not read is as urgent when it has just come back
    expect(nextRead([cell(5), cell(6, { ageS: 2 })], new Map(), idle(), NOW)!.n).toBe(6);
    pictures.set(4, read(NOW));
    expect(nextRead(cells, pictures, idle(), NOW)!.n).toBe(1);
  });

  it("reads only running servers, and none that is being read or is in a 3D tile", () => {
    const cells = [cell(1, { phase: "restoring" }), cell(2), cell(3, { phase: "none" }), cell(4)];
    expect(nextRead(cells, new Map(), idle({ held: new Set([2]) }), NOW)!.n).toBe(4);
    expect(nextRead(cells, new Map(), idle({ reading: new Set([2]), held: new Set([4]) }), NOW)).toBeNull();
  });

  it("does not stay on a server that cannot be read", () => {
    const cells = [cell(1), cell(2)];
    const tried = new Map([[1, { at: null, tried: NOW - 100, failed: 1 }], [2, read(NOW - 1000)]]);
    expect(nextRead(cells, tried, idle(), NOW)!.n).toBe(2);
    expect(nextRead(cells, tried, idle({ last: NOW }), NOW + SWEEP_READ_MS)!.n).toBe(1);
  });

  it("says how old a picture is, never that it is live", () => {
    expect(pictureText(null)).toBe("picture not read yet");
    expect(pictureText({ ageMs: 200, changed: null })).toBe("picture 1 s old");
    expect([0, 1, 41].map((changed) => pictureText({ ageMs: 33_600, changed }))).toEqual(["picture 34 s old, 0 columns changed", "picture 34 s old, 1 column changed", "picture 34 s old, 41 columns changed"]);
  });
});
