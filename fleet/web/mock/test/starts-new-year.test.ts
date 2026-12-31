import { afterEach, expect, it, vi } from "vitest";
import { isDigit, NEW_YEAR_SCENE, renderSceneFrame, SHOW_SCENES } from "../../core/starts-scenes.ts";
import { computeMusicOffsetSec } from "../../app/_wall/starts-audio.ts";
import { MockStarts } from "../starts.ts";

let engine: MockStarts | null = null;
afterEach(() => {
  engine?.stop();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

/** Where a frame has the gold of a digit. */
const digits = (frame: Uint8Array): string => Array.from({ length: frame.length / 4 }, (_, i) => (isDigit(frame[i * 4]!, frame[i * 4 + 3]!) ? "#" : ".")).join("");

// The shared GPU host starts 150 a second, too few for every step, and for 10 and 9 (180 and 156 flaps) within their seconds.
it.each([1000, 150])("shows the number the song is at, whenever the scene was chosen, at %i starts a second", (rate) => {
  const chosen = 1_700_000_000_000 + 7_300;
  let now = 0;
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
  vi.spyOn(performance, "now").mockImplementation(() => now);
  vi.spyOn(Date, "now").mockReturnValue(chosen);
  engine = new MockStarts(rate, { mode: "show", sceneId: NEW_YEAR_SCENE });
  engine.start();
  const board = (engine as unknown as { board: Uint8Array }).board;
  let numbers = 0;
  for (now = 50; now < 100_000; now += 50) {
    vi.advanceTimersByTime(50);
    const second = computeMusicOffsetSec(chosen + now, 0, SHOW_SCENES[NEW_YEAR_SCENE]!.music!.loopSec);
    // The end of a second of the countdown, from 8 on: the whole number is up. A new board takes a while to fill.
    if (now < 10_000 || second < 2 || second > 10 || second % 1 < 0.94) continue;
    numbers++;
    expect(digits(board) === digits(renderSceneFrame(NEW_YEAR_SCENE, Math.floor(second) * 5 + 4)), `at ${second} s of the song`).toBe(true);
  }
  expect(numbers).toBeGreaterThanOrEqual(16);
});
