import { afterEach, expect, it, vi } from "vitest";
import { NEW_YEAR_SCENE, renderSceneFrame, SHOW_SCENES } from "../../core/starts-scenes.ts";
import { computeMusicOffsetSec } from "../../app/_wall/starts-audio.ts";
import { MockStarts } from "../starts.ts";

let engine: MockStarts | null = null;
afterEach(() => {
  engine?.stop();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

it("shows the number the song is at, whenever the scene was chosen", () => {
  const chosen = 1_700_000_000_000 + 7_300;
  let now = 0;
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
  vi.spyOn(performance, "now").mockImplementation(() => now);
  vi.spyOn(Date, "now").mockReturnValue(chosen);
  engine = new MockStarts(1000, { mode: "show", sceneId: NEW_YEAR_SCENE });
  engine.start();
  const board = (engine as unknown as { board: Uint8Array }).board;
  let numbers = 0;
  for (now = 50; now < 70_000; now += 50) {
    vi.advanceTimersByTime(50);
    const second = computeMusicOffsetSec(chosen + now, 0, SHOW_SCENES[NEW_YEAR_SCENE]!.music!.loopSec);
    // The end of a second of the countdown: the whole number is up. A new board takes a second or two to fill.
    if (now < 2000 || second > 10 || second % 1 < 0.94) continue;
    numbers++;
    expect(Buffer.from(board).equals(Buffer.from(renderSceneFrame(NEW_YEAR_SCENE, Math.floor(second) * 5 + 4))), `at ${second} s of the song`).toBe(true);
  }
  expect(numbers).toBeGreaterThanOrEqual(20);
});
