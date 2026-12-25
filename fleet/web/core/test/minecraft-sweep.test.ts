import { describe, expect, it } from "vitest";
import { nextRead, pictureIsCurrent, pictureText, SWEEP_MIN_GAP_MS, SWEEP_READ_MS, SWEEP_ROUND_MS, SWEEP_SOCKETS, sweepWindow, type PictureState } from "../minecraft-sweep.ts";
import { fieldKey, type FieldCell } from "../minecraft-field.ts";

const NOW = 1_000_000_000;
const cell = (n: number, over: Partial<FieldCell> = {}): FieldCell => ({ n, slot: `mc-${n}`, id: fieldKey(n), frame: null, frameV4: null, phase: "running", tps: 20, players: 3, ageS: 3600, launchMs: 410, seenAt: null, ...over });
const read = (at: number): PictureState => ({ at, tried: at });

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
    // the first round as fast as the sockets allow (sweepWindow), the later ones over a minute
    expect(began[127]! - began[0]!).toBe(0);
    expect(SWEEP_ROUND_MS / 128).toBeGreaterThan(SWEEP_MIN_GAP_MS);
    expect(began[383]! - began[255]!).toBeCloseTo(SWEEP_ROUND_MS, -2);
  });

  it("reads eight at once, half as many after a read that failed, and works its way back", () => {
    expect([SWEEP_SOCKETS, sweepWindow(8, true)]).toEqual([8, 8]);
    expect([8, 4, 2, 1].map((w) => sweepWindow(w, false))).toEqual([4, 2, 1, 1]);
    // one more socket for each window's worth of reads that came
    let w = 4;
    for (let k = 0; k < 5; k++) w = sweepWindow(w, true);
    expect(Math.floor(w)).toBe(5);
    for (let k = 0; k < 40; k++) w = sweepWindow(w, true);
    expect(w).toBe(8);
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
    const tried = new Map([[1, { at: null, tried: NOW - 100 }], [2, read(NOW - 1000)]]);
    expect(nextRead(cells, tried, new Set(), 0, NOW)!.n).toBe(2);
    expect(nextRead(cells, tried, new Set(), 0, NOW + SWEEP_READ_MS)!.n).toBe(1);
  });

  it("says how old a picture is, never that it is live", () => {
    expect(pictureText(null)).toBe("picture not read yet");
    expect(pictureText({ ageMs: 200, changed: null })).toBe("picture 1 s old");
    expect([0, 1, 41].map((changed) => pictureText({ ageMs: 33_600, changed }))).toEqual(["picture 34 s old, 0 columns changed", "picture 34 s old, 1 column changed", "picture 34 s old, 41 columns changed"]);
  });
});
