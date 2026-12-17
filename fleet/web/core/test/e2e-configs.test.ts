import { readdirSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";

// Each e2e spec runs under exactly one Playwright config, the one whose mock serves its mode.
// A spec the wall config picks up by accident runs against a mock with no players of its mode
// and fails on main (potato-line.spec.ts under the wall config, after #2425).
// The emulation below covers the patterns these configs use: regexes tested against a bare file
// name, globs of literal characters and `*`, one testDir of "e2e" with no subdirectory specs.
// Anything else fails the test instead of being judged.

type Matcher = string | RegExp | (string | RegExp)[] | undefined;
type Project = { name?: string; testMatch?: Matcher; testIgnore?: Matcher };
type Config = { testDir?: string; testMatch?: Matcher; testIgnore?: Matcher; projects?: Project[] };

function globToRegExp(glob: string): RegExp {
  if (!/^[A-Za-z0-9._*-]+$/.test(glob)) throw new Error(`unsupported glob ${glob}: extend the emulation`);
  const body = glob.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*/g, "[^/]*").replace(/\?/g, "[^/]");
  return new RegExp(`(^|/)${body}$`);
}

function matches(m: Matcher, file: string): boolean {
  if (m === undefined) return false;
  const list = Array.isArray(m) ? m : [m];
  return list.some((p) => (typeof p === "string" ? globToRegExp(p) : p).test(file));
}

function runs(config: Config, file: string): string[] {
  const projects = config.projects?.length ? config.projects : [{}];
  return projects
    .filter((p) => {
      const match = p.testMatch ?? config.testMatch;
      if (match === undefined) throw new Error("a project without testMatch runs Playwright's default: extend the emulation");
      const ignore = p.testIgnore ?? config.testIgnore;
      return matches(match, file) && !matches(ignore, file);
    })
    .map((p) => p.name ?? "(default)");
}

describe("e2e configs", () => {
  it("every spec runs under exactly one Playwright config", async () => {
    // The configs read their ports at import; nothing is bound here, so any value will do.
    process.env.FLEET_TEST_BASE_PORT ??= "1";
    const root = join(__dirname, "..", "..");
    const specs = readdirSync(join(root, "e2e")).filter((f) => f.endsWith(".spec.ts"));
    expect(specs.length).toBeGreaterThan(5);
    const nested = readdirSync(join(root, "e2e"), { recursive: true, encoding: "utf8" }).filter((f) => f.includes("/") && f.endsWith(".spec.ts"));
    expect(nested).toEqual([]);
    const configs = readdirSync(root).filter((f) => /^playwright(\..+)?\.config\.ts$/.test(f));
    expect(configs.length).toBeGreaterThanOrEqual(8);
    const owners = new Map<string, string[]>();
    for (const name of configs) {
      const config = (await import(join(root, name))).default as Config;
      expect(config.testDir, name).toBe("e2e");
      for (const spec of specs) {
        if (runs(config, spec).length) owners.set(spec, [...(owners.get(spec) ?? []), name]);
      }
    }
    const wrong = specs.filter((s) => (owners.get(s) ?? []).length !== 1).map((s) => `${s}: ${(owners.get(s) ?? []).join(", ") || "no config"}`);
    expect(wrong).toEqual([]);
  });
});
