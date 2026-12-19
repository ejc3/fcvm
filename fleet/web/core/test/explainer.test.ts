import { describe, expect, it } from "vitest";
import {
  EXPLAINER_COOKIE,
  EXPLAINER_COOKIE_MAX_AGE_S,
  EXPLAINER_MODES,
  EXPLAINERS,
  explainedCookie,
  explainedFromCookieHeader,
  explainedValue,
  explainerModeOf,
  explainerOpensItself,
  explainerText,
  parseExplained,
  type ExplainerMode,
} from "../explainer.ts";

const words = (s: string) => s.split(/\s+/).filter((w) => w !== "").length;

describe("the explainer cards", () => {
  it("every mode of the page has a card, and only those", () => {
    expect(Object.keys(EXPLAINERS).sort()).toEqual([...EXPLAINER_MODES].sort());
    expect(EXPLAINER_MODES).toEqual(["wall", "phones", "potato", "windows", "minecraft", "pages", "starts"]);
  });

  it("each card is short: a title, two or three paragraphs, two or three items, and at most 120 words", () => {
    for (const m of EXPLAINER_MODES) {
      const e = EXPLAINERS[m];
      expect(e.title.length, m).toBeGreaterThan(0);
      expect(e.body.length, m).toBeGreaterThanOrEqual(2);
      expect(e.body.length, m).toBeLessThanOrEqual(3);
      expect(e.list.length, m).toBeGreaterThanOrEqual(2);
      expect(e.list.length, m).toBeLessThanOrEqual(3);
      for (const s of [...e.body, ...e.list]) expect(words(s), `${m}: ${s}`).toBeLessThanOrEqual(45);
      const total = [...e.body, ...e.list].reduce((n, s) => n + words(s), 0);
      expect(total, m).toBeLessThanOrEqual(120);
    }
  });

  it("writes plainly: no dashes for punctuation, no selling words, every sentence ends", () => {
    const selling = /\b(blazing|seamless(ly)?|powerful|revolutionary|robust|elegant|lightning|instantly|incredibl[ey]|amazing|magic(al)?|effortless(ly)?|cutting-edge|state-of-the-art|comprehensive)\b/i;
    for (const m of EXPLAINER_MODES) {
      for (const s of explainerText(m)) {
        expect(s, m).not.toMatch(/[\u2013\u2014]| - | -- /);
        expect(s, m).not.toMatch(selling);
        expect(s, m).toBe(s.trim());
      }
      for (const s of [...EXPLAINERS[m].body, ...EXPLAINERS[m].list]) expect(s, `${m}: ${s}`).toMatch(/\.$/);
    }
  });

  it("no two cards repeat a sentence, so each says what is particular to its mode", () => {
    const seen = new Map<string, ExplainerMode>();
    for (const m of EXPLAINER_MODES) {
      for (const s of [...EXPLAINERS[m].body, ...EXPLAINERS[m].list]) {
        expect(seen.get(s), s).toBeUndefined();
        seen.set(s, m);
      }
    }
  });

  it("a ?mode= value maps to its mode, anything else to the wall", () => {
    for (const m of EXPLAINER_MODES) expect(explainerModeOf(m)).toBe(m);
    expect(explainerModeOf(undefined)).toBe("wall");
    expect(explainerModeOf("nope")).toBe("wall");
    expect(explainerModeOf(["phones"])).toBe("wall");
    expect(explainerModeOf("constructor")).toBe("wall");
  });
});

describe("the dismissal cookie", () => {
  it("reads the modes this page writes, in any order, and drops unknown names", () => {
    expect([...parseExplained("phones.minecraft")].sort()).toEqual(["minecraft", "phones"]);
    expect([...parseExplained("minecraft.phones.phones")].sort()).toEqual(["minecraft", "phones"]);
    expect([...parseExplained("wall.tv.starts")].sort()).toEqual(["starts", "wall"]);
    expect([...parseExplained("toString.valueOf")]).toEqual([]);
  });

  it("refuses a value it did not write", () => {
    for (const v of [undefined, null, "", ".", "phones.", ".phones", "phones..wall", "Phones", "phones,wall", "phones wall", "phones%2Ewall", "\"phones\"", "phones;wall", "a".repeat(65), `${EXPLAINER_MODES.join(".")}.x`.repeat(2)]) {
      expect([...parseExplained(v)], String(v)).toEqual([]);
    }
  });

  it("writes a canonical value that reads back as the same set", () => {
    expect(explainedValue(["starts", "phones", "phones", "wall"])).toBe("wall.phones.starts");
    expect(explainedValue([])).toBe("");
    const all = explainedValue(EXPLAINER_MODES);
    expect(all.length).toBeLessThanOrEqual(64);
    expect([...parseExplained(all)]).toEqual([...EXPLAINER_MODES]);
    for (const m of EXPLAINER_MODES) expect([...parseExplained(explainedValue([m]))]).toEqual([m]);
  });

  it("is first-party, for the whole site, kept a year, Lax, and Secure over HTTPS", () => {
    expect(explainedCookie(["potato", "wall"], { secure: true })).toBe(`${EXPLAINER_COOKIE}=wall.potato; Path=/; Max-Age=31536000; SameSite=Lax; Secure`);
    expect(explainedCookie(["potato"], { secure: false })).toBe(`${EXPLAINER_COOKIE}=potato; Path=/; Max-Age=31536000; SameSite=Lax`);
    expect(EXPLAINER_COOKIE_MAX_AGE_S).toBe(365 * 24 * 3600);
    expect(explainedCookie(["wall"], { secure: true })).not.toMatch(/Domain=/i);
  });

  it("finds its value in a cookie string among others", () => {
    expect(explainedFromCookieHeader(`a=1; ${EXPLAINER_COOKIE}=phones.wall; b=2`)).toBe("phones.wall");
    expect(explainedFromCookieHeader(`${EXPLAINER_COOKIE}=wall`)).toBe("wall");
    expect(explainedFromCookieHeader(`x${EXPLAINER_COOKIE}=wall; other=1`)).toBeNull();
    expect(explainedFromCookieHeader("")).toBeNull();
  });

  it("a dismissed mode's card stays closed; another mode's still opens; the deployment setting can keep all closed", () => {
    const d = parseExplained("phones");
    expect(explainerOpensItself("phones", d, undefined)).toBe(false);
    expect(explainerOpensItself("minecraft", d, undefined)).toBe(true);
    expect(explainerOpensItself("minecraft", d, "closed")).toBe(false);
    expect(explainerOpensItself("minecraft", d, "")).toBe(true);
  });
});
