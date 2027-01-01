import { describe, expect, it } from "vitest";
import { BOARD_COLS } from "../starts-proto.ts";
import { diffBoardFrames, NEW_YEAR_SCENE, renderSceneFrame, SHOW_SCENES } from "../starts-scenes.ts";

const CHRISTMAS = 1;
const FIREWORKS = 3;
/** Steps after which each scene's frames come again, or enough of them. */
const LOOP: Record<number, number> = { [CHRISTMAS]: 360, [FIREWORKS]: 18, [NEW_YEAR_SCENE]: 160 };

/** How many flaps change at each step of the scene's loop. */
const changes = (scene: number): number[] =>
  [...Array(LOOP[scene]!).keys()].map((s) => diffBoardFrames(renderSceneFrame(scene, s), renderSceneFrame(scene, s + 1)).length);
const mean = (n: number[]) => n.reduce((a, b) => a + b) / n.length;

/** The host's hash over frames, FNV-1a. */
function digest(scene: number, steps: Iterable<number>): number {
  let h = 0x811c9dc5;
  for (const step of steps) for (const byte of renderSceneFrame(scene, step)) h = Math.imul(h ^ byte, 0x01000193) >>> 0;
  return h;
}

describe("the New Year scene", () => {
  it("is in the scene table, with a song of its own as long as its loop", () => {
    const scene = SHOW_SCENES[NEW_YEAR_SCENE]!;
    expect([scene.id, scene.key, scene.label, scene.music]).toEqual([6, "new-year", "New Year", { url: "/audio/starts-new-year.mp3", loopSec: (LOOP[NEW_YEAR_SCENE]! * 200) / 1000 }]);
  });

  // Every changed flap is a microVM, and a host may start only 150 a second.
  it("changes fewer flaps a step on average than Christmas and Fireworks, and at most 183, at midnight", () => {
    const flaps = changes(NEW_YEAR_SCENE);
    expect(mean(changes(CHRISTMAS))).toBeCloseTo(68.5, 1);
    expect(mean(changes(FIREWORKS))).toBeCloseTo(72.2, 1);
    expect(mean(flaps)).toBeCloseTo(61.4, 1);
    expect([Math.min(...flaps), Math.max(...flaps), flaps.indexOf(Math.max(...flaps))]).toEqual([7, 183, 49]);
  });

  it("spells its greeting under the year, and starts again after 160 steps", () => {
    const row = (step: number) => String.fromCharCode(...[...Array(BOARD_COLS).keys()].map((x) => renderSceneFrame(NEW_YEAR_SCENE, step)[(21 * BOARD_COLS + x) * 4 + 3]!));
    expect(row(62).trim()).toBe("HAPPY NEW YEAR");
    expect(diffBoardFrames(renderSceneFrame(NEW_YEAR_SCENE, 160), renderSceneFrame(NEW_YEAR_SCENE, 0))).toEqual([]);
  });

  // The same numbers are in fleet/starts/src/scenes.rs, over the same frames.
  it("is the host's New Year, and Fireworks the host's Fireworks, at every step of their loops", () => {
    expect(digest(FIREWORKS, Array(18).keys())).toBe(3_095_683_116);
    expect(digest(NEW_YEAR_SCENE, [...Array(161).keys(), 0xffffffff])).toBe(2_641_090_674);
  });
});
