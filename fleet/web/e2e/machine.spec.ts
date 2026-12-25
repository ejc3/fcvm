// The machine line and panel (PROTOCOL.md, "Machine reports"), on each of its layouts: laid open
// in Starts' right column on a wide screen, behind the line elsewhere, and on a phone.

import { expect, test, type Page } from "@playwright/test";

const open = async (page: Page, path: string) => {
  await page.goto(path);
  await expect(page.getByTestId("machine-line")).toBeVisible();
};

/** No text the machine panel draws is under 14 px, and nothing of it runs off the side. */
async function readable(page: Page, root: string) {
  const bad = await page.getByTestId(root).evaluate((el) => {
    const out: string[] = [];
    for (const n of [el, ...el.querySelectorAll("*")]) {
      const own = [...n.childNodes].some((c) => c.nodeType === Node.TEXT_NODE && c.textContent!.trim() !== "");
      if (own && parseFloat(getComputedStyle(n).fontSize) < 14) out.push(`small: ${n.textContent}`);
      const r = n.getBoundingClientRect();
      if (r.width > 0 && (r.left < 0 || r.right > window.innerWidth + 0.5)) out.push(`clipped: ${n.textContent}`);
    }
    return out;
  });
  expect(bad).toEqual([]);
}

test.describe("Starts, wide", () => {
  test.use({ viewport: { width: 1440, height: 900 } });
  test("has the panel open in its right column", async ({ page }, info) => {
    await open(page, "/?mode=starts");
    await expect(page.getByTestId("machine-line")).toContainText("c7g.metal: 64 CPUs, 128 GiB");
    await expect(page.getByTestId("machine-line")).toContainText(/CPU \d+%/);
    const panel = page.getByTestId("machine-panel");
    await expect(panel).toBeVisible();
    await expect(panel.getByRole("heading", { level: 2 })).toHaveText("Host machine");
    await expect(panel.getByRole("meter", { name: "CPU" })).toBeVisible();
    await expect(panel.getByRole("meter", { name: "Memory" })).toBeVisible();
    await expect(panel).toContainText("Network out");
    await expect(panel).toContainText("AWS Graviton3");
    await expect(panel).toContainText("6.18.0-example");
    // Half a minute of reports draws the line of recent CPU use; this mock reports twice a second.
    await expect(panel.getByTestId("machine-spark")).toBeVisible({ timeout: 60_000 });
    await readable(page, "machine-panel");
    await page.screenshot({ path: info.outputPath("machine-starts-wide.png") });
  });
});

test("the wall's line opens the panel with a row per machine, and Escape gives focus back", async ({ page }, info) => {
  await open(page, "/");
  const line = page.getByTestId("machine-line");
  await expect(line).toContainText("2 machines, each g4dn.metal: 96 CPUs, 384 GiB, 8 Tesla T4 GPUs");
  const dialog = page.getByTestId("machine-dialog");
  await expect(dialog).toBeHidden();
  await page.screenshot({ path: info.outputPath("machine-wall-closed.png") });
  await line.focus();
  await page.keyboard.press("Enter");
  await expect(dialog).toBeVisible();
  await expect(dialog.getByRole("heading", { name: "Host machines" })).toBeVisible();
  await expect(dialog.getByTestId("machine-host")).toHaveCount(2);
  await expect(dialog.getByRole("meter", { name: "GPU" })).toHaveCount(2);
  await expect(dialog.getByTestId("machine-also")).toContainText("7 EC2 GPU instances");
  await readable(page, "machine-dialog");
  await page.screenshot({ path: info.outputPath("machine-wall-open.png") });
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  await expect(line).toBeFocused();
});

test("a dialog whose machines go is closed when they come back", async ({ page }) => {
  await open(page, "/");
  const line = page.getByTestId("machine-line");
  await line.click();
  await expect(page.getByTestId("machine-dialog")).toBeVisible();
  const gone = async (value: boolean) => {
    const r = await fetch(`http://localhost:${process.env.FLEET_E2E_COORD_PORT}/mock/machines`, { method: "POST", body: JSON.stringify({ gone: value }) });
    expect(r.ok).toBe(true);
  };
  await gone(true);
  await expect(line).toHaveCount(0);
  await gone(false);
  await expect(line).toBeVisible();
  await expect(line).toHaveAttribute("aria-expanded", "false");
});

// With a mouse and a finger, not the keyboard: the dialog sits in a line that takes no pointer.
for (const [size, viewport, touch] of [["wide", { width: 1440, height: 900 }, false], ["narrow", { width: 390, height: 844 }, true]] as const) {
  test.describe(`Close, ${size}`, () => {
    test.use({ viewport, hasTouch: touch });
    for (const [mode, path] of [["wall", "/"], ["potato", "/?mode=potato"], ["starts", "/?mode=starts"]] as const) {
      test(`${mode}: the dialog's Close is pressed`, async ({ page }) => {
        await open(page, path);
        const line = page.getByTestId("machine-line");
        const dialog = page.getByTestId("machine-dialog");
        const close = dialog.getByRole("button", { name: "Close" });
        if (touch) await line.tap();
        else await line.click();
        await expect(dialog).toBeVisible();
        if (touch) await close.tap({ timeout: 15_000 });
        else await close.click({ timeout: 15_000 });
        await expect(dialog).toBeHidden();
      });
    }
  });
}

test.describe("on a phone", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true });
  for (const [name, path] of [["wall", "/"], ["starts", "/?mode=starts"]] as const) {
    test(`${name}: the line fits and opens the panel`, async ({ page }, info) => {
      await open(page, path);
      const line = page.getByTestId("machine-line");
      await readable(page, "machine-line");
      expect((await line.boundingBox())!.height).toBeGreaterThanOrEqual(44);
      await expect(page.getByTestId("machine-panel")).toBeHidden();
      await page.screenshot({ path: info.outputPath(`machine-${name}-390-closed.png`) });
      await line.click();
      await expect(page.getByTestId("machine-dialog")).toBeVisible();
      await readable(page, "machine-dialog");
      await page.screenshot({ path: info.outputPath(`machine-${name}-390-open.png`) });
    });
  }
});

// One line on all seven modes, inside the first screen of the demo.
const MODES = [
  ["wall", "/", "g4dn.metal"],
  ["phones", "/?mode=phones", "g4dn.metal"],
  ["potato", "/?mode=potato", "c7g.metal"],
  ["windows", "/?mode=windows", "c7g.metal"],
  ["minecraft", "/?mode=minecraft", "c7g.metal"],
  ["pages", "/?mode=pages", "c7g.metal"],
  ["starts", "/?mode=starts", "c7g.metal"],
] as const;

for (const [size, viewport] of [["wide", { width: 1440, height: 900 }], ["narrow", { width: 390, height: 844 }]] as const) {
  test.describe(`every mode, ${size}`, () => {
    test.use({ viewport });
    for (const [mode, path, type] of MODES) {
      test(`${mode} names its machine`, async ({ page }, info) => {
        await open(page, path);
        const line = page.getByTestId("machine-line");
        await expect(line).toContainText(type);
        await readable(page, "machine-line");
        const box = (await line.boundingBox())!;
        // The wall's is with the words under its picture; every other mode's is under its top row.
        expect(box.y + box.height).toBeLessThanOrEqual(mode === "wall" ? viewport.height : viewport.height / 3);
        await page.screenshot({ path: info.outputPath(`line-${mode}-${size}.png`) });
      });
    }
  });
}
