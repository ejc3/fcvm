import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { dimByArrival, SeparatePictures, STALLED_MS, STILL_RESEND_MS, type SeparateTile } from "../separate.ts";
import type { SyncChoice } from "../sync.ts";

const NONE: SyncChoice = { T: null, show: new Map() };
const tile = (id: string, ts: number[], freshAt: number | null): SeparateTile => ({ id, ts, freshAt, decodedAt: () => freshAt });
const kinds = (c: SyncChoice) => Object.fromEntries([...c.show].map(([id, s]) => [id, s.kind]));

/**
 * Two streams drawn at 60 Hz for `seconds`: `moving` sends 30 frames a second, `still` one a
 * second until `stopAt`. `stamp` is the scene time of a still picture sent at second k.
 */
function run(paced: boolean, stamp: (k: number) => number, seconds: number, stopAt = Infinity) {
  const pictures = new SeparatePictures();
  const moving: number[] = [];
  const still: number[] = [];
  let fresh = 0;
  let prev = NONE;
  const onsets: { at: number; kind: string }[] = [];
  const dimmedMoving: number[] = [];
  let last = "";
  for (let k = 0; k < seconds * 60; k++) {
    const now = (k * 1000) / 60;
    if (k % 2 === 0) moving.push(k / 60);
    if (k % (60 * (STILL_RESEND_MS / 1000)) === 0 && now / 1000 < stopAt) {
      const t = stamp(k / 60);
      if (still.at(-1) !== t) still.push(t);
      fresh = now;
    }
    const c = pictures.choose({ tiles: [tile("moving", moving.slice(-18), now), tile("still", still.slice(-18), fresh)], prev, now, refreshMs: 1000 / 60, paced });
    prev = c;
    if (c.show.get("moving")!.kind !== "sync") dimmedMoving.push(now);
    const kind = c.show.get("still")!.kind;
    if (kind !== last) onsets.push({ at: now, kind });
    last = kind;
  }
  return { onsets: onsets.map((o) => o.kind), stoppedAt: onsets.find((o) => o.kind === "behind")?.at, dimmedMoving, prev };
}

describe("tiles that are separate pictures", () => {
  for (const paced of [false, true]) {
    const how = paced ? "paced" : "as frames arrive";
    it(`a standing Windows desktop beside a moving one is never dimmed, ${how}`, () => {
      const r = run(paced, (s) => s, 10);
      expect(r.onsets).toEqual(["sync"]);
      expect(r.dimmedMoving).toEqual([]);
    });

    it(`a standing phone, repeating one stamped picture, is never dimmed, ${how}`, () => {
      const r = run(paced, () => 0, 10);
      expect(r.onsets).toEqual(["sync"]);
    });

    it(`a stream that stops is dimmed after a missed repeat, and no other, ${how}`, () => {
      const r = run(paced, (s) => s, 10, 4.5);
      expect(r.onsets).toEqual(["sync", "behind"]);
      // Its last frame came at 4 s.
      expect(r.stoppedAt).toBeGreaterThan(4000 + STALLED_MS);
      expect(r.stoppedAt).toBeLessThan(4000 + STALLED_MS + 100);
      expect(r.dimmedMoving).toEqual([]);
    });
  }

  it("every stream stopped together is dimmed, each shows its own newest frame, and one that sends again is lit", () => {
    const pictures = new SeparatePictures();
    const at = (now: number, a: number, b: number) => pictures.choose({ tiles: [tile("a", [1], a), tile("b", [7], b)], prev: NONE, now, refreshMs: 16, paced: false });
    const both = at(10_000, 100, 100);
    expect(kinds(both)).toEqual({ a: "behind", b: "behind" });
    expect([both.show.get("a"), both.show.get("b"), both.T]).toMatchObject([{ t: 1 }, { t: 7 }, 7]);
    expect(kinds(at(10_001, 100, 10_000))).toEqual({ a: "behind", b: "sync" });
  });

  it("a tile with no frame is empty", () => {
    const c = new SeparatePictures().choose({ tiles: [tile("a", [], null)], prev: NONE, now: 0, refreshMs: 16, paced: false });
    expect(kinds(c)).toEqual({ a: "empty" });
    expect(c.T).toBeNull();
  });

  it("one picture keeps each tile's frame at the common t and dims only a stopped stream", () => {
    const choice: SyncChoice = {
      T: 5,
      show: new Map([
        ["moving", { kind: "sync", t: 5 }],
        ["standing", { kind: "behind", t: 1 }],
        ["stopped", { kind: "sync", t: 5 }],
      ]),
    };
    const now = 10_000;
    const c = dimByArrival(choice, [tile("moving", [5], now), tile("standing", [1], now - STILL_RESEND_MS), tile("stopped", [5], now - STALLED_MS - 1)], now);
    expect(c.T).toBe(5);
    expect(Object.fromEntries(c.show)).toEqual({ moving: { kind: "sync", t: 5 }, standing: { kind: "sync", t: 1 }, stopped: { kind: "behind", t: 5 } });
  });

  it("the drawer starts its schedules over wherever it takes a plan that chooses another way", () => {
    const worker = readFileSync(new URL("../../app/_wall/frames.worker.ts", import.meta.url), "utf8");
    const body = (name: string) => worker.slice(worker.indexOf(`function ${name}(`)).split("\n}\n")[0]!;
    expect(body("applyPlan")).toMatch(/resetPacing\(p\);[\s\S]*plan = p;/);
    expect(body("tryRetile")).toMatch(/resetPacing\(n\);\s+plan = n;/);
  });

  it("takes the repeat interval from the senders' source", () => {
    const source = (path: string) => readFileSync(new URL(`../../../${path}`, import.meta.url), "utf8");
    expect(source("windows/bridge/bridge.cpp")).toContain(`mono - last_send < ${STILL_RESEND_MS}.0`);
    expect(source("phone/streamer/source.cpp")).toContain(`mono_s() - last_send >= ${(STILL_RESEND_MS / 1000).toFixed(1)}`);
  });
});
