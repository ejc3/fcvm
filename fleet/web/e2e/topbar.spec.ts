// The top row of every mode (the views and the controls at its other end) on
// phone and desktop screens (#2099): each control lies wholly inside the viewport, the page
// does not scroll sideways, the mode switch hides no link behind its own scroll, and on a
// touch screen each control is at least 44 px tall. The modes are read from the switch the
// wall page draws, so a mode added to it is covered without a change here.
import { expect, test, type Page } from "@playwright/test";
import { mkdirSync } from "node:fs";
import { admin } from "./helpers.ts";

const SIZES = [
  { name: "phone-390", width: 390, height: 844, touch: true },
  { name: "phone-360", width: 360, height: 780, touch: true },
  { name: "narrow-701", width: 701, height: 900, touch: false },
  { name: "narrow-761", width: 761, height: 900, touch: false },
  { name: "narrow-861", width: 861, height: 800, touch: false },
  { name: "narrow-901", width: 901, height: 800, touch: false },
  { name: "narrow-921", width: 921, height: 800, touch: false },
  { name: "narrow-941", width: 941, height: 800, touch: false },
  { name: "desktop-1280", width: 1280, height: 800, touch: false },
  { name: "desktop-1728", width: 1728, height: 996, touch: false },
];

const TOP_CONTROLS = "header a, header button, header [role=button], .hud-top a, .hud-top button, .hud-top [role=button], nav.mode-switch a, nav.mode-switch button, [data-testid=explainer-open]";

async function modes(page: Page): Promise<string[]> {
  await page.goto("/");
  const hrefs = await page.locator("nav.mode-switch a.mode-link").evaluateAll((as) => as.map((a) => (a as HTMLAnchorElement).getAttribute("href") ?? ""));
  expect(hrefs.length).toBeGreaterThanOrEqual(5);
  return hrefs;
}

test("the views are linked in their order", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator("nav.mode-switch a.mode-link")).toHaveText(["Wall", "Phones", "Starts", "Potato", "Windows", "Minecraft", "Pages", "Migrate"]);
});

for (const size of SIZES) {
  test.describe(size.name, () => {
    test.use({ viewport: { width: size.width, height: size.height }, hasTouch: size.touch, isMobile: size.touch });

    test("every top-bar control of every mode is inside the viewport", async ({ page }) => {
      const hrefs = await modes(page);
      const shots = process.env.FLEET_TOPBAR_SHOTS;
      if (shots) mkdirSync(shots, { recursive: true });
      const faults: string[] = [];
      for (const href of hrefs) {
        await page.goto(href);
        await expect(page.locator("nav.mode-switch")).toBeVisible();
        const top = (await page.locator("nav.mode-switch").boundingBox())!.y;
        // At most under two rows of the narrowest phone's name and controls, and over the picture.
        if (top > 110) faults.push(`${href}: the links to the other pages start ${Math.round(top)} px down, not at the top`);
        // The controls that arrive with the fleet's first snapshot are awaited, so the
        // measurement below always includes them.
        if (href === "/") await expect(page.getByTestId(size.touch ? "phone-play" : "play")).toBeVisible();
        // Live joins the row once the picture is, and "Get your own GPU" once the fleet lends them
        if (href === "/") await expect(page.locator("header").getByTestId("live")).toHaveCount(1, { timeout: 20_000 });
        if (href === "/" && !size.touch) await expect(page.locator("header .btn.accent")).toBeVisible();
        if (href.includes("phones")) await expect(page.getByTestId("phones-zoom")).toBeVisible();
        if (href.includes("minecraft")) await expect(page.getByTestId("mc-join")).toBeVisible();
        if (shots) await page.screenshot({ path: `${shots}/${size.name}-${href.replace(/\W+/g, "_")}.png` });
        const report = await page.evaluate(
          ([sel, coarse]) => {
            const out: string[] = [];
            const w = window.innerWidth;
            const seen = new Set<Element>();
            for (const el of Array.from(document.querySelectorAll(sel as string))) {
              if (seen.has(el)) continue;
              seen.add(el);
              const r = el.getBoundingClientRect();
              const cs = getComputedStyle(el);
              if (r.width === 0 || r.height === 0 || cs.visibility === "hidden" || cs.display === "none") continue;
              const name = `${el.tagName.toLowerCase()}[${el.getAttribute("data-testid") ?? el.textContent?.trim().slice(0, 20)}]`;
              if (r.left < -0.5 || r.right > w + 0.5) out.push(`${name} spans x ${Math.round(r.left)}..${Math.round(r.right)} of ${w}`);
              if (coarse && r.height < 43.5) out.push(`${name} is ${Math.round(r.height)} px tall`);
            }
            // nothing in the row runs into the thing beside it
            const row = Array.from(document.querySelectorAll("header .site, header h1, header .live, header button, header a, [data-testid=explainer-open]")).map((el) => ({ el, r: el.getBoundingClientRect() })).filter(({ r }) => r.width > 0 && r.height > 0);
            row.forEach((a, i) => {
              for (const b of row.slice(i + 1)) {
                const x = Math.min(a.r.right, b.r.right) - Math.max(a.r.left, b.r.left);
                const y = Math.min(a.r.bottom, b.r.bottom) - Math.max(a.r.top, b.r.top);
                if (x > 0.5 && y > 0.5) out.push(`${a.el.className || a.el.tagName} and ${b.el.className || b.el.tagName} share ${Math.round(x)} x ${Math.round(y)} px`);
              }
            });
            const nav = document.querySelector("nav.mode-switch");
            if (nav && nav.scrollWidth > nav.clientWidth + 1) out.push(`mode switch scrolls inside itself (${nav.scrollWidth} > ${nav.clientWidth})`);
            if (document.documentElement.scrollWidth > w) out.push(`page scrolls sideways (${document.documentElement.scrollWidth} > ${w})`);
            return out;
          },
          [TOP_CONTROLS, size.touch] as const,
        );
        for (const f of report) faults.push(`${href}: ${f}`);
      }
      expect(faults, `${size.name}\n${faults.join("\n")}`).toEqual([]);
    });
  });
}

/** Everything the pages write around their picture: the row's parts, the caption, the facts, the halves' names and the wall's bottom row. */
const WRITTEN = [
  ".site", "h1", ".mode-link", "header button", "header a:not(.mode-link)",
  "[data-testid=live]", "[data-testid=viewers]", "[data-testid=landing-line]", ".side-tag", ".lines", "[data-testid=restart-all]", ".info > *",
  ".facts", ".fine",
  "[data-testid=phones-stage]", "[data-testid=win-stage]", "[data-testid=mc-stage]", "[data-testid=potato-stage]",
].join(", ");
/** What stands inside a page's stage: each keeps off the others, and off everything above but the stage it is in. */
const INSIDE = [".win-hit", ".win-caption", ".mc-tile", ".mc-caption", ".mc-head .servers", ".mc-field-scroll", ".mc-field-readout", ".mc-field-legend"].join(", ");

test.describe("the row and the caption", () => {
  test("no two of the row's parts, the labels, the facts and the caption touch, and the row is the same on every page", async ({ page }) => {
    test.setTimeout(300_000);
    const hrefs = await modes(page);
    const faults: string[] = [];
    const resize = async (servers: number) => {
      const r = await fetch(`http://127.0.0.1:${process.env["FLEET_E2E_COORD_PORT"]}/mock/minecraft`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ servers, per_host: 64 }) });
      expect(r.ok).toBe(true);
    };
    for (const width of [1024, 1280, 1440, 1920]) {
      await page.setViewportSize({ width, height: 800 });
      const row = new Set<string>();
      // Minecraft twice: every server a tile, and more servers than have one
      for (const href of [...hrefs, "/?mode=minecraft#many"]) {
        const many = href.endsWith("#many");
        await resize(many ? 128 : 4);
        await page.goto("about:blank");
        await page.goto(href);
        await expect(page.locator("nav.mode-switch")).toBeVisible();
        if (href === "/") {
          await expect(page.getByTestId("side-ec2")).toBeVisible();
          await expect(page.getByTestId("live")).toBeVisible();
          await expect(page.getByTestId("half-line")).toBeVisible();
        }
        if (href.includes("windows")) await expect(page.getByTestId("win-up")).toBeVisible();
        if (href.includes("minecraft")) await expect(page.locator(many ? ".mc-field-canvas" : ".mc-tile").first()).toBeVisible();
        if (many) await expect(page.locator(".mc-tile")).toHaveCount(6);
        const got = await page.evaluate(([sel, inside]) => {
          /** Where an element draws: its box, less what a clip takes from its top and bottom. */
          const shape = (el: Element) => {
            const r = el.getBoundingClientRect();
            const [top = 0, , bottom = top] = (/^inset\((.*)\)$/.exec(getComputedStyle(el).clipPath)?.[1] ?? "0").split(" ").map(Number.parseFloat);
            return new DOMRect(r.x, r.y + top, r.width, r.height - top - bottom);
          };
          const parts = [...document.querySelectorAll<HTMLElement>(`${sel}, ${inside}`)]
            .map((el) => ({ el, r: shape(el), name: el.dataset["testid"] ?? (el.className || el.tagName) }))
            // drawn, and not a thing kept for a screen reader alone
            .filter(({ el, r }) => r.width > 2 && r.height > 2 && getComputedStyle(el).visibility !== "hidden");
          const touching: string[] = [];
          parts.forEach((a, i) => {
            for (const b of parts.slice(i + 1)) {
              if (a.el.contains(b.el) || b.el.contains(a.el)) continue;
              // the tiles' edges are under the picture's labels by nature; they keep off the row and the caption
              if ([a, b].some((x) => x.name === "lines") && ![a, b].some((x) => x.el.closest("header, footer"))) continue;
              if ([a, b].some((x) => x.name.endsWith("-stage")) && [a, b].some((x) => x.el.matches(inside) || x.el.closest(".mc-head"))) continue;
              const w = Math.min(a.r.right, b.r.right) - Math.max(a.r.left, b.r.left);
              const h = Math.min(a.r.bottom, b.r.bottom) - Math.max(a.r.top, b.r.top);
              if (w > 0.5 && h > 0.5) touching.push(`${a.name} and ${b.name} share ${Math.round(w)} x ${Math.round(h)} px`);
            }
          });
          const links = [...document.querySelectorAll(".mode-link")].map((el) => el.getBoundingClientRect());
          return { touching, links: links.map((r) => [r.left, r.top, r.width, r.height].map(Math.round).join(",")).join(" ") };
        }, [WRITTEN, INSIDE] as const);
        for (const t of got.touching) faults.push(`${href} at ${width}: ${t}`);
        row.add(got.links);
      }
      if (row.size !== 1) faults.push(`at ${width} the views' links stand in ${row.size} different places: ${[...row].join(" | ")}`);
    }
    await resize(4);
    expect(faults, faults.join("\n")).toEqual([]);
  });
});

// While the fleet wakes, the waking card, the mode's caption, the page's message boxes and the
// view links each keep their own room (#3124): none covers another and none is cut off.
const WAKE_SIZES = SIZES.filter((s) => ["phone-390", "phone-360", "desktop-1728"].includes(s.name));
const WAKE_BOXES = "[data-testid=sleep-card], .page-caption, .pages-title, nav.mode-switch, [data-testid$=-empty], [data-testid=no-video], [data-testid^=banner-], [data-testid=phones-banner], [data-testid=win-banner]";

async function crowded(page: Page): Promise<string[]> {
  return page.evaluate((sel) => {
    const out: string[] = [];
    const boxes = Array.from(document.querySelectorAll<HTMLElement>(sel))
      .map((el) => ({ el, r: el.getBoundingClientRect(), name: el.dataset["testid"] ?? el.className.split(" ")[0] }))
      .filter(({ el, r }) => r.width > 0 && r.height > 0 && getComputedStyle(el).visibility !== "hidden");
    boxes.forEach((a, i) => {
      if (a.r.left < -0.5 || a.r.right > window.innerWidth + 0.5) out.push(`${a.name} leaves the screen sideways`);
      if (a.el.scrollHeight > a.el.clientHeight + 1 && getComputedStyle(a.el).overflowY !== "visible") out.push(`${a.name} scrolls inside itself`);
      // Below the fold is fine only where the viewer can scroll to it.
      let scrolls = false;
      for (let up: HTMLElement | null = a.el.parentElement; up !== null; up = up.parentElement) {
        const o = getComputedStyle(up).overflowY;
        if (up.scrollHeight > up.clientHeight + 1 && (o === "auto" || o === "scroll" || (up === document.documentElement && o === "visible" && getComputedStyle(document.body).overflowY !== "hidden"))) scrolls = true;
      }
      if (!scrolls && (a.r.top < -0.5 || a.r.bottom > window.innerHeight + 0.5)) out.push(`${a.name} is off the screen: y ${Math.round(a.r.top)}..${Math.round(a.r.bottom)} of ${window.innerHeight}`);
      for (let up = a.el.parentElement; up !== null && up !== document.body; up = up.parentElement) {
        // A box that scrolls can still be read; one that hides its overflow cuts it.
        if (!["hidden", "clip"].includes(getComputedStyle(up).overflowY)) continue;
        const u = up.getBoundingClientRect();
        if (a.r.top < u.top - 0.5 || a.r.bottom > u.bottom + 0.5) out.push(`${a.name} is cut off by ${up.className}: ${Math.round(a.r.height)} px in ${Math.round(u.height)} px`);
      }
      for (const b of boxes.slice(i + 1)) {
        if (a.el.contains(b.el) || b.el.contains(a.el)) continue;
        const x = Math.min(a.r.right, b.r.right) - Math.max(a.r.left, b.r.left);
        const y = Math.min(a.r.bottom, b.r.bottom) - Math.max(a.r.top, b.r.top);
        if (x > 0.5 && y > 0.5) out.push(`${a.name} and ${b.name} overlap by ${Math.round(x)}x${Math.round(y)} px`);
      }
    });
    return out;
  }, WAKE_BOXES);
}

/** As a real fleet that sleeps: no host is up, so the coordinator lists none of these modes' machines yet. */
async function listNoMachines(page: Page): Promise<void> {
  const unlisted = ["phones", "windows", "minecraft"];
  await page.routeWebSocket(/\/live$/, (ws) => {
    const server = ws.connectToServer();
    ws.onMessage((m) => server.send(m));
    server.onMessage((m) => {
      if (typeof m !== "string") return ws.send(m);
      const msg = JSON.parse(m) as { type: string; state?: Record<string, unknown>; set?: [string[], unknown][] };
      for (const mode of unlisted) delete msg.state?.[mode];
      if (msg.set) msg.set = msg.set.filter(([path]) => !unlisted.includes(path[0] ?? ""));
      ws.send(JSON.stringify(msg));
    });
  });
}

test.describe("while the fleet wakes", () => {
  // A wake long enough to look at every page inside it.
  test.beforeAll(async () => {
    await admin("/mock/power", { sleep: true, hold: true });
    await admin("/mock/power", { wake_ms: 600_000, wake: true });
  });
  test.afterAll(async () => {
    await admin("/mock/power", { wake_ms: 1 });
  });

  for (const size of WAKE_SIZES) {
    for (const { decodes, listed } of [{ decodes: true, listed: true }, { decodes: false, listed: true }, { decodes: true, listed: false }, { decodes: false, listed: false }]) {
      test.describe(`${size.name}${decodes ? "" : ", no H.264"}${listed ? "" : ", no machines listed"}`, () => {
        test.use({ viewport: { width: size.width, height: size.height }, hasTouch: size.touch, isMobile: size.touch });

        test("the waking card covers nothing and nothing cuts it off, in every mode", async ({ page }) => {
          if (!decodes) {
            await page.addInitScript(() => {
              if (typeof VideoDecoder !== "undefined") VideoDecoder.isConfigSupported = async (config) => ({ supported: false, config });
            });
          }
          if (!listed) await listNoMachines(page);
          const shots = process.env.FLEET_TOPBAR_SHOTS;
          if (shots) mkdirSync(shots, { recursive: true });
          const faults: string[] = [];
          // The moving VM has no fleet to wake.
          for (const href of (await modes(page)).filter((h) => !h.includes("moves"))) {
            await page.goto(href);
            await expect(page.getByTestId("sleep-card")).toContainText("WAKING");
            if (!decodes && /phones|windows/.test(href)) await expect(page.getByTestId(/^(phones|win)-banner$/)).toBeVisible();
            if (!listed && /phones|windows|minecraft/.test(href)) await expect(page.getByTestId(/^(phones|win|mc)-empty$/)).toBeVisible();
            if (!decodes && href === "/") await expect(page.getByTestId("banner-decode")).toBeVisible();
            if (shots) await page.screenshot({ path: `${shots}/waking-${size.name}-${decodes}-${listed}-${href.replace(/\W+/g, "_")}.png` });
            faults.push(...(await crowded(page)).map((f) => `${href}: ${f}`));
          }
          expect(faults).toEqual([]);
        });
      });
    }
  }
});
