import { expect, test, type Page } from "@playwright/test";

// The VM panel on a flap that flips again, and on one that never does.

async function open(page: Page): Promise<void> {
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/?mode=starts&debug=1");
  await expect(page.getByTestId("starts-scene-new-year")).toHaveAttribute("aria-pressed", "true");
  // The flaps these tests name are Christmas's.
  await page.getByTestId("starts-scene-christmas").click();
  await page.waitForFunction(() => window.__starts!.client.state.sceneId === 1);
  await expect(page.getByTestId("starts-provenance")).toContainText("Simulated feed");
}

/** Select the flap once a VM has flipped it, as a click on it does. */
async function select(page: Page, tile: number): Promise<void> {
  await page.waitForFunction((t) => window.__starts!.client.state.tiles[t]!.lastReceipt !== null, tile);
  await page.evaluate((t) => window.__starts!.client.selectTile(t), tile);
  await expect(page.getByTestId("starts-inspector")).toBeVisible();
}

const title = (page: Page) => page.getByTestId("starts-inspector").locator(".starts-inspector-title");

test("a flap that flips again offers its latest VM, and moves there only when asked", async ({ page }) => {
  await open(page);
  // The star's tip, flap (19, 1): its colour changes at every step of the scene, so it always
  // flips again. The newest VM's flap may not: while the scene is first drawn it can be any one.
  await select(page, 1 * 40 + 19);
  const shown = await title(page).textContent();
  const latest = page.getByTestId("starts-inspector-latest");
  await expect(latest).toHaveText(/^Show the latest VM \(#[\d,]+\)$/);
  await expect(title(page)).toHaveText(shown!);
  await latest.focus();
  await page.keyboard.press("Enter");
  await expect(page.getByTestId("starts-inspector")).toBeFocused();
  await expect(title(page)).not.toHaveText(shown!);
});

test("a flap that never flips again says so and offers nothing", async ({ page }) => {
  await open(page);
  // The tree's star, flap (19, 2): the same colour and glyph at every step. Another scene and
  // back makes it flip once while this page watches.
  await page.getByTestId("starts-scene-departures").click();
  await page.waitForFunction(() => window.__starts!.client.state.sceneId === 0);
  await page.waitForFunction(() => window.__starts!.client.state.tiles[99]!.glyph !== "+".charCodeAt(0));
  await page.getByTestId("starts-scene-christmas").click();
  await page.waitForFunction(() => window.__starts!.client.state.sceneId === 1 && window.__starts!.client.state.tiles[99]!.glyph === "+".charCodeAt(0));
  await select(page, 2 * 40 + 19);
  const panel = page.getByTestId("starts-inspector");
  await expect(title(page)).toContainText("Card (19, 2)");
  await expect(panel).toContainText("This flap's latest microVM. Only flaps that change start one.");
  // The board goes on flipping around it.
  const from = await page.evaluate(() => window.__starts!.client.state.totalVerified);
  await page.waitForFunction((n) => window.__starts!.client.state.totalVerified > n + 100, from);
  await expect(panel).toContainText("This flap's latest microVM.");
  await expect(page.getByTestId("starts-inspector-latest")).toHaveCount(0);
  await expect(panel.getByRole("button", { name: /Pinned|Following/ })).toHaveCount(0);
  expect((await title(page).boundingBox())!.height).toBeLessThan(24);
});
