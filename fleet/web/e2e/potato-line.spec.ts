// The text under a tile of the ring (a state line, or the late catcher's cause after a drop) stays
// inside the stage and off every other tile, for each ring size the page shows and at 320, 360 and
// desktop widths. A drop is put into the page's own store, so the late tile is any tile we choose.

import { expect, test, type Page } from "@playwright/test";
import { admin, openPotato } from "./helpers.ts";

const SIZES = [16, 32, 64, 96];
const WIDTHS: [number, number][] = [[320, 700], [360, 760], [1280, 800]];

async function open(page: Page): Promise<void> {
  await admin("/mock/potato", { cpus: 0, players: 8, size: 8, next_in_ms: 500 });
  await openPotato(page, { late: true });
}

type Seen = { tile: number; late: string | null; problems: string[] }[];

/** For each tile of a ring of `size`, make it the late catcher with the longest cause text and measure every line. */
function sweep(page: Page, size: number, cause_ms: number, version: number): Promise<Seen> {
  return page.evaluate(
    async ({ size, cause_ms, version }) => {
      const { client } = window.__potato!;
      // The rings below are this test's own: nothing more from the coordinator.
      client.stop();
      const frames = () => new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r())));
      const out: { tile: number; late: string | null; problems: string[] }[] = [];
      const stageEl = document.querySelector('[data-testid="potato-stage"]')!;
      for (let player = 0; player < size; player++) {
        const potato = client.getState().accepted!.potato!;
        const state = {
          ...client.getState().accepted!,
          potato: {
            ...potato,
            round: null,
            size,
            players: [],
            next_round_at: Date.now() + 3_600_000,
            last_drop: {
              at: Date.now(), round: 1, size, reason: "not_listening", player, thrower: null, seq: 1, lap: 0, hold_ms: 100,
              stage: "waking", stage_ms: 5, listening_after_ms: null, sleep_stages: {}, wake_stages: {}, detail: "",
              cause: "cpu_wait", cause_ms, cpu_wait_ms: cause_ms, pace: null,
            },
          },
        };
        client.dispatch({ type: "message", text: JSON.stringify({ type: "snapshot", version: version + player, state }), at: Date.now() });
        await frames();
        await frames();
        // the page now shows this drop: the late label belongs to this tile, and only this tile is outlined
        for (let i = 0; i < 200 && document.querySelector<HTMLElement>('[data-testid="potato-late"]')?.dataset["player"] !== String(player); i++) await frames();
        const stage = stageEl.getBoundingClientRect();
        const tiles = [...document.querySelectorAll<HTMLElement>('[data-testid="potato-tile"]')];
        const lines = [...document.querySelectorAll<HTMLElement>(".potato-line")];
        const problems: string[] = [];
        if (tiles.length !== size) problems.push(`${tiles.length} tiles for a ring of ${size}`);
        const late = document.querySelector<HTMLElement>('[data-testid="potato-late"]');
        if (late?.dataset["player"] !== String(player)) problems.push(`the late label is on tile ${late?.dataset["player"]}, not ${player}`);
        if (document.querySelector('[data-testid="potato-tile"][data-late]')?.getAttribute("data-player") !== String(player)) problems.push("the outlined tile is not the late one");
        const ball = document.querySelector('[data-testid="potato-ball"]')?.getBoundingClientRect();
        const hit = (a: DOMRect, c: DOMRect) => a.left < c.right - 1 && c.left < a.right - 1 && a.top < c.bottom - 1 && c.top < a.bottom - 1;
        lines.forEach((l, k) => {
          const b = l.getBoundingClientRect();
          for (const m of lines.slice(k + 1)) if (hit(b, m.getBoundingClientRect())) problems.push(`text of ${l.dataset["player"]} covers the text of ${m.dataset["player"]}`);
          if (ball && hit(b, ball)) problems.push(`text of ${l.dataset["player"]} covers the ball`);
          const who = `${l.classList.contains("late") ? "late" : "line"} of ${l.dataset["player"]} "${l.textContent}"`;
          if (b.left < stage.left - 1 || b.right > stage.right + 1 || b.top < stage.top - 1 || b.bottom > stage.bottom + 1) problems.push(`${who} outside the stage`);
          if (b.left < -1 || b.right > window.innerWidth + 1) problems.push(`${who} outside the viewport`);
          for (const t of tiles) {
            if (t.dataset["player"] === l.dataset["player"]) continue;
            const r = t.getBoundingClientRect();
            if (hit(b, r)) problems.push(`${who} covers tile ${t.dataset["player"]}`);
          }
        });
        out.push({ tile: player, late: lines.find((l) => l.classList.contains("late"))?.textContent ?? null, problems });
      }
      return out;
    },
    { size, cause_ms, version },
  );
}

for (const [width, height] of WIDTHS) {
  test(`a late tile's label and every line stay inside the stage and off the other tiles at ${width} px, in rings of ${SIZES.join(", ")}`, async ({ page }) => {
    await page.setViewportSize({ width, height });
    await open(page);
    let version = 1_000_000_000;
    for (const size of SIZES) {
      // "waited 284 ms for a CPU" is the longest of the four causes' tile texts at three digits of milliseconds
      const seen = await sweep(page, size, 284, (version += 1000));
      expect(seen.find((s) => s.late === null), `ring of ${size}: a late label was drawn for every tile`).toBeUndefined();
      expect(seen.find((s) => s.late !== "waited 284 ms for a CPU")).toBeUndefined();
      const bad = seen.filter((s) => s.problems.length > 0).map((s) => `ring ${size} tile ${s.tile}: ${s.problems.join("; ")}`);
      expect(bad, bad.slice(0, 6).join("\n")).toEqual([]);
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth)).toBeLessThanOrEqual(0);
  });
}
