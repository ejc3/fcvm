import { describe, expect, it } from "vitest";
import {
  EXPLAINER_COOKIE_MAX_AGE_S,
  EXPLAINER_MODES,
  EXPLAINERS,
  wallExplainer,
  explainedCookie,
  explainedFrom,
  explainedFromCookieHeader,
  explainerCookieName,
  explainerModeOf,
  explainerOpensItself,
  explainerText,
  type ExplainerMode,
} from "../explainer.ts";
import { KIND_NAME } from "../view.ts";

const words = (s: string) => s.split(/\s+/).filter((w) => w !== "").length;

describe("the explainer cards", () => {
  it("every mode of the page has a card, and only those", () => {
    expect(Object.keys(EXPLAINERS).sort()).toEqual([...EXPLAINER_MODES].sort());
    expect(EXPLAINER_MODES).toEqual(["wall", "phones", "potato", "windows", "minecraft", "pages", "starts", "moves"]);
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

describe("the wall's card", () => {
  it("names every kind of machine the wall's halves run on (core/view.ts KIND_NAME)", () => {
    const text = wallExplainer(true).body.join(" ");
    expect(text).toContain("fcvm VM");
    expect(text).toContain("EC2 machines");
    expect(text).toContain("Lambda environments");
    expect(Object.keys(KIND_NAME).sort()).toEqual(["ec2", "fcvm", "lambda"]);
  });
});

describe("the dismissal cookies", () => {
  it("one cookie per mode, named for it", () => {
    expect(EXPLAINER_MODES.map(explainerCookieName)).toEqual(EXPLAINER_MODES.map((m) => `fleet_explained_${m}`));
  });

  it("reads the modes whose cookie this page wrote, and nothing else", () => {
    expect([...explainedFromCookieHeader("a=1; fleet_explained_phones=1; fleet_explained_minecraft=1; b=2")]).toEqual(["phones", "minecraft"]);
    expect([...explainedFromCookieHeader("fleet_explained_wall=1")]).toEqual(["wall"]);
    for (const h of ["", "fleet_explained_wall=0", "fleet_explained_wall=", "fleet_explained_wall=true", "fleet_explained_wall=1x", "xfleet_explained_wall=1", "fleet_explained_tv=1", "fleet_explained_constructor=1", "fleet_explained_toString=1", "fleet_explained=wall", "fleet_explained_wall"]) {
      expect([...explainedFromCookieHeader(h)], h).toEqual([]);
    }
    const jar: Record<string, string> = { fleet_explained_starts: "1", fleet_explained_pages: "2" };
    expect([...explainedFrom((n) => jar[n])]).toEqual(["starts"]);
  });

  it("is first-party, for the whole site, kept a year, Lax, and Secure over HTTPS", () => {
    expect(explainedCookie("potato", { secure: true })).toBe("fleet_explained_potato=1; Path=/; Max-Age=31536000; SameSite=Lax; Secure");
    expect(explainedCookie("potato", { secure: false })).toBe("fleet_explained_potato=1; Path=/; Max-Age=31536000; SameSite=Lax");
    expect(EXPLAINER_COOKIE_MAX_AGE_S).toBe(365 * 24 * 3600);
    expect(explainedCookie("wall", { secure: true })).not.toMatch(/Domain=/i);
    for (const m of EXPLAINER_MODES) expect([...explainedFromCookieHeader(explainedCookie(m, { secure: true }).split(";")[0]!)]).toEqual([m]);
  });

  it("a dismissed mode's card stays closed; another mode's still opens; the deployment setting can keep all closed", () => {
    const d = explainedFromCookieHeader("fleet_explained_phones=1");
    expect(explainerOpensItself("phones", d, undefined)).toBe(false);
    expect(explainerOpensItself("minecraft", d, undefined)).toBe(true);
    expect(explainerOpensItself("minecraft", d, "closed")).toBe(false);
    expect(explainerOpensItself("minecraft", d, "")).toBe(true);
  });
});
