import { expect, test } from "@playwright/test";
import { mkdirSync } from "node:fs";

test("starts mode renders 1,000/s verified split-flap stream across Ping, Remember, and Show", async ({ page }) => {
  const errors: string[] = [];
  page.on("pageerror", (e) => errors.push(`pageerror: ${e.message}`));
  page.on("console", (msg) => {
    if (msg.type() === "error") errors.push(`console.error: ${msg.text()}`);
  });

  const shots = process.env.FLEET_STARTS_SHOTS;
  if (shots) mkdirSync(shots, { recursive: true });

  await page.goto("/?mode=starts&debug=1");
  await expect(page.getByTestId("starts-page")).toBeVisible();
  await expect(page.getByTestId("starts-board")).toBeVisible();

  // Wait for binary stream + playout delay + 1 Hz FNV-64 summary to verify live 1,000/s stream.
  await expect
    .poll(
      async () =>
        page.evaluate(() => {
          const h = window.__starts?.hud();
          return h ? { total: h.totalVerified, rate: h.verifiedPerSec, matched: h.digestsMatched, mismatch: h.digestsMismatched } : null;
        }),
      { timeout: 15_000 },
    )
    .toMatchObject({ mismatch: 0 });

  await expect
    .poll(
      async () =>
        page.evaluate(() => {
          const h = window.__starts?.hud();
          return h ? h.totalVerified >= 400 && h.verifiedPerSec >= 500 && h.digestsMatched >= 1 : false;
        }),
      { timeout: 15_000 },
    )
    .toBe(true);

  if (shots) await page.screenshot({ path: `${shots}/starts-ping.png` });

  // Tap a card near the middle of the Solari board and verify the VM Receipt Inspector opens.
  const box = await page.getByTestId("starts-board").boundingBox();
  expect(box).not.toBeNull();
  await page.mouse.click(box!.x + box!.width * 0.25, box!.y + box!.height * 0.25);
  await expect(page.getByTestId("starts-inspector")).toBeVisible();
  await expect(page.getByTestId("starts-inspector")).toContainText("PONG MAC VERIFIED");
  if (shots) await page.screenshot({ path: `${shots}/starts-inspector.png` });

  // Verify the /starts/audit NDJSON link returns real verified records.
  const auditHref = await page.locator('a:has-text("Audit NDJSON")').getAttribute("href");
  expect(auditHref).toBeTruthy();
  const auditRes = await page.request.get(auditHref!);
  expect(auditRes.status()).toBe(200);
  const auditLines = (await auditRes.text()).trim().split("\n").filter(Boolean);
  expect(auditLines.length).toBeGreaterThan(10);

  await page.getByTestId("starts-inspector-close").click();
  await expect(page.getByTestId("starts-inspector")).toHaveCount(0);

  // Mode 2: Remember (stateful SHA-256 restore -> GET -> SET -> snapshot loop).
  await page.getByTestId("starts-mode-remember").click();
  await expect(page.getByTestId("starts-ram-disk")).toBeVisible();
  await page.getByTestId("starts-color-0").click();
  await page.waitForTimeout(700);
  if (shots) await page.screenshot({ path: `${shots}/starts-remember.png` });

  // Mode 3: Show (delta-driven Solari split-flap images & animations).
  await page.getByTestId("starts-mode-show").click();
  await expect(page.getByTestId("starts-scenes")).toBeVisible();
  await page.waitForTimeout(1200);
  if (shots) await page.screenshot({ path: `${shots}/starts-show-departures.png` });

  await page.getByTestId("starts-scene-christmas").click();
  await expect(page.getByTestId("starts-music-sync")).toBeVisible();
  await page.getByTestId("starts-music-sync").click();
  await expect(page.getByTestId("starts-beat-err")).toBeVisible();
  await page.waitForTimeout(1200);
  if (shots) await page.screenshot({ path: `${shots}/starts-show-christmas.png` });

  await page.getByTestId("starts-scene-firecracker").click();
  await page.waitForTimeout(1200);
  if (shots) await page.screenshot({ path: `${shots}/starts-show-firecracker.png` });

  // Paint scene: click a tile and verify no errors.
  await page.getByTestId("starts-scene-paint").click();
  await page.mouse.click(box!.x + box!.width * 0.5, box!.y + box!.height * 0.5);

  // Verify Starts provides its own vertical scroll container on shorter desktop viewports (1280x720).
  await page.setViewportSize({ width: 1280, height: 720 });
  const scrollMetrics = await page.getByTestId("starts-page").evaluate((el) => {
    const cs = getComputedStyle(el);
    el.scrollTop = el.scrollHeight;
    return { overflowY: cs.overflowY, scrollTop: el.scrollTop, scrollable: el.scrollHeight > el.clientHeight };
  });
  expect(scrollMetrics.overflowY).toBe("auto");
  if (scrollMetrics.scrollable) {
    expect(scrollMetrics.scrollTop).toBeGreaterThan(0);
  }

  expect(errors).toEqual([]);
});
