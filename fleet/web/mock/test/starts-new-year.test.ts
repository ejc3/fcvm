import { afterEach, expect, it, vi } from "vitest";
import { newYearRank, NEW_YEAR_SCENE, renderSceneFrame, SHOW_SCENES } from "../../core/starts-scenes.ts";
import { computeMusicOffsetSec } from "../../app/_wall/starts-audio.ts";
import { MockStarts } from "../starts.ts";

let engine: MockStarts | null = null;
afterEach(() => {
  engine?.stop();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

/** What a frame has of a rank: the flaps of the number (0), or the greeting (1). */
const ofRank = (frame: Uint8Array, rank: number): string => Array.from({ length: frame.length / 4 }, (_, i) => (newYearRank(frame[i * 4]!, frame[i * 4 + 3]!) === rank ? String.fromCharCode(frame[i * 4 + 3]!) : ".")).join("");

// The shared GPU host starts 150 a second, too few for every step, and for 10 and 9 (180 and 156 flaps) within their seconds.
it.each([1000, 150])("shows the number and the greeting the song is at, whenever the scene was chosen, at %i starts a second", (rate) => {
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
    // The end of a second of the countdown, from 8 on, has the whole number up; from two seconds after midnight to
    // the loop's last second, which takes it down, the greeting stands. A new board takes a while to fill.
    const rank = second >= 2 && second < 10 ? 0 : 1;
    if (now < 10_000 || second < 2 || (second >= 10 && second < 12) || second >= 31 || second % 1 < 0.94) continue;
    numbers++;
    const want = renderSceneFrame(NEW_YEAR_SCENE, Math.floor(second) * 5 + 4);
    expect(ofRank(board, rank), `at ${second} s of the song`).toBe(ofRank(want, rank));
  }
  expect(numbers).toBeGreaterThanOrEqual(67);
});
