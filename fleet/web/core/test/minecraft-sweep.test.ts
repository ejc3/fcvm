import { describe, expect, it } from "vitest";
import { nextRead, pictureIsCurrent, pictureText, retryAfterMs, SWEEP_MIN_GAP_MS, SWEEP_READ_MS, SWEEP_ROUND_MS, SWEEP_SOCKETS, type PictureState } from "../minecraft-sweep.ts";
import { fieldKey, type FieldCell } from "../minecraft-field.ts";

const NOW = 1_000_000_000;
const cell = (n: number, over: Partial<FieldCell> = {}): FieldCell => ({ n, slot: `mc-${n}`, id: fieldKey(n), frame: null, frameV4: null, phase: "running", tps: 20, players: 3, ageS: 3600, launchMs: 410, seenAt: null, ...over });
const read = (at: number): PictureState => ({ at, tried: at, failed: 0 });

describe("whose world is read next", () => {
  it("reads every server once, soon, then each about once a minute, the oldest first", () => {
    const cells = Array.from({ length: 128 }, (_, i) => cell(i + 1));
    const pictures = new Map<number, PictureState>();
    const order: number[] = [];
    const began: number[] = [];
    let [now, last] = [NOW, 0];
    for (let k = 0; k < 3 * 128; k++) {
      const turn = nextRead(cells, pictures, new Set(), last, now)!;
      now = Math.max(now, turn.at);
      order.push(turn.n);
      began.push(now);
      pictures.set(turn.n, read(now));
      last = now;
    }
    const all = cells.map((c) => c.n);
    for (const round of [0, 1, 2]) expect(order.slice(round * 128, (round + 1) * 128)).toEqual(all);
    // the first round as fast as the sockets allow, the later ones over a minute
    expect(began[127]! - began[0]!).toBe(0);
    expect(SWEEP_ROUND_MS / 128).toBeGreaterThan(SWEEP_MIN_GAP_MS);
    expect(began[383]! - began[255]!).toBeCloseTo(SWEEP_ROUND_MS, -2);
  });

  /** 300 s of sweeping `count` servers, the first `bad` of which fail every read after `failMs`; a good read takes 100 ms. */
  const sweep = (count: number, bad: number, failMs: number) => {
    const cells = Array.from({ length: count }, (_, i) => cell(i + 1));
    const pictures = new Map<number, PictureState>();
    const reading = new Map<number, number>();
    const [begun, came]: [{ n: number; t: number }[], { n: number; t: number }[]] = [[], []];
    let [last, refused] = [0, false];
    for (let t = 0; t < 300_000; t += 16) {
      for (const [n, ends] of reading) {
        if (t < ends) continue;
        reading.delete(n);
        refused = n <= bad;
        const p = pictures.get(n)!;
        pictures.set(n, refused ? { ...p, failed: p.failed + 1 } : read(NOW + t));
        if (!refused) came.push({ n, t });
      }
      if (reading.size >= SWEEP_SOCKETS) continue;
      const turn = nextRead(cells, pictures, new Set(reading.keys()), last, NOW + t, refused);
      if (turn === null || NOW + t < turn.at) continue;
      last = NOW + t;
      pictures.set(turn.n, { ...(pictures.get(turn.n) ?? { at: null, failed: 0 }), tried: last });
      begun.push({ n: turn.n, t });
      reading.set(turn.n, t + (turn.n <= bad ? failMs : 100));
    }
    const late = (xs: { t: number }[]) => xs.filter((x) => x.t >= 240_000).length;
    return { good: new Set(came.map((x) => x.n)).size, lastMinute: late(came), triedLastMinute: late(begun), firstTen: begun.filter((x) => x.t < 10_000).length };
  };

  it("servers that never answer do not keep the others from being read, first or again", () => {
    const healthy = sweep(512, 0, 0);
    expect(healthy.good).toBe(512);
    for (const silent of [2, 8, 128]) {
      const s = sweep(512, silent, SWEEP_READ_MS);
      expect(s.good, `${silent} silent`).toBe(512 - silent);
      expect(s.lastMinute, `${silent} silent`).toBeGreaterThan(healthy.lastMinute * 0.6);
    }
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
  });

  it("puts a server that was reset or forked first, and takes its old picture off its cell", () => {
    const cells = [cell(1), cell(2), cell(3, { ageS: 4 }), cell(4)];
    const pictures = new Map([[1, read(NOW - 50_000)], [2, read(NOW - 40_000)], [3, read(NOW - 30_000)]]);
    // 3 came back 4 s ago, after its picture was read; 4 has none
    expect(pictureIsCurrent(cells[2]!, NOW - 30_000, NOW)).toBe(false);
    expect(nextRead(cells, pictures, new Set(), 0, NOW)!.n).toBe(3);
    pictures.set(3, read(NOW));
    expect(pictureIsCurrent(cells[2]!, NOW, NOW)).toBe(true);
    expect(nextRead(cells, pictures, new Set(), 0, NOW)!.n).toBe(4);
    // one the page had not read is as urgent when it has just come back
    expect(nextRead([cell(5), cell(6, { ageS: 2 })], new Map(), new Set(), 0, NOW)!.n).toBe(6);
    pictures.set(4, read(NOW));
    expect(nextRead(cells, pictures, new Set(), 0, NOW)!.n).toBe(1);
  });

  it("reads only running servers, and none that is being read or is in a 3D tile", () => {
    const cells = [cell(1, { phase: "restoring" }), cell(2), cell(3, { phase: "none" }), cell(4)];
    expect(nextRead(cells, new Map(), new Set([2]), 0, NOW)!.n).toBe(4);
    expect(nextRead(cells, new Map(), new Set([2, 4]), 0, NOW)).toBeNull();
  });

  it("does not stay on a server that cannot be read", () => {
    const cells = [cell(1), cell(2)];
    const tried = new Map([[1, { at: null, tried: NOW - 100, failed: 1 }], [2, read(NOW - 1000)]]);
    expect(nextRead(cells, tried, new Set(), 0, NOW)!.n).toBe(2);
    expect(nextRead(cells, tried, new Set(), 0, NOW + SWEEP_READ_MS)!.n).toBe(1);
  });

  it("says how old a picture is, never that it is live", () => {
    expect(pictureText(null)).toBe("picture not read yet");
    expect(pictureText({ ageMs: 200, changed: null })).toBe("picture 1 s old");
    expect([0, 1, 41].map((changed) => pictureText({ ageMs: 33_600, changed }))).toEqual(["picture 34 s old, 0 columns changed", "picture 34 s old, 1 column changed", "picture 34 s old, 41 columns changed"]);
  });
});
