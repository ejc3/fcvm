import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

// Locator.boundingBox() returns null for an element the page has not laid out yet, and a bare
// `boundingBox()!` then fails as "Cannot read properties of null" on main's potato density test
// (e2e/potato.spec.ts, the swatch read right after the "asleep" text appeared). The potato specs
// read every box through visibleBox() in e2e/helpers.ts, which waits for the element first.
const SPECS = ["potato.spec.ts", "potato-touch.spec.ts"];

describe("the potato specs read an element's box only after it is visible", () => {
  for (const f of SPECS) {
    it(`${f} calls no bare boundingBox()`, () => {
      const code = readFileSync(new URL(`../../e2e/${f}`, import.meta.url), "utf8")
        .split("\n")
        .filter((l) => !l.trimStart().startsWith("//") && !l.trimStart().startsWith("/**"));
      expect(code.filter((l) => /\.boundingBox\(\)/.test(l))).toEqual([]);
    });
  }

  it("visibleBox waits for visibility before it reads the rectangle", () => {
    const src = readFileSync(new URL("../../e2e/helpers.ts", import.meta.url), "utf8");
    const body = src.slice(src.indexOf("export async function visibleBox"));
    expect(body.indexOf("toBeVisible()")).toBeGreaterThan(0);
    expect(body.indexOf("toBeVisible()")).toBeLessThan(body.indexOf("getBoundingClientRect"));
  });
});
