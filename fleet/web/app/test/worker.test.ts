// The Worker entry's own log (worker.ts): what it says of a slow answer from the coordinator.
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { SLOW_ANSWER_MS } from "../../core/live-proxy.ts";

// OpenNext's build output, which is absent here unless `pnpm cf:build` has run: found by its path
// when it is there, and by worker.ts's own specifier when it is not.
const openNext = vi.hoisted(() => () => ({ default: {}, DOQueueHandler: null, DOShardedTagCache: null, BucketCachePurge: null }));
vi.mock("../../.open-next/worker.js", openNext);
vi.mock("./.open-next/worker.js", openNext);

const env = { FLEET_COORD_URL: "wss://coord.example.test/live", FLEET_ACCESS_CLIENT_ID: "test-id", FLEET_ACCESS_CLIENT_SECRET: "test-secret" };

beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

/** What the Worker answers and logs when the coordinator's front door takes `ms` to answer `status`. */
async function answeredAfter(ms: number, status: number): Promise<{ status: number; late: string[]; errors: string[] }> {
  const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
  const error = vi.spyOn(console, "error").mockImplementation(() => {});
  vi.stubGlobal("fetch", async () => {
    vi.advanceTimersByTime(ms);
    return new Response(null, { status, headers: { "cf-ray": "test-ray" } });
  });
  const worker = (await import("../../worker.ts")).default;
  const answer = await worker.fetch(new Request("https://page.example.test/poster.jpg"), env, {});
  return { status: answer.status, late: warn.mock.calls.map(String).filter((line) => line.includes(" late: ")), errors: error.mock.calls.map(String) };
}

it("logs how long a slow refusal by Access took, with its ray", async () => {
  const slow = await answeredAfter(20_000, 302);
  expect(slow.status).toBe(502);
  expect(slow.errors).toHaveLength(1);
  expect(slow.late).toHaveLength(1);
  expect(slow.late[0]).toMatch(/answered 302 late: upstream;dur=20000, .*ray test-ray$/);
});

it("logs a slow answer the same way, and no quick one", async () => {
  expect((await answeredAfter(SLOW_ANSWER_MS, 200)).late).toHaveLength(1);
  vi.restoreAllMocks();
  expect((await answeredAfter(SLOW_ANSWER_MS - 1, 302)).late).toEqual([]);
});
