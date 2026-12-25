import { describe, expect, it } from "vitest";
import { BOARD_COLS, BOARD_ROWS, BOARD_TILES, type LineageSummary, type StreamFrame } from "../starts-proto.ts";
import { buildHudSnapshot, createStartsState, ingestStreamFrame, pinTileSelection, rebaseStartsClock } from "../starts.ts";

const TILE = 12;

const keyframe = (seq: number, over: Partial<LineageSummary>): StreamFrame => ({
  kind: "keyframe",
  mode: "remember",
  flags: 0,
  seq,
  baseUs: 1_700_000_000_000_000 + seq,
  cols: BOARD_COLS,
  rows: BOARD_ROWS,
  sceneId: 0,
  board: new Uint8Array(BOARD_TILES * 4),
  lineages: [
    {
      tile: TILE,
      r: 46,
      g: 196,
      b: 134,
      phase: 2,
      flags: 1 | 4,
      gen: 7,
      lastPid: 2,
      prevPid: 1,
      snapshotUs: 1,
      chainPrefixHex: "0102030405060708",
      ...over,
    },
  ],
});

describe("how long a Remember card has kept a viewer's colour", () => {
  it("counts the generations since the card first showed it", () => {
    const state = createStartsState();
    const kept = () => buildHudSnapshot(state).selectedKept;
    ingestStreamFrame(state, keyframe(1, { gen: 7 }));
    pinTileSelection(state, TILE);
    expect(kept()).toBe(0);
    // Restoring, and then the next generation: the count follows the live card, not the pinned one.
    ingestStreamFrame(state, keyframe(2, { gen: 7, phase: 1, flags: 4 }));
    ingestStreamFrame(state, keyframe(3, { gen: 21 }));
    expect(kept()).toBe(14);
    // A newer colour starts again.
    ingestStreamFrame(state, keyframe(4, { gen: 22, r: 1 }));
    expect(kept()).toBe(0);
    ingestStreamFrame(state, keyframe(5, { gen: 24, r: 1 }));
    expect(kept()).toBe(2);
    // Back to automatic colours: there is nothing to say.
    ingestStreamFrame(state, keyframe(6, { gen: 25, flags: 1 }));
    expect(kept()).toBeNull();
  });

  it("starts again on another host, whose generations are its own", () => {
    const state = createStartsState();
    ingestStreamFrame(state, keyframe(1, { gen: 90 }));
    pinTileSelection(state, TILE);
    rebaseStartsClock(state);
    ingestStreamFrame(state, keyframe(1, { gen: 200 }));
    expect(buildHudSnapshot(state).selectedKept).toBe(0);
  });
});

describe("a Remember card whose lineage began again after a lost save", () => {
  it("drops the outline that waited for a generation after the lost one", () => {
    const state = createStartsState();
    ingestStreamFrame(state, keyframe(1, { gen: 40 }));
    ingestStreamFrame(state, keyframe(2, { gen: 40, phase: 1, flags: 4 }));
    expect(state.tiles[TILE]).toMatchObject({ outlineOnly: true, outlineGen: 40 });
    ingestStreamFrame(state, keyframe(3, { gen: 0, phase: 0, flags: 0, r: 0, g: 0, b: 0 }));
    expect(state.tiles[TILE]).toMatchObject({ outlineOnly: false, outlineGen: null });
  });
});
