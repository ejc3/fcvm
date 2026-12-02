// Not committed: reproductions for #2090.
import { expect, test, type Page } from "@playwright/test";
import { admin } from "./helpers.ts";

function wsLog(page: Page) {
  const log: string[] = [];
  const t0 = Date.now();
  const ids = new Map<string, string>();
  return {
    log,
    async start() {
      const cdp = await page.context().newCDPSession(page);
      await cdp.send("Network.enable");
      cdp.on("Network.webSocketCreated", (e) => { ids.set(e.requestId, e.url); log.push(`${Date.now() - t0} created ${e.url}`); });
      cdp.on("Network.webSocketWillSendHandshakeRequest", (e) => log.push(`${Date.now() - t0} sent    ${ids.get(e.requestId)}`));
      cdp.on("Network.webSocketHandshakeResponseReceived", (e) => log.push(`${Date.now() - t0} 101     ${ids.get(e.requestId)}`));
      cdp.on("Network.webSocketClosed", (e) => log.push(`${Date.now() - t0} closed  ${ids.get(e.requestId)}`));
    },
    mark(s: string) { log.push(`${Date.now() - t0} TEST ${s}`); },
  };
}

// The throttle: every view socket refused (no hung handshake holds the endpoint lock), the page
// clock paused, the fault cleared, Retry on mc-1. The gap between the page creating the socket and
// the browser sending its handshake is the browser's own delay.
test("throttle: created to sent after many refused handshakes", async ({ page }) => {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Network.enable");
  const created = new Map<string, number>();
  const urls = new Map<string, string>();
  const ok = new Set<string>();
  let failed = 0;
  let sentGap: number | null = null;
  let watch: string | null = null;
  cdp.on("Network.webSocketCreated", (e) => { urls.set(e.requestId, e.url); created.set(e.requestId, performance.now()); });
  cdp.on("Network.webSocketWillSendHandshakeRequest", (e) => { if (e.requestId === watch) sentGap = performance.now() - created.get(e.requestId)!; });
  cdp.on("Network.webSocketHandshakeResponseReceived", (e) => { ok.add(e.requestId); });
  cdp.on("Network.webSocketClosed", (e) => { if (!ok.has(e.requestId)) failed++; });
  await page.clock.install();
  await admin("/mock/fault", { minecraft_down: true });
  let failedAtRetry = 0;
  try {
    await page.goto("/?mode=minecraft&debug=1");
    await page.waitForFunction(() => window.__minecraft !== undefined);
    for (const s of ["mc-1", "mc-2", "mc-3", "mc-4"]) await expect(page.getByTestId(`mc-stream-${s}`)).toContainText(`Cannot reach ${s}'s view. Trying again.`, { timeout: 15_000 });
    await page.waitForTimeout(3000);
    await page.clock.pauseAt((await page.evaluate(() => Date.now())) + 1000);
    await page.waitForTimeout(300);
  } finally {
    await admin("/mock/fault", { minecraft_down: false });
  }
  failedAtRetry = failed;
  const before = new Set(urls.keys());
  await page.getByTestId("mc-stream-retry-mc-1").click();
  watch = [...urls.keys()].find((k) => !before.has(k) && urls.get(k)!.includes("/mc-1/view")) ?? null;
  await expect(page.getByTestId("mc-stream-mc-1")).toHaveCount(0, { timeout: 15_000 });
  console.log(`THROTTLE failed_handshakes_before_retry=${failedAtRetry} successes=${ok.size} created_to_sent_ms=${sentGap === null ? "none" : Math.round(sentGap)}`);
});

// The endpoint lock: siblings hold hung handshakes to the same host and port when Retry is pressed
// on mc-1. The page clock is paused under the fault so no page timer runs: no auto retry, no deadline.
test.skip("endpoint lock: mc-1's Retry waits for the siblings' hung handshakes", async ({ page }) => {
  const w = wsLog(page);
  await w.start();
  await page.clock.install();
  await admin("/mock/fault", { minecraft_hang: true });
  try {
    await page.goto("/?mode=minecraft&debug=1");
    await page.waitForFunction(() => window.__minecraft !== undefined);
    for (const s of ["mc-1", "mc-2", "mc-3", "mc-4"]) await expect(page.getByTestId(`mc-stream-${s}`)).toContainText(`Cannot reach ${s}'s view. Trying again.`, { timeout: 15_000 });
    for (const s of ["mc-2", "mc-3", "mc-4"]) await page.getByTestId(`mc-stream-retry-${s}`).click();
    w.mark("siblings retried under the hang");
    await page.clock.pauseAt((await page.evaluate(() => Date.now())) + 1000);
    w.mark("page clock paused");
  } finally {
    await admin("/mock/fault", { minecraft_hang: false });
    w.mark("hang cleared");
  }
  await page.getByTestId("mc-stream-retry-mc-1").click();
  w.mark("mc-1 Retry clicked");
  await page.waitForTimeout(8000);
  w.mark("8 s later (real time), resuming the page clock");
  await page.clock.resume();
  await expect(page.getByTestId("mc-stream-mc-1")).toHaveCount(0, { timeout: 15_000 });
  w.mark("mc-1 message gone");
  console.log(w.log.filter((l) => !l.includes("?h=")).join("\n"));
});
