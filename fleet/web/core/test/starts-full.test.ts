import { describe, expect, it } from "vitest";
import { BOARD_COLS, BOARD_TILES } from "../starts-proto.ts";
import { diffBoardFrames, FULL_BOARD_SCENE, renderSceneFrame, SHOW_SCENES, waveOrder } from "../starts-scenes.ts";
import { buildHudSnapshot, createStartsState, srgbRelativeLuminance } from "../starts.ts";

const frame = (step: number) => renderSceneFrame(FULL_BOARD_SCENE, step);

describe("the Full board scene", () => {
  it("is in the scene table, without music", () => {
    const scene = SHOW_SCENES[FULL_BOARD_SCENE]!;
    expect([scene.id, scene.label, scene.music, scene.everyFlap]).toEqual([5, "Full board", null, true]);
  });

  it("changes every flap's colour and glyph at every step", () => {
    for (let step = 0; step < 1100; step++) {
      const a = frame(step);
      const b = frame(step + 1);
      expect(diffBoardFrames(a, b).length, `step ${step}`).toBe(BOARD_TILES);
      for (let o = 0; o < a.length; o += 4) {
        if ((a[o] === b[o] && a[o + 1] === b[o + 1] && a[o + 2] === b[o + 2]) || a[o + 3] === b[o + 3]) {
          throw new Error(`step ${step} tile ${o / 4} keeps its colour or glyph`);
        }
      }
    }
  });

  it("never flashes, keeps dark ink, and differs little between neighbours", () => {
    let worstStep = 0;
    let darkest = 1;
    let worstNeighbour = 0;
    for (let step = 0; step < 1100; step++) {
      const a = frame(step);
      const b = frame(step + 1);
      for (let tile = 0; tile < BOARD_TILES; tile++) {
        const o = tile * 4;
        const was = srgbRelativeLuminance(a[o]!, a[o + 1]!, a[o + 2]!);
        worstStep = Math.max(worstStep, Math.abs(srgbRelativeLuminance(b[o]!, b[o + 1]!, b[o + 2]!) - was));
        darkest = Math.min(darkest, was);
        for (const n of [tile % BOARD_COLS < BOARD_COLS - 1 ? tile + 1 : -1, tile + BOARD_COLS < BOARD_TILES ? tile + BOARD_COLS : -1]) {
          if (n < 0) continue;
          for (let c = 0; c < 3; c++) worstNeighbour = Math.max(worstNeighbour, Math.abs(a[o + c]! - a[n * 4 + c]!));
        }
      }
    }
    expect(worstStep).toBeLessThan(0.1);
    expect(darkest).toBeGreaterThan(0.1791);
    expect(worstNeighbour).toBeLessThanOrEqual(70);
  });

  // The same number is in fleet/starts/src/scenes.rs, over the same frames.
  it("is the host's Full board", () => {
    let h = 0x811c9dc5;
    for (const step of [...Array(200).keys(), 1023, 1024, 0xffffffff]) {
      for (const byte of frame(step)) h = Math.imul(h ^ byte, 0x01000193) >>> 0;
    }
    expect(h).toBe(2_479_421_670);
  });

  it("orders every flap once along the wave", () => {
    const order = waveOrder();
    expect([...order].sort((a, b) => a - b)).toEqual([...Array(BOARD_TILES).keys()]);
    const along = (t: number) => 2 * (t % BOARD_COLS) + Math.floor(t / BOARD_COLS);
    expect(order.every((t, i) => i === 0 || along(order[i - 1]!) <= along(t))).toBe(true);
  });
});

describe("the scenes a page offers", () => {
  it("are the five every host draws until one says it draws more", () => {
    const state = createStartsState();
    expect(buildHudSnapshot(state).scenes.map((s) => s.key)).not.toContain("full");
    state.sceneCount = 6;
    expect(buildHudSnapshot(state).scenes.map((s) => s.key).slice(4)).toEqual(["paint", "full"]);
    state.sceneCount = 7;
    expect(buildHudSnapshot(state).scenes.map((s) => s.key).slice(4)).toEqual(["paint", "full", "new-year"]);
  });
});
