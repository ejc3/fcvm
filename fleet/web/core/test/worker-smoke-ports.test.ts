import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

const script = readFileSync(new URL("../../scripts/worker-smoke.sh", import.meta.url), "utf8");

/** The shell's value for `$port`-based arithmetic words in worker-smoke.sh. */
const BASE = 24110;

/** Each `wrangler dev` command line, with its backslash continuations joined. */
function wranglerCommands(): string[] {
  return script
    .replace(/\\\n\s*/g, " ")
    .split("\n")
    .filter((l) => /pnpm exec wrangler dev /.test(l));
}

/** Names the script gives to ports, as offsets from $port. */
function offsets(): Record<string, number> {
  const out: Record<string, number> = { port: 0 };
  for (const m of script.matchAll(/^(\w*_?port)=\$\(\(port \+ (\d+)\)\)$/gm)) out[m[1]!] = Number(m[2]);
  return out;
}

function resolve(word: string, names: Record<string, number>): number {
  const m = /^"?\$(\w+)(?:\s*\+\s*(\d+))?"?$/.exec(word);
  if (!m) throw new Error(`cannot resolve ${word}`);
  const off = names[m[1]!];
  if (off === undefined) throw new Error(`unknown port variable ${m[1]}`);
  return BASE + off + Number(m[2] ?? 0);
}

describe("worker-smoke.sh chooses every port its wrangler dev processes open", () => {
  const range = /uses <port> to <port>\+(\d+)/.exec(script);

  it("declares its range in the usage line", () => {
    expect(range).not.toBeNull();
  });

  it("passes each wrangler dev an explicit --port and --inspector-port, all distinct and inside the range", () => {
    const names = offsets();
    const cmds = wranglerCommands();
    expect(cmds.length).toBe(2);
    const used: number[] = [];
    for (const c of cmds) {
      for (const flag of ["--port", "--inspector-port"]) {
        const m = new RegExp(`${flag} (\\S+)`).exec(c);
        expect(m, `${flag} in: ${c}`).not.toBeNull();
        used.push(resolve(m![1]!, names));
      }
    }
    // The stand-in coordinator's port is the third port the script serves on.
    used.push(resolve("$coord_port", names));
    expect(new Set(used).size, `ports ${used.join(", ")}`).toBe(used.length);
    const max = Number(range![1]);
    for (const p of used) {
      expect(p).toBeGreaterThanOrEqual(BASE);
      expect(p).toBeLessThanOrEqual(BASE + max);
    }
  });
});
