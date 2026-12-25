import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type WebSocket from "ws";
import { createStartsState, ingestStreamFrame, markStartsReconnect, rebaseStartsClock } from "../../core/starts.ts";
import { decodeStreamFrame } from "../../core/starts-proto.ts";
import { MockStarts } from "../starts.ts";

beforeEach(() => {
  vi.useFakeTimers({ now: 1_760_000_000_020, toFake: ["setInterval", "clearInterval", "performance", "Date"] });
});
afterEach(() => {
  vi.useRealTimers();
});

/** A socket that hands every binary frame straight to `state`, as the page does. */
function viewer(state: ReturnType<typeof createStartsState>): WebSocket {
  const ws = {
    OPEN: 1,
    readyState: 1,
    bufferedAmount: 0,
    on: () => ws,
    once: () => ws,
    close: () => {},
    send: (data: string | Uint8Array) => {
      if (typeof data === "string") return;
      const frame = decodeStreamFrame(data);
      if (frame) ingestStreamFrame(state, frame);
    },
  };
  return ws as unknown as WebSocket;
}

it("counts no mismatch for a page that connects after receipts of the next second have gone out", () => {
  const state = createStartsState();
  const a = new MockStarts(1000, { mode: "ping", resetWhenAlone: false });
  a.start();
  a.connect(viewer(state));
  vi.advanceTimersByTime(2_100);
  a.stop();
  expect(state.lastSummary).not.toBeNull();

  // Ticks run at 20 ms past each 50: the one 30 ms before a second's end holds receipts up to 19 ms
  // into the next, and the page connects between the two.
  vi.setSystemTime(1_760_000_010_020);
  const b = new MockStarts(1000, { mode: "ping", resetWhenAlone: false });
  b.start();
  vi.advanceTimersByTime(965);
  markStartsReconnect(state);
  rebaseStartsClock(state);
  const before = state.digestsMatched;
  b.connect(viewer(state));
  vi.advanceTimersByTime(3_000);
  b.stop();
  expect(state.digestsMatched).toBeGreaterThan(before);
  expect(state.digestsMismatched).toBe(0);
});
