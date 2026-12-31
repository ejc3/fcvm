import { expect, test, type Page } from "@playwright/test";

/** The host has answered with this scene in Show, and the page waits for nothing. */
const shows = (page: Page, scene: number) => page.waitForFunction((id) => {
  const s = window.__starts?.client.state;
  return s !== undefined && s.appliedBoardMode === "show" && s.appliedBoardSceneId === id && s.asked === null;
}, scene);

// A link can name the board's scene: the board changes to it, whatever it showed.
test("a link opens the board on the scene it names", async ({ page }) => {
  await page.goto("/?mode=starts&debug=1&scene=full");
  await shows(page, 5);
  await expect(page.getByTestId("starts-scene-full")).toHaveAttribute("aria-pressed", "true");
  await page.goto("/?mode=starts&debug=1&scene=new-year");
  await shows(page, 6);
  await expect(page.getByTestId("starts-scene-new-year")).toHaveAttribute("aria-pressed", "true");
});
