// The page asks for the stopped machines again although an earlier answer never came.
import { afterEach, describe, expect, it, vi } from "vitest";
import { MovesClient } from "../_wall/moves-client.ts";

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("starting the stopped machines", () => {
  it("gives up on an answer that does not come, and asks again until it ends", async () => {
    vi.useFakeTimers();
    const signals: AbortSignal[] = [];
    vi.stubGlobal("document", { visibilityState: "visible", addEventListener() {}, removeEventListener() {} });
    vi.stubGlobal("Worker", class { postMessage() {} terminate() {} });
    vi.stubGlobal("WebSocket", class { close() {} });
    vi.stubGlobal("fetch", (_url: string, { signal }: { signal: AbortSignal }) => {
      signals.push(signal);
      return new Promise((_, no) => signal.addEventListener("abort", () => no(new Error("aborted"))));
    });
    const stop = new MovesClient().start({ director: "ws://a.test", vm: "ws://b.test", wake: "https://c.test" });
    await vi.advanceTimersByTimeAsync(35_000);
    expect(signals.map((signal) => signal.aborted)).toEqual([true, false]);
    stop();
    expect(signals[1]!.aborted).toBe(true);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(signals).toHaveLength(2);
  });
});
