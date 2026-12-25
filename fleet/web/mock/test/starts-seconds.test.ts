import { afterEach, describe, expect, it, vi } from "vitest";
import type { WebSocket } from "ws";
import { decodeStreamFrame } from "../../core/starts-proto.ts";
import { createStartsState, ingestStreamFrame } from "../../core/starts.ts";
import { MockStarts } from "../starts.ts";

// The page holds a second's summary against the records it was sent for that second, so the mock
// has to send them as the host does: each record after its PONG, and counted in the second of its
// PONG. The clock is the test's, and each tick fires when the test says.

const EPOCH_MS = 1_700_000_000_000;

function mockOnClock() {
  let now = 0;
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
  vi.spyOn(performance, "now").mockImplementation(() => now);
  vi.spyOn(Date, "now").mockReturnValue(EPOCH_MS);
  const engine = new MockStarts(1000, { mode: "ping", sceneId: 0 });
  engine.start();
  const page = createStartsState();
  return {
    engine,
    page,
    /** A page subscribes `ms` after the mock started. */
    join(ms: number): void {
      now = ms;
      engine.connect({
        OPEN: 1,
        readyState: 1,
        bufferedAmount: 0,
        send: (bytes: Uint8Array) => ingestStreamFrame(page, decodeStreamFrame(bytes)!),
        on: () => {},
        close: () => {},
      } as unknown as WebSocket);
    },
    tick(ms: number): void {
      now = ms;
      vi.advanceTimersByTime(50);
    },
    /** Ticks every 50 ms from `from`, for long enough to close two more seconds. */
    run(from: number): void {
      for (let ms = from; ms < from + 2500; ms += 50) this.tick(ms);
    },
  };
}

describe("the mock Starts host's seconds", () => {
  let engine: MockStarts | null = null;
  afterEach(() => {
    engine?.stop();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("match for a page that subscribes just before a second turns", () => {
    const mock = mockOnClock();
    engine = mock.engine;
    // A page that moves here from another host has had summaries, so the first one from this
    // host is not excused as the page's first.
    const summary = { secUnix: EPOCH_MS / 1000 - 3600, verifiedCount: 0, failedCount: 0, p50StartToPongUs: 0, p99StartToPongUs: 0, p50PongRttUs: 0, beatErrP50Us: 0, beatErrP99Us: 0, digestFnv64: 0n, activeHosts: 1, sceneId: 0 };
    ingestStreamFrame(mock.page, { kind: "summary", mode: "ping", flags: 0, seq: 0, baseUs: 0, summary });
    for (const ms of [880, 930, 980]) mock.tick(ms);
    mock.join(990);
    mock.run(1030);
    expect(mock.page.digestsMatched).toBeGreaterThan(0);
    expect(mock.page.digestsMismatched).toBe(0);
  });

  it("match when two ticks in a row hold receipts of the second that has just ended", () => {
    const mock = mockOnClock();
    engine = mock.engine;
    mock.join(10);
    for (let ms = 50; ms <= 950; ms += 50) mock.tick(ms);
    for (const ms of [1020, 1040]) mock.tick(ms);
    mock.run(1090);
    expect(mock.page.digestsMatched).toBeGreaterThan(0);
    expect(mock.page.digestsMismatched).toBe(0);
  });

  it("match when a tick comes early after one that reached the next second", () => {
    const mock = mockOnClock();
    engine = mock.engine;
    mock.join(10);
    for (let ms = 50; ms <= 900; ms += 50) mock.tick(ms);
    for (const ms of [970, 999]) mock.tick(ms);
    mock.run(1050);
    expect(mock.page.digestsMatched).toBeGreaterThan(0);
    expect(mock.page.digestsMismatched).toBe(0);
  });

  it("match after a stop in the middle of a second and a start in the same one", () => {
    const mock = mockOnClock();
    engine = mock.engine;
    const summary = { secUnix: EPOCH_MS / 1000 - 3600, verifiedCount: 0, failedCount: 0, p50StartToPongUs: 0, p99StartToPongUs: 0, p50PongRttUs: 0, beatErrP50Us: 0, beatErrP99Us: 0, digestFnv64: 0n, activeHosts: 1, sceneId: 0 };
    ingestStreamFrame(mock.page, { kind: "summary", mode: "ping", flags: 0, seq: 0, baseUs: 0, summary });
    // It connected long ago too, so no second of this host's is its partial first one.
    mock.page.connectedCoordSec = summary.secUnix;
    // The host has counted half a second of receipts when it stops.
    for (let ms = 50; ms <= 500; ms += 50) mock.tick(ms);
    engine.stop();
    engine.start();
    mock.join(500);
    mock.run(550);
    expect(mock.page.digestsMatched).toBeGreaterThan(0);
    expect(mock.page.digestsMismatched).toBe(0);
  });
});
