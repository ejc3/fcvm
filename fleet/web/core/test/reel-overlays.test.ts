import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { COMPONENTS, HIDDEN_SELECTORS, HIDE_CSS } from "../../scripts/reel-overlays.ts";

const WALL_DIR = new URL("../../app/_wall/", import.meta.url);
const read = (f: string) => readFileSync(new URL(f, WALL_DIR), "utf8");

/** The `./X.tsx` components the wall page imports. */
function wallComponents(): string[] {
  return [...read("Wall.tsx").matchAll(/from "\.\/([A-Za-z]+\.tsx)"/g)].map((m) => m[1]!).sort();
}

describe("the reel recorder hides every overlay the wall draws", () => {
  it("every component the wall imports is classified, so a new overlay has to be added to the list", () => {
    expect(wallComponents()).toEqual(Object.keys(COMPONENTS).sort());
  });

  it("each overlay component is covered by selectors the recorder hides", () => {
    for (const [file, c] of Object.entries(COMPONENTS)) {
      if (c.role === "scene") expect(c.hides, file).toEqual([]);
      else {
        expect(c.hides.length, file).toBeGreaterThan(0);
        for (const s of c.hides) expect(HIDDEN_SELECTORS, `${file} hides ${s}`).toContain(s);
      }
    }
  });

  it("every hidden selector is a class a rendered component still sets, so a rename cannot leave the list stale", () => {
    const source = ["Wall.tsx", ...Object.keys(COMPONENTS)].map(read).join("\n");
    for (const s of HIDDEN_SELECTORS) {
      expect(s, s).toMatch(/^\.[a-z-]+$/);
      const c = s.slice(1);
      expect(source, s).toMatch(new RegExp(`className=(?:"|\\{\`)(?:[a-z-]+ )*${c}[ "\`$]`));
    }
  });

  it("every element Wall's fragment returns over the canvas is the canvas, the wall, a classified component or a hidden class", () => {
    const wall = read("Wall.tsx");
    const body = wall.slice(wall.indexOf("  return (\n    <>\n      <canvas"));
    const top = [...body.matchAll(/^ {6,8}(?:\{[^\n]*?)?<([A-Za-z]+)(?: className=(?:"([^"]+)"|\{`([a-z-]+)))?/gm)].map((m) => ({ tag: m[1]!, cls: m[2] ?? m[3] }));
    expect(top.length).toBeGreaterThan(9);
    for (const t of top) {
      const ok = t.tag === "canvas" || t.cls === "wall" || `${t.tag}.tsx` in COMPONENTS || (t.cls !== undefined && HIDDEN_SELECTORS.includes(`.${t.cls.split(" ")[0]}`));
      expect(ok, `${t.tag} ${t.cls ?? ""}`).toBe(true);
    }
  });

  it("the roots the wall puts over the canvas are all hidden", () => {
    const wall = read("Wall.tsx");
    const roots = ["hud-top", "hud-bottom", "key-grid", "phone", "toast", "hint", "verify-pop"];
    for (const r of roots) {
      expect(wall, r).toContain(`className="${r}"`);
      expect(HIDDEN_SELECTORS, r).toContain(`.${r}`);
    }
    expect(read("Overlays.tsx")).toContain('className="layer"');
  });

  it("the injected style hides each one with display none", () => {
    for (const s of HIDDEN_SELECTORS) expect(HIDE_CSS).toContain(s);
    expect(HIDE_CSS).toContain("display: none !important");
  });

  it("the canvas the scene is drawn on is not hidden", () => {
    for (const s of HIDDEN_SELECTORS) expect("canvas.frames.stage".includes(s.slice(1))).toBe(false);
    expect(HIDDEN_SELECTORS).not.toContain(".stage");
    expect(HIDDEN_SELECTORS).not.toContain(".frames");
    expect(HIDDEN_SELECTORS).not.toContain(".wall");
  });
});
