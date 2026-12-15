// The potato page on a 360 px touch screen (the "phone" project of playwright.potato.config.ts):
// a long press shows a tile's readout wholly inside the stage, a plain tap does not.

import { expect, test, type Page } from "@playwright/test";
import { admin, mockState, visibleBox } from "./helpers.ts";

async function open(page: Page): Promise<void> {
  await admin("/mock/potato", { cpus: 0, players: 8, size: 8, next_in_ms: 500 });
  await expect.poll(async () => (((await mockState()).state as unknown as { potato: { round: unknown } }).potato.round ? 1 : 0), { timeout: 10_000 }).toBe(1);
  await page.goto("/?mode=potato&debug=1");
  await page.waitForFunction(() => window.__potato !== undefined);
}

const touch = (page: Page, index: number, type: "pointerdown" | "pointerup") =>
  page.getByTestId("potato-tile").nth(index).evaluate(
    (el, t) => el.dispatchEvent(new PointerEvent(t, { pointerType: "touch", bubbles: true, isPrimary: true, pointerId: 7 })),
    type,
  );

test("a long press on a tile on each side of the ring shows its readout inside the stage; a tap shows none", async ({ page }) => {
  await open(page);
  const stage = await visibleBox(page.getByTestId("potato-stage"));
  const readout = page.getByTestId("potato-readout");
  await page.getByTestId("potato-tile").nth(0).tap();
  await page.waitForTimeout(500);
  await expect(readout, "a plain tap shows nothing").toHaveCount(0);
  // 8 players: 0 top, 2 right, 4 bottom, 6 left
  for (const i of [0, 2, 4, 6, 1, 7]) {
    await touch(page, i, "pointerdown");
    await expect(readout).toBeVisible({ timeout: 3000 });
    const r = await visibleBox(readout);
    const t = await visibleBox(page.getByTestId("potato-tile").nth(i));
    expect(r.x, `tile ${i} left`).toBeGreaterThanOrEqual(stage.x - 1);
    expect(r.y, `tile ${i} top`).toBeGreaterThanOrEqual(stage.y - 1);
    expect(r.x + r.width, `tile ${i} right`).toBeLessThanOrEqual(stage.x + stage.width + 1);
    expect(r.y + r.height, `tile ${i} bottom`).toBeLessThanOrEqual(stage.y + stage.height + 1);
    expect(r.x + r.width <= t.x + 1 || t.x + t.width <= r.x + 1 || r.y + r.height <= t.y + 1 || t.y + t.height <= r.y + 1, `tile ${i} clear of its card`).toBe(true);
    await touch(page, i, "pointerup");
    await expect(readout).toHaveCount(0);
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth)).toBeLessThanOrEqual(0);
});

// Every label and note pair core/potato.ts's potatoFasterButton and potatoRestartButton can show
// together: offline, no round (with and without a host), requested, and the states of a round.
const OFFLINE = "paused while the coordinator is offline";
const PAIRS: [string, string, string, string][] = [
  ["Faster", OFFLINE, "Restart", OFFLINE],
  ["Faster", "works while a round is being played", "Restart", "works while a host runs players"],
  ["Faster", "works while a round is being played", "Restart", "ring of 12 again"],
  ["Faster", "works while a round is being played", "Restart", ""],
  ["Faster requested", "", "Restart requested", ""],
  ["Faster", "", "Restart", "possible 10 s into a round, in 10 s"],
  ["Faster", "", "Restart", "possible 10 s into a round, in 9 s"],
  ["Faster", "as fast as it goes", "Restart", "possible 10 s into a round, in 10 s"],
  ["Faster", "again in 2 s", "Restart", "again in 10 s"],
  ["Faster", "as fast as it goes", "Restart", "ring of 12 again"],
  ["Faster", "", "Restart", "ring of 8 again"],
  ["Faster", "", "Restart", ""],
];

test("the ring stays put whatever the actions say, and the buttons stay apart and on screen, at 360 and 320 px", async ({ page }) => {
  await open(page);
  const row = page.locator(".top-bar .actions");
  await expect(row.locator(".btn")).toHaveCount(2);
  for (const width of [360, 320]) {
    await page.setViewportSize({ width, height: 760 });
    // Every pair is set and measured in one synchronous step, so no render of the page's own
    // clock comes between them: each measurement is of the layout that pair gives.
    const seen = await row.evaluate((row, pairs) => {
      const stage = document.querySelector('[data-testid="potato-stage"]')!;
      const actions = Array.from(row.querySelectorAll<HTMLElement>(".noted"));
      return pairs.map((pair) => {
        actions.forEach((a, i) => {
          const [label, note] = pair.slice(2 * (1 - i));
          a.querySelector(".btn")!.textContent = label!;
          a.querySelector(".note")?.remove();
          if (note) a.insertAdjacentHTML("afterbegin", `<span class="note">${note}</span>`);
        });
        const [r, f] = actions.map((a) => a.querySelector(".btn")!.getBoundingClientRect());
        return { pair: pair.join(" / "), top: stage.getBoundingClientRect().top, fasterLeft: f!.left, fasterRight: f!.right, restartLeft: r!.left, restartRight: r!.right };
      });
    }, PAIRS);
    for (const m of seen) {
      expect(m.top, `at ${width} px the stage's top with ${m.pair}`).toBe(seen[0]!.top);
      expect(m.restartRight, `at ${width} px with ${m.pair}, Restart ends before Faster starts`).toBeLessThanOrEqual(m.fasterLeft);
      expect(m.fasterRight, `at ${width} px with ${m.pair}, Faster is on screen`).toBeLessThanOrEqual(width);
      expect(m.restartLeft).toBeGreaterThanOrEqual(0);
    }
  }
});
