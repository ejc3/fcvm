import { expect, test } from "@playwright/test";

// A link can name the board's scene: the board changes to it, whatever it showed.
test("a link opens the board on the scene it names", async ({ page }) => {
  await page.goto("/?mode=starts&debug=1&scene=full");
  await expect(page.getByTestId("starts-scene-full")).toHaveAttribute("aria-pressed", "true");
  await page.goto("/?mode=starts&debug=1&scene=new-year");
  await expect(page.getByTestId("starts-scene-new-year")).toHaveAttribute("aria-pressed", "true");
});
