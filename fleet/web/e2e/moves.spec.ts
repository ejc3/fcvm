// The moving VM (`?mode=moves`) against the mock director and VM: the counts this browser makes,
// the silences it measures at a move and a proxy step, what the page says when a socket fails,
// and that nothing shifts or overflows on a phone.

import { expect, test, type Page } from "@playwright/test";
import { mkdirSync } from "node:fs";
import { admin } from "./helpers.ts";

const moves = (body: unknown) => admin("/mock/moves", body);
const count = async (page: Page, id: string) => Number((await page.getByTestId(id).innerText()).replaceAll(",", ""));

/** A picture for review, only when FLEET_SCREENSHOT_DIR is set. */
async function shot(page: Page, name: string): Promise<void> {
  const dir = process.env.FLEET_SCREENSHOT_DIR;
  if (!dir) return;
  mkdirSync(dir, { recursive: true });
  for (const [size, width, height] of [["wide", 1280, 900], ["phone", 390, 1000]] as const) {
    await page.setViewportSize({ width, height });
    await page.screenshot({ path: `${dir}/moves-${name}-${size}.png` });
  }
  await page.setViewportSize({ width: 1280, height: 900 });
}

async function open(page: Page): Promise<void> {
  await page.goto("/?mode=moves");
  await expect.poll(() => count(page, "moves-in-count")).toBeGreaterThan(5);
  await expect(page.getByTestId("moves-move")).toBeEnabled();
}

test.beforeEach(async () => {
  await moves({ reset: true });
});

test("it is linked in the nav, and counts this browser's lines and what the VM reports", async ({ page }) => {
  await open(page);
  await expect(page.getByTestId("mode-moves")).toHaveAttribute("aria-current", "page");
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("This VM migrates between two hosts and its connections stay open.");
  await expect(page.getByTestId("moves-in")).toContainText("0 lost");
  await expect(page.getByTestId("moves-lead")).toContainText("fcvm proxy keeps the address fixed, so 127.0.0.1 reaches it on either host.");
  await expect.poll(() => count(page, "moves-out-count")).toBeGreaterThan(48_000);
  await expect(page.getByTestId("moves-stage")).toHaveAttribute("aria-label", /on host A/);
  await expect(page.getByTestId("moves-stage")).toContainText("build 1a2b3c4");
  await expect(page.getByTestId("moves-out").locator(".note")).toHaveText(/^lines echoed, 0 lost\. Open for 1:\d\d:\d\d\.$/);
  await shot(page, "rest");
});

test("a move of a fraction of a second gets its bar", async ({ page }) => {
  await open(page);
  await moves({ move_ms: 100 });
  await page.getByTestId("moves-move").click();
  await expect(page.locator(".moves-bars i")).toHaveCount(1);
  await expect(page.getByTestId("moves-last")).toContainText(/^The last migration: a gap of 0\.[12]\d s\. No line was lost\.$/);
  await expect(page.getByTestId("moves-lead")).toContainText(/The last migration took 0\.1\d s, from stop to start\.$/);
  // The picture is of a move of 0.3 s.
  await moves({ move_ms: 300, do: "move" });
  await expect(page.locator(".moves-bars i")).toHaveCount(2);
  await expect(page.getByTestId("moves-last")).toContainText(/^The last migration: a gap of 0\.[34]\d s\./);
  await shot(page, "moved");
});

test("a proxy that does not answer is drawn without a build", async ({ page }) => {
  await open(page);
  await moves({ gone: 2 });
  await expect(page.getByTestId("moves-stage")).toContainText("gone");
  await expect(page.getByTestId("moves-stage")).not.toContainText("build 5d6e7f8");
  await expect(page.getByTestId("moves-stage")).toContainText("build 1a2b3c4");
});

test("while a VM is starting none is drawn, and the reason is said", async ({ page }) => {
  await open(page);
  await moves({ refuse: { move: "Machine B cannot be reached" } });
  await moves({ lose_vm: true, start_ms: 600_000 });
  await expect(page.getByTestId("moves-notes")).toHaveText("Machine B cannot be reached.");
  await expect(page.getByTestId("moves-vm")).toHaveCount(0);
  await moves({ refuse: {} });
  await expect(page.getByTestId("moves-notes")).toHaveText("A new VM is starting.");
  await expect(page.getByTestId("moves-vm")).toHaveCount(0);
});

test("a tab hidden for a minute closes the director's socket and not the VM's", async ({ page }) => {
  const sockets: { url: string; closed: boolean }[] = [];
  page.on("websocket", (ws) => {
    const entry = { url: ws.url(), closed: false };
    sockets.push(entry);
    ws.on("close", () => (entry.closed = true));
  });
  const director = () => sockets.filter((s) => s.url.endsWith("/moves/events"));
  const vm = () => sockets.filter((s) => s.url.endsWith("/moves/vm"));
  const show = (state: "hidden" | "visible") =>
    page.evaluate((v) => {
      Object.defineProperty(document, "visibilityState", { configurable: true, get: () => v });
      document.dispatchEvent(new Event("visibilitychange"));
    }, state);
  await page.clock.install();
  await open(page);
  await show("hidden");
  await page.clock.runFor(59_000);
  expect(director().map((s) => s.closed)).toEqual([false]);
  await page.clock.runFor(2000);
  await expect.poll(() => director()[0]!.closed).toBe(true);
  await show("visible");
  await expect.poll(() => director().length).toBe(2);
  await expect(page.getByTestId("moves-move")).toBeEnabled();
  expect(vm().map((s) => s.closed)).toEqual([false]);
});

test("a move silences the lines, loses none, and draws a bar", async ({ page }) => {
  await open(page);
  await moves({ move_ms: 4000 });
  await page.getByTestId("moves-move").click();
  await expect(page.getByTestId("moves-next")).toHaveText("The VM is migrating from host A to B.");
  await expect(page.getByTestId("moves-vm")).toHaveAttribute("data-at", "b");
  await expect(page.getByTestId("moves-move")).toBeDisabled();
  await shot(page, "move");
  await expect(page.getByTestId("moves-last")).toContainText(/^The last migration: a gap of [34]\.\d\d s\. No line was lost\.$/);
  await expect(page.locator(".moves-bars i")).toHaveCount(1);
  await expect(page.getByTestId("moves-in")).toContainText("0 lost");
});

test("a proxy step names the builds, and the other proxy carries", async ({ page }) => {
  await open(page);
  await page.getByTestId("moves-upgrade").click();
  await expect(page.getByTestId("moves-stage")).toContainText("upgrading");
  await shot(page, "proxy");
  await expect(page.getByTestId("moves-last")).toContainText(/^Proxy 1: 1a2b3c4 to 5d6e7f8\. A gap of 0\.\d\d s\. No line was lost\.$/);
  await expect(page.getByTestId("moves-stage")).toHaveAttribute("aria-label", /Proxy 2 carries/);
});

test("a refused command and a reason that stands are said", async ({ page }) => {
  await open(page);
  await moves({ refuse: { upgrade: "Proxy 2 is being replaced" } });
  await expect(page.getByTestId("moves-upgrade")).toBeDisabled();
  await expect(page.getByTestId("moves-notes")).toContainText("Proxy 2 is being replaced.");
  await moves({ refuse: {} });
  await page.getByTestId("moves-move").click();
  await expect(page.getByTestId("moves-move")).toBeEnabled();
  // Within 2 s of a step the director refuses the next one.
  await page.getByTestId("moves-move").click();
  await expect(page.getByTestId("moves-next")).toHaveText("Something else is running.");
});

test("a director that cannot be reached, a full VM and a lost VM are said, and the page comes back", async ({ page }) => {
  await open(page);
  await moves({ director_down: true });
  await expect(page.getByTestId("moves-next")).toHaveText("The director cannot be reached. Trying again.");
  await expect(page.getByTestId("moves-move")).toBeDisabled();
  await moves({ director_down: false });
  await expect(page.getByTestId("moves-move")).toBeEnabled({ timeout: 30_000 });
  await moves({ full: true });
  await expect(page.getByTestId("moves-in")).toContainText("The VM is full. Trying again.");
  await moves({ full: false });
  await expect(page.getByTestId("moves-in")).toContainText("A new connection: the count started again.", { timeout: 30_000 });
  await moves({ new_out: true });
  await expect(page.getByTestId("moves-out")).toContainText("A new connection was opened");
  await moves({ lose_vm: true });
  await expect(page.getByTestId("moves-notes")).toContainText("The VM was lost and a new one started.");
});

test("on a narrow phone nothing overflows, the buttons are 44 px and texts change without moving", async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 780 });
  await open(page);
  const measure = () =>
    page.evaluate(() => {
      const top = (id: string) => Math.round(document.querySelector(`[data-testid=${id}]`)!.getBoundingClientRect().top);
      const nav = document.querySelector("nav.mode-switch")!;
      const main = document.querySelector(".moves-page")!;
      return {
        tops: ["moves-stage", "moves-move", "moves-notes", "moves-in", "moves-out", "moves-silences"].map(top),
        wide: main.scrollWidth > main.clientWidth || nav.scrollWidth > nav.clientWidth + 1 || [...nav.querySelectorAll("a")].some((a) => a.getBoundingClientRect().right > window.innerWidth),
        low: [...document.querySelectorAll(".moves-bar button, nav.mode-switch a")].filter((b) => b.getBoundingClientRect().height < 43.5).length,
      };
    });
  const before = await measure();
  expect(before.wide).toBe(false);
  expect(before.low).toBe(0);
  await moves({ refuse: { upgrade: "Proxy 2 is being replaced", kill: "Machine B cannot be reached, so nothing is killed" } });
  await moves({ lose_vm: true });
  await expect(page.getByTestId("moves-notes")).toContainText("lost");
  expect((await measure()).tops).toEqual(before.tops);
  await moves({ director_down: true });
  await expect(page.getByTestId("moves-next")).toContainText("cannot be reached");
  expect((await measure()).tops).toEqual(before.tops);
});

test("a page that finds the machines stopped has them started, and says so", async ({ page }) => {
  let asked = 0;
  await page.route("**/moves/wake", (route) => {
    asked++;
    return route.fulfill({ headers: { "access-control-allow-origin": "*" }, json: { v: 1, state: "starting" } });
  });
  await moves({ director_down: true });
  await page.goto("/?mode=moves");
  await expect(page.getByTestId("moves-next")).toContainText("They are starting, which takes a minute or two.");
  expect(asked).toBe(1);
  await moves({ director_down: false });
  await expect(page.getByTestId("moves-move")).toBeEnabled({ timeout: 30_000 });
  await expect(page.getByTestId("moves-next")).not.toContainText("starting");
});

test("the drawing's text is 14 px or more and inside its box at every width", async ({ page }) => {
  await open(page);
  await moves({ gone: 2 });
  await expect(page.getByTestId("moves-stage")).toContainText("gone");
  for (const width of [360, 760, 1100, 1179, 1180, 1280]) {
    await page.setViewportSize({ width, height: 900 });
    const bad = () =>
      page.locator(".moves-body svg").evaluateAll((all) => {
        return (all as SVGSVGElement[]).flatMap((svg) => [...svg.querySelectorAll("text")]).flatMap((text) => {
          const scale = text.ownerSVGElement!.getScreenCTM()!.a;
          const px = parseFloat(getComputedStyle(text).fontSize) * scale;
          const box = (text.parentElement === text.ownerSVGElement ? null : text.parentElement!.querySelector("rect"))?.getBoundingClientRect();
          const own = text.getBoundingClientRect();
          const out = box !== undefined && (own.left < box.left || own.right > box.right);
          return px < 13.99 || out ? [`${text.textContent}: ${px.toFixed(1)} px${out ? ", outside" : ""}`] : [];
        });
      });
    await expect.poll(bad, `at ${width}`).toEqual([]);
  }
});

test("the steps follow a migration, and can be played slowly or held", async ({ page }) => {
  await open(page);
  const step = page.getByTestId("moves-how").locator("[aria-current=step]");
  const stage = page.getByTestId("moves-stage");
  await expect(step).toContainText("1. Host A runs the VM");
  await moves({ move_ms: 4000, do: "move" });
  await expect(step).toContainText("4. Host B starts it");
  await expect(step).toContainText("1. Host B runs the VM", { timeout: 15_000 });
  await page.getByTestId("moves-how-mode").click();
  await expect(step).toContainText("3. The changes go to Host A", { timeout: 15_000 });
  await expect(stage).toHaveAttribute("data-step", "3");
  await shot(page, "slow");
  await page.getByRole("button", { name: /stops and saves it/ }).click();
  await expect(stage).toHaveAttribute("data-step", "2");
  await expect(page.getByTestId("moves-vm")).toHaveText("stopped");
  await page.getByTestId("moves-how-mode").click();
  await expect(step).toContainText("1. Host B runs the VM");
});

test("a network term shows its own meaning under the mouse, the focus or a finger, inside the page", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 900 });
  await open(page);
  const tip = page.getByRole("tooltip");
  const terms = page.getByTestId("moves-ha").getByRole("button");
  await expect(tip).toHaveCount(0);
  for (let i = 0; i < (await terms.count()); i++) {
    await terms.nth(i).hover();
    await expect(tip).toHaveCount(1);
    await expect(tip).toBeInViewport({ ratio: 1 });
  }
  const bfd = terms.filter({ hasText: "BFD" });
  await bfd.hover();
  await expect(tip).toContainText("Bidirectional Forwarding Detection");
  await shot(page, "term");
  await page.setViewportSize({ width: 390, height: 900 });
  // Onto the tip, which stays, and away from both.
  await bfd.hover();
  await tip.hover();
  await expect(tip).toContainText("Bidirectional");
  await page.mouse.move(2, 2);
  await expect(tip).toHaveCount(0);
  // By the keyboard, with one meaning at a time; the word always names its meaning to a screen reader.
  await terms.first().focus();
  await page.keyboard.press("Tab");
  await expect(tip).toHaveCount(1);
  await expect(tip).toContainText("A route for exactly one");
  await expect(bfd).toHaveAccessibleDescription(/Bidirectional Forwarding Detection/);
  await page.keyboard.press("Escape");
  await expect(tip).toHaveCount(0);
  // Under the word where there is no room over it.
  await bfd.evaluate((e) => e.scrollIntoView({ block: "start" }));
  await bfd.hover();
  await expect(tip).toBeInViewport({ ratio: 1 });
});

test.describe("with a finger", () => {
  test.use({ hasTouch: true, viewport: { width: 390, height: 844 } });
  test("a tap shows a term's meaning, and another tap or one elsewhere hides it", async ({ page }) => {
    await open(page);
    const tip = page.getByRole("tooltip");
    const bfd = page.getByTestId("moves-ha").getByRole("button", { name: "BFD" });
    await bfd.tap();
    await expect(tip).toContainText("Bidirectional Forwarding Detection");
    await bfd.tap();
    await expect(tip).toHaveCount(0);
    await bfd.tap();
    await expect(tip).toHaveCount(1);
    await page.getByRole("heading", { name: "You to the VM" }).tap();
    await expect(tip).toHaveCount(0);
  });

  test("on a phone a step that is played or picked is told under the drawing, in view", async ({ page }) => {
    await open(page);
    const told = page.getByTestId("moves-next");
    await page.getByTestId("moves-slowly").tap();
    await expect(told).toContainText("1. Host A runs the VM.");
    await expect(page.getByTestId("moves-vm")).toBeInViewport();
    await expect(told).toBeInViewport({ ratio: 1 });
    await page.getByTestId("moves-how").getByRole("button", { name: "3. The changes go to Host B" }).tap();
    await expect(told).toContainText("Straight from host to host.");
    await expect(page.getByTestId("moves-vm")).toBeInViewport();
    await expect(told).toBeInViewport({ ratio: 1 });
  });
});

test("the router's links say which BGP route it takes, also while a proxy is killed", async ({ page }) => {
  await open(page);
  const [one, two] = [page.getByTestId("moves-bgp-1"), page.getByTestId("moves-bgp-2")];
  await expect(one).toHaveText("BGP, route in use");
  await expect(two).toHaveText("BGP, standby route");
  await page.getByTestId("moves-kill").click();
  await expect(one).toHaveText("BGP, not in use");
  await expect(two).toHaveText("BGP, route in use");
  await shot(page, "bgp");
});

test("reduced motion stops the flow and the VM's slide", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await open(page);
  await page.getByTestId("moves-how-mode").click();
  await expect(page.getByTestId("moves-stage")).toHaveAttribute("data-step", "3", { timeout: 15_000 });
  const motion = await page.evaluate(() => [getComputedStyle(document.querySelector(".moves-stage .flow")!).animationName, getComputedStyle(document.querySelector(".moves-vm")!).animationName, getComputedStyle(document.querySelector(".moves-changes")!).transitionDuration]);
  expect(motion).toEqual(["none", "none", "0s"]);
});
