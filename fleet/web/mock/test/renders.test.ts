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
import { MOCK_PAGES, MockRenders, RENDERING_TOLD_MS } from "../renders.ts";

/** A Rust struct's field names, from the coordinator's source: the view the page reads. */
function rustFields(struct: string): { all: string[]; optional: string[] } {
  const src = readFileSync(new URL("../../../core/src/renders.rs", import.meta.url), "utf8");
  const start = src.indexOf(`pub struct ${struct} {`);
  if (start < 0) throw new Error(`no struct ${struct}`);
  const body = src.slice(start, src.indexOf("\n}", start));
  const all: string[] = [];
  const optional: string[] = [];
  let skip = false;
  for (const line of body.split("\n")) {
    if (line.includes("skip_serializing_if")) skip = true;
    const m = /^\s+pub (\w+):/.exec(line);
    if (m) {
      all.push(m[1]!);
      if (skip) optional.push(m[1]!);
      skip = false;
    }
  }
  return { all, optional };
}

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

let viewers = 0;
/** The first message of a viewer of its own, as the mock coordinator admits it. */
const admission = (exp = Math.floor(host.now() / 1000) + 600) => JSON.stringify({ admit: `v1.${exp}.v-${++viewers}.mock` });

function collect(url: string, ms: number, headers: Record<string, string> = {}, want?: number): Promise<{ msgs: Record<string, unknown>[]; opened: boolean }> {
  return new Promise((resolve) => {
    const msgs: Record<string, unknown>[] = [];
    let opened = false;
    const ws = new WebSocket(url, { headers });
    ws.on("open", () => {
      opened = true;
      ws.send(admission());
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
    expect([...fields["hello"]!].sort()).toEqual(["at", "id", "pages", "shot", "sides", "type", "url", "v"]);
    expect([...fields["render"]!].sort()).toEqual(["at", "bytes", "error", "grant", "level", "ms", "ok", "page", "restore_ms", "seq", "sha256", "side", "skipped", "type"]);
    expect([...fields["rendering"]!].sort()).toEqual(["page", "side", "since", "type"]);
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

  /** An admitted socket and its latest render of example.com, whose image stays the same. */
  async function viewer(): Promise<{ ws: WebSocket; render: Record<string, unknown> }> {
    const ws = new WebSocket(r.frameUrlV4());
    const render = await new Promise<Record<string, unknown>>((res) => {
      ws.on("open", () => ws.send(admission()));
      ws.on("message", (d) => {
        const m = JSON.parse(String(d)) as Record<string, unknown>;
        if (m["type"] === "render" && m["ok"] === true && m["page"] === "example.com") res(m);
      });
    });
    return { ws, render };
  }
  const shot = (grant?: unknown) => fetch(`http://127.0.0.1:${r.port}/shot`, grant === undefined ? {} : { headers: { authorization: `Bearer ${String(grant)}` } });

  it("serves a render's image once for its grant, while its socket is open", async () => {
    const [a, b] = [await viewer(), await viewer()];
    for (const none of [undefined, "", "made-up", "v1.9999999999.v-1.mock"]) expect((await shot(none)).status).toBe(401);
    const res = await shot(a.render["grant"]);
    expect(res.status).toBe(200);
    expect(res.headers.get("content-type")).toBe("image/jpeg");
    expect(res.headers.get("cache-control")).toBe("no-store");
    const body = Buffer.from(await res.arrayBuffer());
    expect(createHash("sha256").update(body).digest("hex")).toBe(a.render["sha256"]);
    expect(body.subarray(0, 2)).toEqual(Buffer.from([0xff, 0xd8]));
    expect((await shot(a.render["grant"])).status).toBe(401);
    const closed = new Promise((res2) => b.ws.on("close", res2));
    b.ws.close();
    await closed;
    expect((await shot(b.render["grant"])).status).toBe(401);
    a.ws.terminate();
  });

  it("closes a socket whose first message is no admission, or an expired one, with 1008 and nothing sent", async () => {
    for (const first of [JSON.stringify({ type: "want", per_tile_ms: 500 }), admission(1)]) {
      const ws = new WebSocket(r.frameUrlV4());
      const heard: unknown[] = [];
      ws.on("message", (d) => heard.push(d));
      ws.on("open", () => ws.send(first));
      expect(await new Promise((res) => ws.on("close", res))).toBe(1008);
      expect(heard).toEqual([]);
    }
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
    const ws = new WebSocket(r.frameUrlV4());
    const grants: { tile: string; grant: string }[] = [];
    ws.on("open", () => ws.send(admission()));
    ws.on("message", (d) => {
      const m = JSON.parse(String(d)) as Record<string, unknown>;
      if (m["type"] === "render" && m["ok"] === true && m["page"] === "example.com") grants.push({ tile: `${m["side"]}/${m["page"]}`, grant: String(m["grant"]) });
    });
    const fetchNext = async (tile: string) => {
      grants.length = 0;
      let g: { grant: string } | undefined;
      while ((g = grants.find((x) => x.tile === tile)) === undefined) await new Promise((res) => setTimeout(res, 20));
      return fetch(`http://127.0.0.1:${r.port}/shot`, { headers: { authorization: `Bearer ${g.grant}` } });
    };
    const tile = "fcvm/example.com";
    r.fault({ shots_fail: tile });
    expect((await fetchNext(tile)).status).toBe(404);
    r.fault({ shots_ok: tile, shots_slow_ms: 300 });
    const res = fetchNext(tile);
    expect((await res).status).toBe(200);
    ws.terminate();
    r.fault({ reset: true });
  });

  it("tells of a render out as long as the frame process does", () => {
    const src = readFileSync(new URL("../../../../src/fleet/renders/frames.rs", import.meta.url), "utf8");
    expect(/pub const RENDERING_TOLD_MS: u64 = (\d+);/.exec(src)?.[1]).toBe(String(RENDERING_TOLD_MS));
  });

  it("a slow tile's render is said to be out since it started, and to be over at a reset", async () => {
    const ws = new WebSocket(r.frameUrlV4());
    const said: Record<string, unknown>[] = [];
    let heard = () => {};
    ws.on("open", () => ws.send(admission()));
    ws.on("message", (d) => {
      const m = JSON.parse(String(d)) as Record<string, unknown>;
      if (m["type"] !== "rendering") return;
      said.push(m);
      heard();
    });
    const nth = (n: number) => new Promise<void>((res) => {
      heard = () => {
        if (said.length >= n) res();
      };
      heard();
    });
    const from = host.now();
    r.fault({ slow: "fcvm/example.com" });
    await nth(1);
    expect(said[0]).toMatchObject({ type: "rendering", side: "fcvm", page: "example.com" });
    const since = said[0]!["since"] as number;
    expect([since >= from, host.now() - since >= RENDERING_TOLD_MS]).toEqual([true, true]);
    r.fault({ reset: true });
    await nth(2);
    expect(said[1]).toEqual({ type: "rendering", side: "fcvm", page: "example.com", since: null });
    ws.terminate();
  });

  it("hang holds every handshake unanswered until reset", async () => {
    r.fault({ hang: true });
    expect((await collect(r.frameUrlV4(), 400)).opened).toBe(false);
    r.fault({ reset: true });
    expect((await collect(r.frameUrlV4(), 400)).opened).toBe(true);
  });

  it("down refuses both names; absent takes the mode away", async () => {
    r.fault({ down: true });
    expect((await collect(r.frameUrlV4(), 300)).opened).toBe(false);
    r.fault({ reset: true, absent: true });
    expect(r.state()).toBeUndefined();
    r.fault({ reset: true });
  });

  it("draining is state.renders.draining, and the host goes on serving until it is gone", async () => {
    expect(r.state()!["draining"]).toBeUndefined();
    r.fault({ draining: true });
    expect(r.state()!["draining"]).toBe(true);
    expect((await collect(r.frameUrlV4(), 300)).opened).toBe(true);
    r.fault({ reset: true });
    expect(r.state()!["draining"]).toBeUndefined();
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

describe("the mock's clear, as the coordinator applies it", () => {
  type Out = { outcome: string; reason?: string; summary?: string };
  const reply = { refuse: (reason: string): Out => ({ outcome: "refused", reason }), committed: (summary: string): Out => ({ outcome: "committed", summary }) };

  it("waits out no interval, and neither locks the next change nor unlocks it", async () => {
    r.fault({ reset: true });
    expect(await r.apply("c1", "renders_overlay", { text: "one" }, reply)).toMatchObject({ outcome: "committed" });
    expect(await r.apply("c1", "renders_clear", {}, reply)).toMatchObject({ outcome: "committed" });
    expect((await r.apply("c1", "renders_overlay", { text: "two" }, reply))!.reason).toMatch(/^one change every/);
    expect((await r.apply("c2", "renders_overlay", { text: "two" }, reply))!.reason).toMatch(/^the pages changed less than/);
    now += 31_000;
    expect(await r.apply("c2", "renders_overlay", { text: "two" }, reply)).toMatchObject({ outcome: "committed" });
    expect(await r.apply("c3", "renders_clear", {}, reply)).toMatchObject({ outcome: "committed" });
  });
});

describe("the mock's state.renders is main's RendersView", () => {
  it("has the view's fields and no others, the frame names at its top level, and the overlay's and transforms' fields", async () => {
    const view = rustFields("RendersView");
    const st = r.state()!;
    expect(Object.keys(st).filter((k) => !view.all.includes(k))).toEqual([]);
    expect(view.all.filter((k) => !view.optional.includes(k) && !(k in st))).toEqual([]);
    expect([st["frame_url"], st["frame_url_v4"]]).toEqual([r.frameUrl(), r.frameUrlV4()]);
    // every path the coordinator's vector checks under /view/renders is a field of the view
    const vector = JSON.parse(readFileSync(new URL("../../../core/tests/vectors/46_renders.json", import.meta.url), "utf8")) as { expect: { checks: Record<string, unknown> }[] };
    const tops = new Set(vector.expect.flatMap((e) => Object.keys(e.checks)).filter((k) => k.startsWith("/view/renders/")).map((k) => k.split("/")[3]!));
    expect([...tops].filter((k) => !view.all.includes(k))).toEqual([]);
    // the overlay and the transforms
    r.fault({ reset: true });
    await r.apply("v9", "renders_transform", { name: "blur" }, { refuse: (x: string) => x, committed: (x: string) => x });
    const o = r.state()!["overlay"] as Record<string, unknown>;
    const ov = rustFields("OverlayView");
    expect(Object.keys(o).filter((k) => !ov.all.includes(k))).toEqual([]);
    expect(Object.keys(r.state()!["transforms"] as object).sort()).toEqual(rustFields("TransformsView").all.sort());
    expect(parseRenders(r.state())).not.toBeNull();
    r.fault({ reset: true });
  });
});

describe("the mock's frame socket, as the host builds it", () => {
  it("on connect: hello, then stats at once, then each tile's latest render with skipped 0", async () => {
    const { msgs } = await collect(r.frameUrlV4(), 300);
    expect(msgs[0]!["type"]).toBe("hello");
    expect(msgs[1]!["type"]).toBe("stats");
    const firstRenders = msgs.slice(2, 2 + MOCK_PAGES.length);
    expect(firstRenders.every((m) => m["type"] === "render" && m["skipped"] === 0)).toBe(true);
  });

  it("answers every response with Access-Control-Allow-Origin: *", async () => {
    for (const path of ["/other", "/shot", "/shot/x"]) {
      const res = await fetch(`http://127.0.0.1:${r.port}${path}`);
      expect(res.headers.get("access-control-allow-origin"), path).toBe("*");
    }
  });

  it("lowers a want above an hour to an hour", async () => {
    const ws = new WebSocket(r.frameUrlV4());
    await new Promise((res) => ws.on("open", res));
    ws.send(admission());
    ws.send(JSON.stringify({ type: "want", per_tile_ms: 10 * 3_600_000 }));
    await new Promise((res) => setTimeout(res, 150));
    expect(r.wants()).toContain(3_600_000);
    ws.terminate();
  });

  it("over IPv4 a ninth connection from one source is closed without a byte", async () => {
    const open: WebSocket[] = [];
    for (let i = 0; i < 8; i++) {
      const ws = new WebSocket(r.frameUrlV4());
      await new Promise((res) => ws.on("open", res));
      ws.send(admission());
      await new Promise((res) => ws.once("message", res));
      open.push(ws);
    }
    const ninth = await new Promise<{ opened: boolean; response: boolean }>((resolve) => {
      const ws = new WebSocket(r.frameUrlV4());
      let response = false;
      ws.on("unexpected-response", () => (response = true));
      ws.on("open", () => resolve({ opened: true, response }));
      ws.on("error", () => resolve({ opened: false, response }));
    });
    expect(ninth).toEqual({ opened: false, response: false });
    for (const ws of open) ws.terminate();
  });
});
