// `visibleBox` (helpers.ts) on an element the page replaces while it is being measured. The CPU
// slots do this: a player that wakes moves to another group, so React removes its square and draws
// a new one.

import { expect, test } from "@playwright/test";
import { visibleBox } from "./helpers.ts";

test("a box is read from an element still on the page, not from one replaced since it was seen", async ({ page }) => {
  await page.setContent('<div id="group"><span class="chip" style="display:block;width:32px;height:32px"></span></div>');
  const chip = page.locator(".chip");
  const evaluate = chip.evaluate.bind(chip) as (fn: (e: Element) => unknown) => Promise<unknown>;
  let reads = 0;
  // The first read resolves the element, and the page replaces it before the read runs.
  chip.evaluate = (async (fn: (e: Element) => unknown) => {
    reads += 1;
    if (reads > 1) return evaluate(fn);
    const seen = await chip.elementHandle();
    await page.evaluate(() => {
      const group = document.getElementById("group")!;
      group.replaceChildren(group.firstElementChild!.cloneNode(true));
    });
    return seen!.evaluate(fn as (e: SVGElement | HTMLElement) => unknown);
  }) as typeof chip.evaluate;
  const box = await visibleBox(chip);
  expect(box.width).toBe(32);
  expect(box.height).toBe(32);
  expect(reads).toBe(2);
});
