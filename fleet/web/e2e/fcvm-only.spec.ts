import { expect, test, type Page } from "@playwright/test";
import { openWall } from "./helpers.ts";

// The Wall with fcvm's GPUs alone (playwright.fcvm-only.config.ts): nothing a visitor sees, or a
// screen reader reads, names the comparison, and a restart ends with fcvm's own time.

/** The page's text, what a screen reader reads besides it, its title and its description. */
const words = (page: Page) =>
  page.evaluate(() =>
    [
      document.title,
      document.querySelector('meta[name="description"]')?.getAttribute("content") ?? "",
      document.body.innerText,
      ...[...document.querySelectorAll("[aria-label], [title], [alt]")].flatMap((e) => ["aria-label", "title", "alt"].map((a) => e.getAttribute(a) ?? "")),
    ].join("\n"),
  );

const NAMES = /EC2|AWS|Lambda/;

test("the wall with no EC2 GPU names only fcvm, takes the whole width and restarts", async ({ page }) => {
  await openWall(page, 8);
  const L = await page.evaluate(() => window.__fleet!.view().layout!);
  expect(L.halfLineX).toBeNull();
  const right = await page.evaluate(() => Math.max(...window.__fleet!.view().tiles.map((t) => t.box!.x + t.box!.w)));
  expect(right).toBeCloseTo(L.image.x + L.image.w, 0);
  for (const id of ["half-line", "side-fcvm", "side-ec2", "empty-ec2"]) await expect(page.getByTestId(id)).toHaveCount(0);
  expect(await words(page)).not.toMatch(NAMES);

  await page.getByTestId("menu").click();
  await expect(page.locator("#about-title")).toBeFocused();
  await expect(page.getByTestId("boot-race-link")).toHaveCount(0);
  expect(await words(page)).not.toMatch(NAMES);
  await page.getByRole("button", { name: "Close" }).click();
  expect((await page.request.get("/boot-race")).status()).toBe(404);

  await page.getByTestId("restart-all").click();
  await expect(page.getByTestId("race-clock-fcvm")).toBeVisible();
  await expect(page.getByTestId("race-clock-ec2")).toHaveCount(0);
  expect(await words(page)).not.toMatch(NAMES);
  await expect(page.getByTestId("end-card")).toHaveText(/^fcvm back in [0-9.]+ s$/, { timeout: 30_000 });
  expect(await words(page)).not.toMatch(NAMES);
});

test("the first-visit hint gives the middle of the page to a restart's clock", async ({ page }) => {
  await openWall(page, 8);
  const { image } = await page.evaluate(() => window.__fleet!.view().layout!);
  await page.mouse.move(image.x + image.w / 4, image.y + image.h / 4);
  await expect(page.getByTestId("hint")).toBeVisible();
  await page.getByTestId("restart-all").click();
  await expect(page.getByTestId("race-clock-fcvm")).toBeVisible();
  // Well before the hint's own four seconds are up.
  await expect(page.getByTestId("hint")).toHaveCount(0, { timeout: 500 });
});

test("a first visitor who moves over the picture during a restart still gets the hint after it", async ({ page }) => {
  await openWall(page, 8);
  const { image } = await page.evaluate(() => window.__fleet!.view().layout!);
  await page.getByTestId("restart-all").click();
  await expect(page.getByTestId("race-clock-fcvm")).toBeVisible();
  await page.mouse.move(image.x + image.w / 4, image.y + image.h / 4);
  await expect.poll(() => page.evaluate(() => window.__fleet!.client.getState().ui.pointerOverImage)).toBe(true);
  // Not remembered as seen while the clock hides it: a restart longer than the hint's four seconds would use it up.
  expect(await page.evaluate(() => localStorage.getItem("fleet-wall.hint-seen"))).toBeNull();
  await expect.poll(() => page.evaluate(() => window.__fleet!.view().race?.clocks.length ?? 0), { timeout: 60_000 }).toBe(0);
  await expect(page.getByTestId("hint")).toBeVisible();
});
