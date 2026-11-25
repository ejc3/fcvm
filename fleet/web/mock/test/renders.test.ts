// The mock renders host (pages mode): its frame socket's messages carry the contract's fields and
// no others, its images are what the contract says, and its overlay intents refuse as the
// coordinator's vector does.
//
// CONTRACT names where the message fields come from. Until the frame server's PR puts the frame
// socket into fleet/PROTOCOL.md it is a copy of the contract written for both PRs; once
// PROTOCOL.md carries the same examples, this one line becomes
//   const CONTRACT = { file: new URL("../../../PROTOCOL.md", import.meta.url), heading: "#### The frame socket" };
// (with the heading PROTOCOL.md gives the subsection).
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { WebSocket } from "ws";
import { parseFrameMsg } from "../../core/pages-frames.ts";
import { parseRenders, parseRendersReport } from "../../core/protocol.ts";
import { MOCK_PAGES, MockRenders } from "../renders.ts";

const CONTRACT = { file: new URL("./fixtures/frames-contract.md", import.meta.url), heading: "## Messages" };

/**
 * Each message's field names, from the section's bullets: every `"name":` in a code span, a name
 * list such as `{"id","url"}`, and a code span that is one quoted name (a field the prose names).
 */
function contractFields(file: URL, heading: string): Record<string, Set<string>> {
  const md = readFileSync(file, "utf8");
  const start = md.indexOf(`${heading}\n`);
  if (start < 0) throw new Error(`no section ${heading}`);
  const level = heading.match(/^#+/)![0].length;
  const rest = md.slice(start + heading.length + 1);
  const end = rest.search(new RegExp(`^#{1,${level}} `, "m"));
  const section = end < 0 ? rest : rest.slice(0, end);
  const out: Record<string, Set<string>> = {};
  for (const bullet of section.split(/\n(?=- `)/)) {
    const m = /^- `(\w+)`/.exec(bullet);
    if (!m) continue;
    const names = (out[m[1]!] ??= new Set(["type"]));
    for (const span of bullet.match(/`[^`]+`/g) ?? []) {
      for (const k of span.matchAll(/"(\w+)"\s*:/g)) names.add(k[1]!);
      for (const list of span.matchAll(/\{("\w+"(?:,"\w+")+)\}/g)) for (const k of list[1]!.matchAll(/"(\w+)"/g)) names.add(k[1]!);
      const one = /^`"(\w+)"`$/.exec(span);
      if (one) names.add(one[1]!);
    }
  }
  return out;
}

/** The report's fields: the coordinator's vector's host report, and PROTOCOL.md's fields the vector does not set. */
function reportFields(): Set<string> {
  const vector = JSON.parse(readFileSync(new URL("../../../core/tests/vectors/46_renders.json", import.meta.url), "utf8")) as { events: { msg?: Record<string, unknown> }[] };
  const shapes = new Set<string>();
  const walk = (v: unknown, at: string) => {
    if (v !== null && typeof v === "object") {
      for (const [k, x] of Array.isArray(v) ? v.map((y) => ["[]", y] as const) : Object.entries(v)) walk(x, at === "" ? k : `${at}.${k}`);
    }
    shapes.add(at);
  };
  for (const e of vector.events) if (e.msg?.["type"] === "renders") walk(e.msg, "");
  // PROTOCOL.md, "Pages mode", the host's summary: fields the vector's report leaves out.
  for (const s of ["frame_url_v4", "sides.*.setup", "sides.*.setup.vcpus", "sides.*.setup.memory_mib", "sides.*.setup.page_size", "sides.*.setup.recycle_mib", "tiles.[].reason", "overlay_seq"]) shapes.add(s);
  return new Set([...shapes].map(anySide));
}

/** One side's fields are the other's (PROTOCOL.md describes a side once, for both). */
const anySide = (p: string) => p.replace(/^sides\.(fcvm|kitesurf)/, "sides.*");

let r: MockRenders;
let now = 1_795_600_000_000;
const t0 = Date.now();
const host = { now: () => now + (Date.now() - t0), later: (ms: number, fn: () => void) => setTimeout(fn, ms), markDirty: () => 0, awake: () => true, refusedWords: ["forbidden"], checkMs: 0 };

function collect(url: string, ms: number, headers: Record<string, string> = {}, want?: number): Promise<{ msgs: Record<string, unknown>[]; opened: boolean }> {
  return new Promise((resolve) => {
    const msgs: Record<string, unknown>[] = [];
    let opened = false;
    const ws = new WebSocket(url, { headers });
    ws.on("open", () => {
      opened = true;
      if (want !== undefined) ws.send(JSON.stringify({ type: "want", per_tile_ms: want }));
    });
    ws.on("message", (d) => msgs.push(JSON.parse(String(d)) as Record<string, unknown>));
    ws.on("error", () => {});
    setTimeout(() => {
      ws.terminate();
      resolve({ msgs, opened });
    }, ms);
  });
}

beforeAll(async () => {
  r = new MockRenders({ port: 0, publicHost: "localhost", publicHostV4: "127.0.0.1", changeIntervalS: 30, globalIntervalS: 10, overlayMs: 120_000, stepMs: 200, speed: 0.05 }, host);
  await r.listen();
});
afterAll(async () => {
  await r.close();
});

describe("the mock's frame socket speaks the contract", () => {
  const fields = contractFields(CONTRACT.file, CONTRACT.heading);

  it("reads the contract's fields", () => {
    expect([...fields["hello"]!].sort()).toEqual(["id", "pages", "shot", "sides", "type", "url", "v"]);
    expect([...fields["render"]!].sort()).toEqual(["at", "bytes", "error", "level", "ms", "ok", "page", "seq", "sha256", "side", "skipped", "type"]);
    expect([...fields["stats"]!].sort()).toEqual(["at", "report", "type"]);
    expect([...fields["want"]!].sort()).toEqual(["per_tile_ms", "type"]);
  });

  let msgs: Record<string, unknown>[] = [];
  beforeAll(async () => {
    msgs = (await collect(r.frameUrlV4(), 2500, {}, 1500)).msgs;
  });

  it("hello first, then renders and stats, each with only the contract's fields, and each read by the page", () => {
    expect(msgs[0]!["type"]).toBe("hello");
    expect(msgs[0]!["pages"]).toEqual(MOCK_PAGES);
    const kinds = new Set(msgs.map((m) => m["type"]));
    expect(kinds).toEqual(new Set(["hello", "render", "stats"]));
    for (const m of msgs) {
      const t = String(m["type"]);
      expect(Object.keys(m).filter((k) => !fields[t]!.has(k)), `${t} ${JSON.stringify(m).slice(0, 200)}`).toEqual([]);
      expect(parseFrameMsg(JSON.stringify(m)), t).not.toBeNull();
    }
    for (const m of msgs.filter((x) => x["type"] === "render")) {
      for (const k of ["side", "page", "seq", "at", "ms", "ok", "level", "skipped"]) expect(m, k).toHaveProperty(k);
      if (m["ok"] === true) expect(typeof m["sha256"] === "string" && typeof m["bytes"] === "number").toBe(true);
      else expect(typeof m["error"]).toBe("string");
    }
  });

  it("the stats report has the shape the host reports to the coordinator", () => {
    const allowed = reportFields();
    const shapes = new Set<string>();
    const walk = (v: unknown, at: string) => {
      if (v !== null && typeof v === "object") for (const [k, x] of Array.isArray(v) ? v.map((y) => ["[]", y] as const) : Object.entries(v)) walk(x, at === "" ? k : `${at}.${k}`);
      shapes.add(at);
    };
    const stats = msgs.filter((m) => m["type"] === "stats");
    expect(stats.length).toBeGreaterThan(0);
    for (const s of stats) {
      walk(s["report"], "");
      parseRendersReport(s["report"], "stats.report");
    }
    expect([...shapes].map(anySide).filter((p) => p !== "" && !allowed.has(p)).sort()).toEqual([]);
  });

  it("holds one pending render a tile, and counts the ones it replaced as skipped", () => {
    // 1.5 s a tile asked for, renders every few tens of ms: most were replaced
    const skipped = msgs.filter((m) => m["type"] === "render").map((m) => m["skipped"] as number);
    expect(Math.max(...skipped)).toBeGreaterThan(0);
  });

  it("serves an image by its hash, immutable, and refuses bad paths", async () => {
    const m = msgs.find((x) => x["type"] === "render" && x["ok"] === true && x["page"] === "example.com")!;
    const base = `http://127.0.0.1:${r.port}/shot/${m["side"]}/${encodeURIComponent(String(m["page"]))}`;
    // the tile may have moved on: take its latest
    const latest = (await collect(r.frameUrlV4(), 400)).msgs.filter((x) => x["type"] === "render" && x["side"] === m["side"] && x["page"] === m["page"] && x["ok"] === true).at(-1) ?? m;
    const res = await fetch(`${base}/${latest["sha256"]}.jpg`);
    expect(res.status).toBe(200);
    expect(res.headers.get("content-type")).toBe("image/jpeg");
    expect(res.headers.get("cache-control")).toBe("public, max-age=31536000, immutable");
    const body = Buffer.from(await res.arrayBuffer());
    expect(createHash("sha256").update(body).digest("hex")).toBe(latest["sha256"]);
    expect(body.subarray(0, 2)).toEqual(Buffer.from([0xff, 0xd8]));
    expect((await fetch(`${base}/${"0".repeat(64)}.jpg`)).status).toBe(404);
    expect((await fetch(`${base}/abc.jpg`)).status).toBe(400);
    expect((await fetch(`http://127.0.0.1:${r.port}/shot/fcvm//${"0".repeat(64)}.jpg`)).status).toBe(400);
    expect((await fetch(`http://127.0.0.1:${r.port}/other`)).status).toBe(404);
  });
});

describe("the mock's faults", () => {
  it("with IPv6 down, the IPv6 name is refused and the IPv4 one answers", async () => {
    r.fault({ ipv6_down: true });
    expect((await collect(r.frameUrl(), 300)).opened).toBe(false);
    expect((await collect(r.frameUrlV4(), 300)).opened).toBe(true);
    r.fault({ reset: true });
  });

  it("a tile's images can fail, and every image can be slow", async () => {
    // a page whose image stays the same, so it is not moved on while the test fetches it
    const m = (await collect(r.frameUrlV4(), 600)).msgs.filter((x) => x["type"] === "render" && x["ok"] === true && x["page"] === "example.com").at(-1)!;
    const tile = `${m["side"]}/${m["page"]}`;
    const url = `http://127.0.0.1:${r.port}/shot/${m["side"]}/${encodeURIComponent(String(m["page"]))}/${m["sha256"]}.jpg`;
    r.fault({ shots_fail: tile });
    expect((await fetch(url)).status).toBe(404);
    r.fault({ shots_ok: tile, shots_slow_ms: 300 });
    const t = Date.now();
    expect((await fetch(url)).status).toBe(200);
    expect(Date.now() - t).toBeGreaterThanOrEqual(280);
    r.fault({ reset: true });
  });

  it("down refuses both names; draining answers 503 with a JSON reason", async () => {
    r.fault({ down: true });
    expect((await collect(r.frameUrlV4(), 300)).opened).toBe(false);
    r.fault({ reset: true, draining: true });
    const refused = await new Promise<{ status: number; body: string }>((resolve) => {
      const ws = new WebSocket(r.frameUrlV4());
      ws.on("unexpected-response", (_req, res) => {
        let body = "";
        res.on("data", (d: Buffer) => (body += d.toString()));
        res.on("end", () => resolve({ status: res.statusCode ?? 0, body }));
      });
      ws.on("error", () => {});
    });
    expect(refused.status).toBe(503);
    expect((JSON.parse(refused.body) as { error: string }).error).toBe("the host is draining");
    r.fault({ reset: true, absent: true });
    expect(r.state()).toBeUndefined();
    r.fault({ reset: true });
  });
});

describe("the mock's overlay, as the coordinator applies it", () => {
  type Out = { outcome: string; reason?: string; summary?: string };
  const reply = { refuse: (reason: string): Out => ({ outcome: "refused", reason }), committed: (summary: string): Out => ({ outcome: "committed", summary }) };
  /** The vector's refusal reasons, so the mock says what the coordinator says. */
  const vector = JSON.parse(readFileSync(new URL("../../../core/tests/vectors/46_renders.json", import.meta.url), "utf8")) as { expect: { checks: Record<string, unknown> }[] };
  const reason = (id: string) => vector.expect.map((e) => e.checks[`/receipts/${id}/reason`]).find((x) => x !== undefined);

  it("sets text, refuses a second change inside the intervals, marks a Chromium-only transform, and clears", async () => {
    r.fault({ reset: true });
    expect(await r.apply("v1", "renders_overlay", { text: "  hello   there " }, reply)).toEqual({ outcome: "committed", summary: "text" });
    expect(parseRenders(r.state())!.overlay).toMatchObject({ text: "hello there", chromium_only: false });
    expect(await r.apply("v1", "renders_transform", { name: "mirror" }, reply)).toEqual({ outcome: "refused", reason: reason("t2") });
    expect(await r.apply("v2", "renders_transform", { name: "invert" }, reply)).toEqual({ outcome: "refused", reason: reason("t3") });
    expect(await r.apply("v3", "renders_transform", { name: "css" }, reply)).toEqual({ outcome: "refused", reason: reason("t7") });
    expect(await r.apply("v3", "renders_overlay", { text: "forbidden word" }, reply)).toEqual({ outcome: "refused", reason: reason("t6") });
    now += 11_000;
    expect(await r.apply("v2", "renders_transform", { name: "invert" }, reply)).toMatchObject({ outcome: "committed" });
    expect(parseRenders(r.state())!.overlay).toMatchObject({ text: "hello there", transform: "invert", chromium_only: true });
    now += 31_000;
    expect(await r.apply("v1", "renders_clear", {}, reply)).toMatchObject({ outcome: "committed" });
    now += 31_000;
    expect(await r.apply("v1", "renders_clear", {}, reply)).toEqual({ outcome: "refused", reason: reason("t8") });
  });
});
