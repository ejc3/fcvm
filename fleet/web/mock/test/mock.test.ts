import { afterAll, beforeAll, describe, expect, it } from "vitest";
import WebSocket from "ws";
import { innerRect, parseFrame, parseStreamHeader, splitNals, nalType, NAL_SPS, NAL_IDR } from "../../core/frame.ts";
import { MockCoordinator } from "../coordinator.ts";
import { MockWindows } from "../windows.ts";
import { blockCodes, MATERIALS, parseViewMsg, worldFromMap } from "../../core/minecraft.ts";
import { fieldCells } from "../../core/minecraft-field.ts";
import { parseMinecraftField, parseServerMsg, type MinecraftStatusMsg } from "../../core/protocol.ts";
import { gridIn, mockLayout } from "../layout.ts";
import { MockRenderers } from "../renderer.ts";
import { FFMPEG } from "../encoder.ts";
import { tileGeometry } from "../../core/layout.ts";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import type http from "node:http";
import net from "node:net";
import { expectedRgb, frameCtx, renderI420 } from "../pattern.ts";
import { ensureReel } from "../media.ts";
import { parseReelMeta } from "../../core/reel.ts";

const MEDIA = "node_modules/.cache/fleet-mock-media-test";
let coord: MockCoordinator;
let renderers: MockRenderers;
const FPS = 20;

beforeAll(async () => {
  const epochUnixMs = Math.floor(Date.now() / 1000) * 1000;
  ensureReel(MEDIA, epochUnixMs, "320x180");
  renderers = new MockRenderers({ port: 0, publicHost: "localhost", fps: FPS, threads: 2, maxHeight: 360, epochUnixMs, scene: () => coord.patternScene() });
  await renderers.listen();
  coord = new MockCoordinator({
    port: 0, fcvmGpus: 2, ec2Gpus: 1, gpusPerHost: 1, fcvmRelaunchMs: 400, ec2RelaunchMs: 900,
    raceEverySecs: 0, firstRaceSecs: 0, cooldownSecs: 1, capacityWaitProb: 0, capacityWaitMs: [0, 0],
    borrowCap: 1, claimSecs: 1, holdSecs: 600, travelSecs: 0.5, turnstileSitekey: null,
    sleepAfterSecs: 0, wakeMs: 800, mediaDir: MEDIA,
    refusedWords: ["forbidden"], checkMs: 20, epochUnixMs, renderers,
    phones: { count: 3, cap: 2, claimSecs: 2, cooldownSecs: 1, restoreMs: 150, zoomGapMs: 300 },
    windows: { count: 3, cap: 2, claimSecs: 2, cooldownSecs: 1, restoreMs: 300 },
    minecraft: { count: 3, cap: 2, claimSecs: 2, cooldownSecs: 1, restoreMs: 300, forkSnapshotMs: 100, port: 0, publicHost: "localhost", joinZone: "example.test" },
    renders: { port: 0, publicHost: "localhost", publicHostV4: "127.0.0.1", changeIntervalS: 30, globalIntervalS: 10, overlayMs: 120_000, stepMs: 1000, speed: 1 },
  });
  await coord.listen();
});

afterAll(async () => {
  await coord.close();
  await renderers.close();
});

async function admin(path: string, body: unknown): Promise<unknown> {
  const r = await fetch(`http://localhost:${coord.port}${path}`, { method: "POST", body: JSON.stringify(body) });
  expect(r.status, path).toBe(200);
  return r.json();
}

/** Every snapshot state any socket of this suite received: the last test holds them to the coordinator's shapes. */
const seenStates: unknown[] = [];

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Wait for a condition on the mock's state, polling. */
async function until(pred: () => boolean, ms = 5000): Promise<void> {
  const end = Date.now() + ms;
  while (!pred()) {
    if (Date.now() > end) throw new Error("condition not met in time");
    await sleep(20);
  }
}

function live(): Promise<{ ws: WebSocket; msgs: Record<string, unknown>[]; next: (pred: (m: Record<string, unknown>) => boolean) => Promise<Record<string, unknown>> }> {
  return new Promise((resolve) => {
    const ws = new WebSocket(`ws://localhost:${coord.port}/live`);
    const msgs: Record<string, unknown>[] = [];
    const waiters: { pred: (m: Record<string, unknown>) => boolean; res: (m: Record<string, unknown>) => void }[] = [];
    ws.on("message", (d) => {
      const m = JSON.parse(d.toString()) as Record<string, unknown>;
      msgs.push(m);
      if (m["type"] === "snapshot") seenStates.push(m["state"]);
      for (const w of [...waiters]) if (w.pred(m)) { waiters.splice(waiters.indexOf(w), 1); w.res(m); }
    });
    const next = (pred: (m: Record<string, unknown>) => boolean) =>
      new Promise<Record<string, unknown>>((res) => {
        const hit = msgs.find(pred);
        if (hit) res(hit);
        else waiters.push({ pred, res });
      });
    ws.on("open", () => resolve({ ws, msgs, next }));
  });
}

describe("mock coordinator", () => {
  it("lays out a half on a grid close to 16:9 tiles", () => {
    // Eight in a half of a 16:9 image: 2 x 4. Seven: rows of 2, the last one stretched.
    const half = { x: 0, y: 0, w: 0.5, h: 1 };
    expect(gridIn(half, 8, 16 / 9).map((r) => [r.w, r.h])).toEqual(Array(8).fill([0.25, 0.25]));
    const seven = gridIn(half, 7, 16 / 9);
    expect(seven).toHaveLength(7);
    expect(seven.at(-1)).toMatchObject({ w: 0.5, h: 0.25 });
    expect(seven.reduce((a, r) => a + r.w * r.h, 0)).toBeCloseTo(0.5, 9);
    // Every count, in a narrow and a wide region, gives exactly that many tiles covering it.
    for (const region of [{ x: 0, y: 0, w: 7 / 17, h: 1 }, { x: 0, y: 0, w: 1, h: 0.25 }]) {
      for (let n = 1; n <= 40; n++) {
        const g = gridIn(region, n, 16 / 9);
        expect(g, `${n} in ${region.w}x${region.h}`).toHaveLength(n);
        expect(g.reduce((a, r) => a + r.w * r.h, 0)).toBeCloseTo(region.w * region.h, 9);
      }
    }
    // Sides as wide as their GPUs: 100 fcvm against 12 EC2.
    const lay = mockLayout([{ host: "a", gpus: 50 }, { host: "b", gpus: 50 }], 12, 16 / 9);
    expect(lay.split).toBeCloseTo(100 / 112, 9);
    expect(lay.hosts.map((h) => [h.band.y, h.band.h])).toEqual([[0, 0.5], [0.5, 0.5]]);
    expect(lay.hosts[0]!.band.w).toBeCloseTo(100 / 112, 9);
    expect(lay.ec2Region!.x).toBeCloseTo(100 / 112, 9);
    expect(lay.ec2Region!.w).toBeCloseTo(12 / 112, 9);
    expect(mockLayout([{ host: "a", gpus: 4 }], 0, 16 / 9)).toMatchObject({ split: 1, ec2Region: null, ec2: [] });
  });

  it("applies a repeated intent id once and answers both with the same receipt", async () => {
    const c = await live();
    const intent = JSON.stringify({ type: "intent", id: "dup-1", name: "word", args: { text: "orbit" } });
    c.ws.send(intent);
    c.ws.send(intent);
    await c.next(() => c.msgs.filter((m) => m["type"] === "receipt").length === 2);
    const receipts = c.msgs.filter((m) => m["type"] === "receipt");
    expect(receipts[0]).toEqual(receipts[1]);
    expect(receipts[0]).toMatchObject({ id: "dup-1", outcome: "committed" });
    expect(coord.appliedCount("dup-1")).toBe(1);
    expect(coord.fleetState().scene.words.filter((w) => w.text === "orbit")).toHaveLength(1);
    c.ws.close();
  });

  it("keeps each word's style, Lockup when none is sent, and refuses a style it does not know", async () => {
    const c = await live();
    c.ws.send(JSON.stringify({ type: "intent", id: "ws-1", name: "word", args: { text: "smoke", text_style: "skywriting" } }));
    c.ws.send(JSON.stringify({ type: "intent", id: "ws-2", name: "word", args: { text: "plain" } }));
    c.ws.send(JSON.stringify({ type: "intent", id: "ws-3", name: "word", args: { text: "odd", text_style: "neon" } }));
    await c.next(() => c.msgs.filter((m) => m["type"] === "receipt").length === 3);
    const words = coord.fleetState().scene.words;
    expect(words.find((w) => w.text === "smoke")).toMatchObject({ text_style: "skywriting" });
    expect(words.find((w) => w.text === "plain")).toMatchObject({ text_style: "lockup" });
    expect(c.msgs.find((m) => m["id"] === "ws-3")).toMatchObject({ outcome: "refused", reason: "text_style is lockup, skywriting or landmark" });
    c.ws.close();
  });

  it("refuses the test word", async () => {
    const c = await live();
    c.ws.send(JSON.stringify({ type: "intent", id: "w-bad", name: "word", args: { text: "forbidden" } }));
    const r = await c.next((m) => m["type"] === "receipt" && m["id"] === "w-bad");
    expect(r).toMatchObject({ outcome: "refused", reason: "the text check refused it" });
    expect(coord.appliedCount("w-bad")).toBe(0);
    c.ws.close();
  });

  it("keeps an idle keep-alive connection open longer than a client keeps one (fetch: 4 s)", async () => {
    // A test process stalled past the server's idle limit reused the socket the server had
    // just closed: `fetch failed`, ECONNRESET, on an admin route (#1348).
    const http = await import("node:http");
    const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
    const get = () =>
      new Promise<{ status: number; body: unknown; reused: boolean }>((resolve, reject) => {
        const req = http.get({ host: "127.0.0.1", port: coord.port, path: "/mock/render-stats", agent }, (res) => {
          const chunks: Buffer[] = [];
          res.on("data", (c: Buffer) => chunks.push(c));
          res.on("end", () => resolve({ status: res.statusCode ?? 0, body: JSON.parse(Buffer.concat(chunks).toString()), reused: req.reusedSocket }));
        });
        req.on("error", reject);
      });
    try {
      const first = await get();
      expect(first.status).toBe(200);
      expect(first.body).toHaveProperty("subscribers");
      await sleep(6500);
      // The same socket, still open: the server did not close it at 5 s.
      const second = await get();
      expect(second).toMatchObject({ status: 200, reused: true });
    } finally {
      agent.destroy();
    }
  }, 15_000);

  it("answers a ping with its clock", async () => {
    const c = await live();
    c.ws.send(JSON.stringify({ type: "ping", client_unix_ms: 123 }));
    const m = await c.next((x) => x["type"] === "clock");
    expect(typeof m["server_unix_ms"]).toBe("number");
    c.ws.close();
  });

  it("relaunches a tile: dark and refusing frames, then running with timings", async () => {
    const c = await live();
    c.ws.send(JSON.stringify({ type: "intent", id: "r-1", name: "relaunch", args: { tile: "fcvm:1" } }));
    await c.next((m) => m["type"] === "receipt" && m["id"] === "r-1");
    const tile = () => coord.fleetState().tiles.find((t) => t.id === "fcvm:1")!;
    expect(tile().phase).not.toBe("running");
    const refused = await new Promise<boolean>((res) => {
      const ws = new WebSocket(`${tile().frame_url}?h=144`);
      ws.on("unexpected-response", () => res(true));
      ws.on("open", () => { ws.close(); res(false); });
    });
    expect(refused).toBe(true);
    await new Promise((r) => setTimeout(r, 900));
    expect(tile().phase).toBe("running");
    const lr = tile().last_relaunch!;
    expect(lr.first_frame_at! - lr.clicked_at).toBeGreaterThan(250);
    expect(Object.keys(lr.phases).sort()).toEqual(["ack_ms", "container_ms", "first_frame_ms", "gpu_ms", "restore_ms", "teardown_ms", "total_ms"]);
    c.ws.close();
  });

  it("races relaunch all and stamps each half", async () => {
    const c = await live();
    c.ws.send(JSON.stringify({ type: "intent", id: "ra-1", name: "restart_now", args: {} }));
    await c.next((m) => m["type"] === "receipt" && m["id"] === "ra-1");
    c.ws.send(JSON.stringify({ type: "intent", id: "ra-2", name: "restart_now", args: {} }));
    expect(await c.next((m) => m["type"] === "receipt" && m["id"] === "ra-2")).toMatchObject({ outcome: "refused" });
    await new Promise((r) => setTimeout(r, 1300));
    const ra = coord.fleetState().relaunch_all!;
    expect(ra.fcvm_done_at).not.toBeNull();
    expect(ra.ec2_done_at).not.toBeNull();
    expect(ra.fcvm_done_at!).toBeLessThan(ra.ec2_done_at!);
    c.ws.close();
    await sleep(1000); // the cooldown
  });
});

describe("mock servers, refused upgrades", () => {
  it("hear the socket's errors on every upgrade path: a client's reset cannot end the mock", async () => {
    // The 2026-11-23 e2e run: `Error: read ECONNRESET`, unhandled on a Socket, `mock exited 1`,
    // and every later test timed out opening the wall.
    const servers = [
      { name: "renderer", port: renderers.port, server: (renderers as unknown as { server: http.Server }).server },
      { name: "coordinator", port: coord.port, server: (coord as unknown as { server: http.Server }).server },
      { name: "minecraft", port: (coord as unknown as { minecraft: { port: number; http: http.Server } }).minecraft.port,
        server: (coord as unknown as { minecraft: { http: http.Server } }).minecraft.http },
    ];
    for (const { name, port, server } of servers) {
      const seen: import("node:stream").Duplex[] = [];
      const watch = (_req: http.IncomingMessage, socket: import("node:stream").Duplex) => void seen.push(socket);
      server.prependListener("upgrade", watch);
      const client = net.connect(port, "127.0.0.1");
      const answered = new Promise<string>((res, rej) => {
        client.once("data", (d) => res(d.toString()));
        client.once("error", rej);
      });
      client.write("GET /no-such-path HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n"
        + "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n");
      expect(await answered, name).toMatch(/^HTTP\/1\.1 404 /);
      server.off("upgrade", watch);
      expect(seen.length, name).toBe(1);
      expect(seen[0]!.listenerCount("error"), name).toBeGreaterThan(0);
      client.resetAndDestroy();
    }
    // The resets have been read by now if they are going to be: the servers still answer.
    await new Promise((r) => setTimeout(r, 100));
    expect((await fetch(`http://127.0.0.1:${coord.port}/no-such-path`)).status).toBe(404);
  });
});

describe("mock renderer", () => {
  it("speaks the frame protocol: a header, then FCVF frames on the shared clock, keyframe first", async () => {
    const tile = coord.fleetState().tiles.find((t) => t.slot === "slot-2")!;
    const url = `${tile.frame_url}?h=90`;
    const ws = new WebSocket(url);
    const texts: string[] = [];
    const frames: ReturnType<typeof parseFrame>[] = [];
    await new Promise<void>((res) => {
      ws.on("message", (d, bin) => {
        if (!bin) texts.push(d.toString());
        else frames.push(parseFrame(new Uint8Array(d as Buffer)));
        if (frames.length === 6) res();
      });
    });
    ws.close();
    const header = parseStreamHeader(texts[0]!);
    expect(header).not.toBeNull();
    // The tile is the renderer's geometry for its rectangle at 90 high (214 x 90: two
    // thirds of the width, a host band half the height), sent with a margin on its
    // inner sides and a crop that says so.
    const g = tileGeometry(tile.rect, 16 / 9, 90);
    expect(innerRect(header!)).toMatchObject({ sw: g.width, sh: 90 });
    expect(g.width).toBe(214);
    expect(header!.crop.left + header!.crop.right + header!.crop.top + header!.crop.bottom).toBeGreaterThan(0);
    const ok = frames.map((f) => { if (!f.ok) throw new Error(f.error); return f.frame; });
    expect(ok[0]!.keyframe).toBe(true);
    const types = splitNals(ok[0]!.data).map(nalType);
    expect(types).toContain(NAL_SPS);
    expect(types).toContain(NAL_IDR);
    for (let i = 1; i < ok.length; i++) {
      expect(ok[i]!.frame).toBeGreaterThan(ok[i - 1]!.frame);
      expect(ok[i]!.t).toBeCloseTo(ok[i]!.frame / FPS, 9);
    }
    expect([ok[0]!.width, ok[0]!.height]).toEqual([header!.width, header!.height]);
  });
});

describe("mock renderer, height change", () => {
  it("sends only frames drawn at the new height after a height change", async () => {
    // Each drawn frame is held 150 ms before it is encoded, so one drawn at the
    // old height is always in flight when the height changes. It must not reach
    // the new encoder: a raw frame of the wrong size shifts every frame after it.
    const scene = coord.patternScene();
    const r = new MockRenderers({ port: 0, publicHost: "localhost", fps: FPS, threads: 1, maxHeight: 360, epochUnixMs: scene.epoch_unix_ms, scene: () => scene, holdMs: 150 });
    await r.listen();
    const rect = { x: 0.25, y: 0, w: 0.25, h: 0.25 };
    r.setTile("t1", rect);
    const ws = new WebSocket(`${r.frameUrl("t1")}?h=90`);
    const after: { t: number; data: Uint8Array }[] = [];
    let headers = 0;
    let last: ReturnType<typeof parseStreamHeader> = null;
    let sentResize = false;
    await new Promise<void>((res) => {
      ws.on("message", (d, bin) => {
        if (!bin) {
          headers++;
          last = parseStreamHeader(d.toString());
          return;
        }
        const p = parseFrame(new Uint8Array(d as Buffer));
        if (!p.ok) throw new Error(p.error);
        if (!sentResize) {
          sentResize = true;
          ws.send(JSON.stringify({ h: 180 }));
          return;
        }
        if (headers < 2 || p.frame.height !== last!.height) return;
        after.push({ t: p.frame.t, data: p.frame.data });
        if (after.length === 6) res();
      });
    });
    ws.close();
    await r.close();
    expect(headers).toBe(2);
    // Decode them and compare each frame with the picture at its t.
    const stream = Buffer.concat(after.map((f) => Buffer.from(f.data)));
    const out = spawnSync(FFMPEG, ["-hide_banner", "-loglevel", "error", "-f", "h264", "-i", "pipe:0", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"], { input: stream, maxBuffer: 1 << 26 });
    expect(out.status).toBe(0);
    // The delivered frame holds the 320 x 180 tile inside its margin.
    const hdr = last!;
    const W = hdr.width;
    const H = hdr.height;
    expect(innerRect(hdr)).toMatchObject({ sw: 320, sh: 180 });
    const frames = Math.floor(out.stdout.length / (W * H * 3));
    expect(frames).toBe(6);
    for (let k = 0; k < frames; k++) {
      const f = frameCtx(after[k]!.t, scene);
      let err = 0;
      let n = 0;
      for (let j = 5; j < H; j += 10) {
        for (let i = 5; i < W; i += 10) {
          const ii = i - hdr.crop.left;
          const jj = j - hdr.crop.top;
          const e = expectedRgb(rect.x + ((ii + 0.5) / 320) * rect.w, rect.y + ((jj + 0.5) / 180) * rect.h, f);
          const o = (k * W * H + j * W + i) * 3;
          err += (Math.abs(out.stdout[o]! - e[0]) + Math.abs(out.stdout[o + 1]! - e[1]) + Math.abs(out.stdout[o + 2]! - e[2])) / 3;
          n++;
        }
      }
      expect(err / n, `frame ${k}`).toBeLessThan(8);
    }
  });
});

describe("pattern", () => {
  it("is a pure function of image position: two halves drawn apart equal the whole", () => {
    const scene = { epoch_unix_ms: 0, image_aspect: 16 / 9, camera: [{ t: 0, x: 0.1, y: 0, zoom: 1.3 }], time_of_day: 0.3, words: [{ text: "hi", pos: { x: 0, y: 0 } }], lights: [] };
    const f = frameCtx(12.35, scene);
    const grid = { fullWidth: 128, fullHeight: 64, x0: 32, y0: 16, height: 16 };
    const whole = renderI420({ ...grid, width: 64 }, f);
    const left = renderI420({ ...grid, width: 32 }, f);
    for (let j = 0; j < 16; j++) for (let i = 0; i < 32; i++) expect(left[j * 32 + i]).toBe(whole[j * 64 + i]);
  });

  it("changes with t, so a tile drawn at another t shows a seam", () => {
    const scene = { epoch_unix_ms: 0, image_aspect: 16 / 9, camera: [], time_of_day: 0.3, words: [], lights: [] };
    const g = { width: 16, height: 16, fullWidth: 160, fullHeight: 160, x0: 0, y0: 0 };
    const a = renderI420(g, frameCtx(10, scene));
    const b = renderI420(g, frameCtx(10.5, scene));
    let diff = 0;
    for (let i = 0; i < a.length; i++) diff += Math.abs(a[i]! - b[i]!);
    expect(diff / a.length).toBeGreaterThan(3);
  });
});

describe("mock coordinator, review findings", () => {
  it("never shows two viewers different state under one version", async () => {
    const a = await live();
    await a.next((m) => m["type"] === "snapshot");
    const id = `tod-${Date.now()}`;
    a.ws.send(JSON.stringify({ type: "intent", id, name: "light", args: { pos: [0, 1, -2], color: [1, 1, 1] } }));
    // B connects while that change waits for its flush.
    await new Promise((r) => setTimeout(r, 2));
    const b = await live();
    await a.next((m) => m["type"] === "receipt" && m["id"] === id);
    await new Promise((r) => setTimeout(r, 100));
    const byVersion = (msgs: Record<string, unknown>[]) => {
      const out = new Map<number, string>();
      for (const m of msgs) {
        if (m["type"] !== "snapshot") continue;
        const st = structuredClone(m["state"]) as { viewers: unknown };
        st.viewers = null; // the viewer count is part of the state too; compare the rest
        out.set(m["version"] as number, JSON.stringify(st));
      }
      return out;
    };
    const va = byVersion(a.msgs);
    const vb = byVersion(b.msgs);
    let shared = 0;
    for (const [v, s] of vb) {
      if (!va.has(v)) continue;
      shared++;
      expect(s, `version ${v}`).toBe(va.get(v));
    }
    expect(shared).toBeGreaterThan(0);
    a.ws.close();
    b.ws.close();
  });

  it("answers a JSON null with an error and keeps serving", async () => {
    const c = await live();
    c.ws.send("null");
    c.ws.send(JSON.stringify({ type: "ping", client_unix_ms: 1 }));
    expect(await c.next((m) => m["type"] === "error")).toMatchObject({ type: "error" });
    expect(await c.next((m) => m["type"] === "clock")).toMatchObject({ type: "clock" });
    c.ws.close();
  });
});

describe("mock aggregates", () => {
  it("lists one aggregate per fcvm host and one for EC2, covering the image, each serving the frame protocol", async () => {
    const st = coord.fleetState();
    expect(st.aggregates.map((a) => a.id)).toEqual(["agg:mock-host-1", "agg:mock-host-2", "agg:ec2"]);
    expect(st.layout).toEqual({ generation: 1, from_frame: 0, from_t: 0 });
    // Two fcvm GPUs and one EC2: the fcvm side is two thirds of the image.
    expect(st.aggregates[2]!.rect.x).toBeCloseTo(2 / 3, 9);
    expect(st.aggregates[0]!.tiles).toEqual(["fcvm:1"]);
    const area = st.aggregates.reduce((s, a) => s + a.rect.w * a.rect.h, 0);
    expect(area).toBeCloseTo(1, 9);
    const ec2 = st.aggregates.find((a) => a.id === "agg:ec2")!;
    const ws = new WebSocket(`${ec2.frame_url}?h=90`);
    const msgs: (string | Uint8Array)[] = [];
    await new Promise<void>((res) => {
      ws.on("message", (d, bin) => {
        msgs.push(bin ? new Uint8Array(d as Buffer) : d.toString());
        if (msgs.length === 3) res();
      });
    });
    ws.close();
    const header = parseStreamHeader(msgs[0] as string)!;
    // The EC2 half asked at 90 is under the encoder's minimum width, so it comes taller.
    const g = tileGeometry(ec2.rect, 16 / 9, 90);
    expect(g.height).toBeGreaterThan(90);
    expect(header.grid).toEqual({ fullWidth: g.fullWidth, fullHeight: g.fullHeight, x0: g.x0, y0: g.y0 });
    const f = parseFrame(msgs[1] as Uint8Array);
    expect(f.ok && f.frame.keyframe).toBe(true);
  });

  it("says hello with the viewer id and records actions with the viewer and intent id", async () => {
    const c = await live();
    const hello = await c.next((m) => m["type"] === "hello");
    expect(hello["viewer"]).toMatch(/^v-\d+$/);
    expect(hello["turnstile"]).toBeUndefined();
    const id = `lit-${Date.now()}`;
    c.ws.send(JSON.stringify({ type: "intent", id, name: "light", args: { pos: [0, 1, -2], color: [1, 1, 1] } }));
    await c.next((m) => m["type"] === "receipt");
    const a = coord.fleetState().actions.at(-1)!;
    expect(a).toMatchObject({ name: "light", viewer: hello["viewer"], id, outcome: "committed" });
    // As the coordinator: no time_of_day intent (the director sets it per hold).
    c.ws.send(JSON.stringify({ type: "intent", id: `tod-${Date.now()}`, name: "time_of_day", args: { v: 0.75 } }));
    expect(await c.next((m) => m["type"] === "receipt" && String(m["id"]).startsWith("tod-"))).toMatchObject({ outcome: "refused", reason: 'unknown intent "time_of_day"' });
    c.ws.close();
  });

  it("lists an action as the coordinator does: a name that is not an intent as unknown, a word as parsed", async () => {
    const c = await live();
    // "constructor" is a property of every object, not an intent.
    c.ws.send(JSON.stringify({ type: "intent", id: "ctor-1", name: "constructor", args: { k: "ZQXMARKERZQX" } }));
    await c.next((m) => m["type"] === "receipt" && m["id"] === "ctor-1");
    expect(coord.fleetState().actions.at(-1)).toMatchObject({ id: "ctor-1", name: "unknown", args: {}, summary: "unknown intent", outcome: "refused" });
    c.ws.send(JSON.stringify({ type: "intent", id: "wp-1", name: "word", args: { text: "  a   b  ", extra: "ZQXMARKERZQX" } }));
    await c.next((m) => m["type"] === "receipt" && m["id"] === "wp-1");
    const word = coord.fleetState().actions.at(-1)!;
    expect(word).toMatchObject({ id: "wp-1", name: "word", outcome: "committed", args: { text: "a b", text_style: "lockup" } });
    expect(JSON.stringify(coord.fleetState().actions)).not.toContain("ZQXMARKERZQX");
    c.ws.close();
  });
});

describe("mock race, second design review", () => {
  it("runs the owner's cadence as the race's `by` (not an action), and holds viewers to the cooldown", async () => {
    const c = await live();
    await admin("/mock/schedule", { next_in_ms: 0, cooldown_s: 30 });
    await until(() => coord.fleetState().relaunch_all?.by === "schedule" && coord.fleetState().relaunch_all!.ec2_done_at === null);
    const st = coord.fleetState();
    expect(st.actions.some((x) => x.viewer === "schedule")).toBe(false);
    expect(st.cooldown_until! - st.relaunch_all!.started_at).toBe(30_000);
    await until(() => coord.fleetState().relaunch_all!.ec2_done_at !== null);
    c.ws.send(JSON.stringify({ type: "intent", id: `cool-${Date.now()}`, name: "restart_now", args: {} }));
    const r = await c.next((m) => m["type"] === "receipt");
    expect(r).toMatchObject({ outcome: "refused" });
    expect(String(r["reason"])).toMatch(/^the next restart is allowed in \d+ s$/);
    await admin("/mock/schedule", { next_in_ms: null, cooldown_s: 1, clear_cooldown: true });
    c.ws.close();
  });

  it("keeps a capacity wait out of EC2's time and says how long it was", async () => {
    const c = await live();
    await admin("/mock/schedule", { capacity_wait_ms: 600 });
    c.ws.send(JSON.stringify({ type: "intent", id: `cap-${Date.now()}`, name: "restart_now", args: {} }));
    await c.next((m) => m["type"] === "receipt");
    await until(() => coord.fleetState().relaunch_all!.ec2_waiting_since !== null);
    await until(() => coord.fleetState().tiles.find((t) => t.id === "ec2:1")!.phase === "waiting_capacity");
    expect(coord.fleetState().relaunch_all!.ec2_waiting_since).not.toBeNull();
    await until(() => coord.fleetState().relaunch_all!.ec2_done_at !== null);
    const st = coord.fleetState();
    const ra = st.relaunch_all!;
    expect(ra.ec2_capacity_wait_ms).toBe(600);
    expect(ra.ec2_waiting_since).toBeNull();
    const sb = st.scoreboard.ec2!;
    expect(sb.last_ms).toBe(ra.ec2_done_at! - ra.started_at - 600);
    expect(sb.last_capacity_wait_ms).toBe(600);
    expect(sb.measured_on).toBe(1);
    expect(st.scoreboard.fcvm!.last_ms).toBe(ra.fcvm_done_at! - ra.started_at);
    expect(st.scoreboard.fcvm!.measured_on).toBe(2);
    expect(st.tiles.find((t) => t.id === "ec2:1")!.last_relaunch!.phases["capacity_wait_ms"]).toBe(600);
    c.ws.close();
    await sleep(1000);
  });

  it("counts every GPU VM restored, and the scrubs agents report", async () => {
    const before = coord.fleetState().counters;
    const c = await live();
    c.ws.send(JSON.stringify({ type: "intent", id: `cnt-${Date.now()}`, name: "relaunch", args: { tile: "fcvm:1" } }));
    await c.next((m) => m["type"] === "receipt");
    await until(() => coord.fleetState().counters.restores === before.restores + 1);
    expect(coord.fleetState().counters.scrubs).toBe(before.scrubs);
    expect(coord.fleetState().counters.restores_last_hour).toBe(before.restores_last_hour + 1);
    await admin("/mock/schedule", { gpu_scrub: true });
    c.ws.send(JSON.stringify({ type: "intent", id: `cnt2-${Date.now()}`, name: "relaunch", args: { tile: "fcvm:1" } }));
    await c.next((m) => m["type"] === "receipt" && String(m["id"]).startsWith("cnt2"));
    await until(() => coord.fleetState().counters.restores === before.restores + 2);
    expect(coord.fleetState().counters.scrubs).toBe(before.scrubs + 1);
    await admin("/mock/schedule", { gpu_scrub: false });
    c.ws.close();
  });

  it("chooses the next camera stop by the viewers' votes", async () => {
    const c = await live();
    c.ws.send(JSON.stringify({ type: "intent", id: `n-${Date.now()}`, name: "nudge", args: { target: "stars" } }));
    await c.next((m) => m["type"] === "receipt");
    expect(coord.fleetState().nudges.targets.find((t) => t.id === "stars")!.votes).toBe(1);
    await admin("/mock/schedule", { hold_in_ms: 0 });
    await until(() => coord.fleetState().nudges.holding === "stars");
    const keys = coord.patternScene().camera as unknown as { x: number; zoom: number }[];
    expect(keys.at(-1)).toMatchObject({ x: 1.2, zoom: 0.7 });
    expect(coord.fleetState().nudges.targets.every((t) => t.votes === 0)).toBe(true);
    await admin("/mock/schedule", { hold_in_ms: 600_000 });
    c.ws.close();
  });

  it("camera_stop flies to a stop once, and asked again where it holds, keeps the camera and the hold", async () => {
    type Key = { t: number; x: number; y: number; zoom: number };
    const keys = () => JSON.stringify(coord.patternScene().camera);
    const last = () => coord.patternScene().camera.at(-1) as unknown as Key;
    // With a word sent, "words" flies to the latest word, not to the stop's fallback (0, 0).
    const c = await live();
    c.ws.send(JSON.stringify({ type: "intent", id: `cs-${Date.now()}`, name: "word", args: { text: "drift" } }));
    await c.next((m) => m["type"] === "receipt");
    c.ws.close();
    for (const stop of ["planet", "words"]) {
      await admin("/mock/schedule", { camera_stop: stop });
      await sleep(700);
      await admin("/mock/schedule", { hold_in_ms: 1000 });
      const held = keys();
      await admin("/mock/schedule", { camera_stop: stop });
      expect(keys(), `${stop}: the camera holds where it was`).toBe(held);
      // The hold is the full one again, not the second it had left (seamReport draws for longer).
      expect(coord.fleetState().nudges.next_hold_at, stop).toBeGreaterThan(Date.now() + 500_000);
    }
    expect(last()).not.toMatchObject({ x: 0, y: 0 });
    await admin("/mock/schedule", { hold_in_ms: 600_000 });
  });

  it("lends a wall GPU: the tile is borrowed and sits out races, the claim streams, then the tile restores", async () => {
    const c = await live();
    const other = await live();
    // Without the page's token a claim is refused unrecorded, with the coordinator's reason.
    const tokenReason = /pub const CLAIM_TOKEN_REFUSAL: &str =\s*"([^"]+)";/.exec(readFileSync("../../src/fleet/coord/live.rs", "utf8"))?.[1];
    expect(tokenReason).toBeDefined();
    const none = `claim-none-${Date.now()}`;
    c.ws.send(JSON.stringify({ type: "intent", id: none, name: "claim_gpu", args: {} }));
    expect(await c.next((m) => m["type"] === "receipt" && m["id"] === none)).toMatchObject({ outcome: "refused", reason: tokenReason, version: 0 });
    const ok = `claim-${Date.now()}`;
    c.ws.send(JSON.stringify({ type: "intent", id: ok, name: "claim_gpu", args: { token: "a".repeat(32) } }));
    expect(await c.next((m) => m["type"] === "receipt" && m["id"] === ok)).toMatchObject({ outcome: "committed" });
    const first = await c.next((m) => m["type"] === "claim");
    const claim = first["claim"] as Record<string, unknown>;
    expect(claim).toMatchObject({ phase: "restoring", frame_url: null, tile: "fcvm:2" });
    const tile = () => coord.fleetState().tiles.find((t) => t.id === "fcvm:2")!;
    expect(tile().phase).toBe("borrowed");
    expect(coord.fleetState().borrow).toMatchObject({ cap: 1, lent: 1 });
    // The cap: a second viewer is told when to try again.
    other.ws.send(JSON.stringify({ type: "intent", id: `claim2-${Date.now()}`, name: "claim_gpu", args: { token: "b".repeat(32) } }));
    const refused = await other.next((m) => m["type"] === "receipt");
    expect(String(refused["reason"])).toMatch(/^all 1 GPUs we lend are out; the next comes back in \d+ s$/);
    const running = await c.next((m) => m["type"] === "claim" && (m["claim"] as { phase: string }).phase === "running");
    const rc = running["claim"] as { frame_url: string; first_frame_at: number; expires_at: number; clicked_at: number };
    expect(rc.expires_at - rc.first_frame_at).toBe(1000);
    expect(tile().borrowed!.until).toBe(rc.expires_at);
    // A race now leaves the borrowed tile out.
    await admin("/mock/schedule", { next_in_ms: 0 });
    await until(() => coord.fleetState().relaunch_all?.by === "schedule" && coord.fleetState().relaunch_all!.started_at > rc.first_frame_at);
    expect(coord.fleetState().relaunch_all!.fcvm_gpus).toBe(1);
    expect(tile().phase).toBe("borrowed");
    await admin("/mock/schedule", { next_in_ms: null });
    // The claim's own camera.
    const camId = `cc-${Date.now()}`;
    c.ws.send(JSON.stringify({ type: "intent", id: camId, name: "claim_camera", args: { drag: { yaw_deg: 9, pitch_deg: 0, dive: 0 } } }));
    const moved = await c.next((m) => m["type"] === "claim" && ((m["claim"] as { camera: { intent?: string }[] }).camera.some((k) => k.intent === camId)));
    expect(moved).toBeTruthy();
    const ended = await c.next((m) => m["type"] === "claim" && (m["claim"] as { phase: string }).phase === "ended");
    expect((ended["claim"] as { ended: string }).ended).toBe("Your minute is up. The GPU went back to the pool.");
    expect(tile().borrowed).toBeNull();
    expect(["relaunching", "stopping", "restoring", "starting"]).toContain(tile().phase);
    await until(() => tile().phase === "running");
    expect(tile().last_relaunch!.by).toBe("return");
    c.ws.close();
    other.ws.close();
    await until(() => coord.fleetState().relaunch_all!.ec2_done_at !== null);
    await admin("/mock/schedule", { clear_cooldown: true });
  });

  it("asks for Turnstile when it has a site key, refusing intents until verified", async () => {
    await admin("/mock/turnstile", { sitekey: "example-sitekey" });
    const c = await live();
    expect(await c.next((m) => m["type"] === "hello")).toMatchObject({ turnstile: "example-sitekey" });
    c.ws.send(JSON.stringify({ type: "intent", id: `ts-1-${Date.now()}`, name: "light", args: { pos: [0, 1, -2], color: [1, 1, 1] } }));
    expect(await c.next((m) => m["type"] === "receipt")).toMatchObject({ outcome: "refused", reason: "verify first" });
    c.ws.send(JSON.stringify({ type: "verify", token: "wrong" }));
    expect(await c.next((m) => m["type"] === "verified")).toMatchObject({ ok: false });
    c.ws.send(JSON.stringify({ type: "verify", token: "mock-pass" }));
    expect(await c.next((m) => m["type"] === "verified" && m["ok"] === true)).toMatchObject({ ok: true });
    const id = `ts-2-${Date.now()}`;
    c.ws.send(JSON.stringify({ type: "intent", id, name: "light", args: { pos: [0, 1, -2], color: [1, 1, 1] } }));
    expect(await c.next((m) => m["type"] === "receipt" && m["id"] === id)).toMatchObject({ outcome: "committed" });
    await admin("/mock/turnstile", { sitekey: null });
    c.ws.close();
  });

  it("serves the poster as a JPEG any origin can read", async () => {
    const r = await fetch(`http://localhost:${coord.port}/poster.jpg`);
    expect(r.status).toBe(200);
    expect(r.headers.get("content-type")).toBe("image/jpeg");
    expect(r.headers.get("access-control-allow-origin")).toBe("*");
    const b = new Uint8Array(await r.arrayBuffer());
    expect([b[0], b[1]]).toEqual([0xff, 0xd8]);
  });

  it("goes offline: drops /live and refuses it, then takes viewers again", async () => {
    const c = await live();
    const closed = new Promise<void>((res) => c.ws.on("close", () => res()));
    await admin("/mock/offline", { ms: 400 });
    await closed;
    const refused = await new Promise<number>((res) => {
      const ws = new WebSocket(`ws://localhost:${coord.port}/live`);
      ws.on("unexpected-response", (_req, resp) => res(resp.statusCode ?? 0));
      ws.on("open", () => {
        ws.close();
        res(101);
      });
    });
    expect(refused).toBe(503);
    await sleep(450);
    const back = await live();
    expect(await back.next((m) => m["type"] === "hello")).toBeTruthy();
    back.ws.close();
    // The next test records viewer counts; wait for server-side removal first.
    await until(() => coord.fleetState().viewers.count === 0);
  });

  it("counts every connection, and only visible tabs as active viewers", async () => {
    const c = await live();
    await c.next((m) => m["type"] === "snapshot");
    const v = () => coord.fleetState().viewers;
    const before = v();
    c.ws.send(JSON.stringify({ type: "visibility", visible: false }));
    await until(() => v().active === before.active - 1);
    expect(v().count).toBe(before.count);
    c.ws.send(JSON.stringify({ type: "visibility", visible: true }));
    await until(() => v().active === before.active);
    c.ws.close();
  });

  it("sleeps with nobody watching (nothing placed) and wakes host by host when a viewer comes, measuring the wake", async () => {
    const awake = coord.fleetState().tiles.length;
    await admin("/mock/power", { sleep: true, hold: true });
    let st = coord.fleetState();
    expect(st.fleet.power).toMatchObject({ state: "asleep", woke_at: null });
    // As the coordinator: asleep, nothing is placed.
    expect(st.tiles).toEqual([]);
    expect(st.aggregates).toEqual([]);
    const restored = st.counters.restores;
    await admin("/mock/power", { wake: true });
    st = coord.fleetState();
    expect(st.fleet.power.state).toBe("waking");
    // The GPU hosts; the EC2 half launches at once and is not a host here.
    expect(st.fleet.power.hosts.map((h) => h.host)).toEqual(["mock-host-1", "mock-host-2"]);
    expect(st.tiles.every((t) => t.half === "ec2")).toBe(true);
    await until(() => coord.fleetState().fleet.power.state === "awake", 5000);
    st = coord.fleetState();
    for (const h of st.fleet.power.hosts) {
      expect(h.phases.map((p) => p.phase)).toEqual(["instance_pending", "booted", "store_ready", "agent_connected", "tiles_rendering"]);
      for (let i = 1; i < h.phases.length; i++) expect(h.phases[i]!.at).toBeGreaterThanOrEqual(h.phases[i - 1]!.at);
    }
    const lw = st.fleet.power.last_wake!;
    expect(lw.started_at).toBe(st.fleet.power.woke_at);
    expect(lw.awake_at).toBeGreaterThanOrEqual(Math.max(...st.fleet.power.hosts.map((h) => h.phases.at(-1)!.at)));
    expect(lw.ms).toBe(lw.awake_at - lw.started_at);
    expect(st.tiles).toHaveLength(awake);
    expect(lw.gpus).toBe(st.tiles.filter((t) => t.slot).length);
    expect(st.tiles.filter((t) => t.slot).every((t) => t.phase === "running" && t.frame_url !== null)).toBe(true);
    expect(st.counters.restores).toBe(restored + st.tiles.filter((t) => t.slot && t.half === "fcvm").length);
  });

  it("asleep, a visible page wakes it only with the minimum of the limit left, and a page's wake always does", async () => {
    const power = () => coord.fleetState().fleet.power;
    const c = await live();
    await c.next((m) => m["type"] === "snapshot");
    try {
      // 167 s of an hour left, under the 600 s minimum: asleep under the visible page.
      await admin("/mock/power", { limit_secs: 3600, min_wake_secs: 600, arrived_ms_ago: 3_433_000, sleep: true });
      const arrived = power().last_arrival_at!;
      expect(power().sleep_without_arrival_at).toBe(arrived + 3_600_000);
      await sleep(700);
      expect(power().state).toBe("asleep");
      // Its Wake button: an arrival, with the whole limit ahead.
      c.ws.send(JSON.stringify({ type: "intent", id: "wake-min", name: "wake", args: {} }));
      await c.next((m) => m["type"] === "receipt" && m["id"] === "wake-min");
      expect(power().state).toBe("waking");
      expect(power().last_arrival_at!).toBeGreaterThan(arrived);
      await until(() => power().state === "awake", 5000);
      // 2600 s left: the visible page wakes it, and that is no arrival.
      await admin("/mock/power", { arrived_ms_ago: 1_000_000, sleep: true });
      const before = power().last_arrival_at;
      await until(() => power().state !== "asleep", 2000);
      expect(power().last_arrival_at).toBe(before);
      await until(() => power().state === "awake", 5000);
    } finally {
      await admin("/mock/power", { limit_secs: 0 });
      c.ws.close();
    }
  });

  it("held asleep with pages connected, a returning page does not wake it and a page's wake does", async () => {
    await admin("/mock/power", { sleep: true, hold: true });
    const power = () => coord.fleetState().fleet.power;
    const c = await live();
    await c.next((m) => m["type"] === "snapshot");
    const before = power().last_arrival_at;
    c.ws.send(JSON.stringify({ type: "seat", ticket: null, returning: true }));
    await sleep(100);
    expect(power().last_arrival_at).toBe(before);
    expect(power().state).toBe("asleep");
    c.ws.send(JSON.stringify({ type: "intent", id: "wake-1", name: "wake", args: {} }));
    const r = await c.next((m) => m["type"] === "receipt" && m["id"] === "wake-1");
    expect(r["outcome"]).toBe("committed");
    expect(power().state).toBe("waking");
    expect(power().last_arrival_at!).toBeGreaterThan(before ?? 0);
    await until(() => power().state === "awake", 5000);
    c.ws.close();
  });

  it("serves the recording with byte ranges, and answers 404 when it is missing", async () => {
    const base = `http://localhost:${coord.port}/media`;
    const meta = (await (await fetch(`${base}/wall-reel.json`)).json()) as Record<string, unknown>;
    expect(meta).toMatchObject({ kind: "recorded", duration_s: 4, measured: null, poster: "wall-reel-poster.jpg" });
    expect(parseReelMeta(meta)!.tiers.map((t) => t.height)).toEqual([180]);
    const still = await fetch(`${base}/wall-reel-poster.jpg`);
    expect(still.headers.get("content-type")).toBe("image/jpeg");
    expect((await still.arrayBuffer()).byteLength).toBeGreaterThan(500);
    const full = await fetch(`${base}/wall-reel.mp4`);
    expect(full.headers.get("content-type")).toBe("video/mp4");
    const size = Number(full.headers.get("content-length"));
    await full.arrayBuffer();
    expect(size).toBeGreaterThan(1000);
    // A 4 s 720p clip, far under Workers' 25 MiB static asset limit.
    expect(size).toBeLessThan(25 * 2 ** 20);
    const part = await fetch(`${base}/wall-reel.mp4`, { headers: { range: "bytes=100-199" } });
    expect(part.status).toBe(206);
    expect(part.headers.get("content-range")).toBe(`bytes 100-199/${size}`);
    expect((await part.arrayBuffer()).byteLength).toBe(100);
    expect((await fetch(`${base}/wall-reel.vtt`)).headers.get("content-type")).toBe("text/vtt");
    expect((await fetch(`${base}/../package.json`)).status).toBe(404);
    await admin("/mock/media", { missing: true });
    expect((await fetch(`${base}/wall-reel.mp4`)).status).toBe(404);
    await admin("/mock/media", { missing: false });
  });

  it("re-tiles when GPUs join or leave: a new generation whose rectangles start at a frame, and streams switch there", async () => {
    const st0 = coord.fleetState();
    const tile0 = st0.tiles.find((t) => t.id === "fcvm:1")!;
    const ws = new WebSocket(`${tile0.frame_url}?h=90`);
    const headers: { at: number; grid: unknown }[] = [];
    const frames: { t: number; afterHeaders: number }[] = [];
    ws.on("message", (d, bin) => {
      if (!bin) headers.push({ at: frames.length, grid: parseStreamHeader(d.toString())!.grid });
      else {
        const f = parseFrame(new Uint8Array(d as Buffer));
        if (f.ok) frames.push({ t: f.frame.t, afterHeaders: headers.length });
      }
    });
    await until(() => frames.length > 3);
    await admin("/mock/fault", { fcvm_gpus: 2, ec2_gpus: 3 });
    const st = coord.fleetState();
    expect(st.layout.generation).toBe(st0.layout.generation + 1);
    const atT = st.layout.from_frame / 30;
    // Ahead of now, on the renderers' t = k/30 grid.
    expect(atT * 1000).toBeGreaterThan(Date.now() - coord.patternScene().epoch_unix_ms);
    // Two fcvm against three EC2: the fcvm side is two fifths of the image.
    const r1 = st.tiles.find((t) => t.id === "fcvm:1")!.rect;
    expect(r1.w).toBeCloseTo(2 / 5, 9);
    expect(st.tiles.filter((t) => t.half === "ec2").map((t) => t.id)).toEqual(["ec2:1", "ec2:2", "ec2:3"]);
    await until(() => frames.some((f) => f.t >= atT + 0.2));
    ws.close();
    // A new header for the new rectangle, and every frame after it at or after the re-tile's frame.
    const g = tileGeometry(r1, 16 / 9, 90);
    const h = headers.findIndex((x) => JSON.stringify(x.grid) === JSON.stringify({ fullWidth: g.fullWidth, fullHeight: g.fullHeight, x0: g.x0, y0: g.y0 }));
    expect(h).toBeGreaterThan(0);
    for (const f of frames) {
      if (f.afterHeaders > h) expect(f.t).toBeGreaterThanOrEqual(atT - 1e-9);
      else expect(f.t).toBeLessThan(atT - 1e-9);
    }
    // A GPU that leaves and comes back before its stream is retired keeps serving.
    await admin("/mock/fault", { fcvm_gpus: 2, ec2_gpus: 1 });
    await admin("/mock/fault", { fcvm_gpus: 2, ec2_gpus: 3 });
    await sleep(6500);
    const back = coord.fleetState().tiles.find((t) => t.id === "ec2:3")!;
    await until(() => coord.fleetState().tiles.find((t) => t.id === "ec2:3")!.phase === "running", 25_000);
    const status = await new Promise<number>((res) => {
      const w = new WebSocket(`${back.frame_url}?h=90`);
      w.on("open", () => {
        w.close();
        res(101);
      });
      w.on("unexpected-response", (_q, resp) => res(resp.statusCode ?? 0));
    });
    expect(status).toBe(101);
    await admin("/mock/fault", { fcvm_gpus: 2, ec2_gpus: 1 });
  }, 60_000);

  it("fails a tile with a retry time, and reclaims a host as the coordinator does: its tiles leave at once, `failures` says why", async () => {
    await admin("/mock/fault", { fail: "fcvm:1", message: "GPU did not come back", retry_ms: 300 });
    const t = coord.fleetState().tiles.find((x) => x.id === "fcvm:1")!;
    expect(t.phase).toBe("failed");
    expect(t.failure).toMatchObject({ kind: "relaunch_failed", message: "GPU did not come back" });
    expect(t.error).toBe("GPU did not come back");
    await until(() => coord.fleetState().tiles.find((x) => x.id === "fcvm:1")!.phase === "running");
    expect(coord.fleetState().tiles.find((x) => x.id === "fcvm:1")!.failure).toBeNull();
    const gen = coord.fleetState().layout.generation;
    await admin("/mock/fault", { reclaim: "mock-host-2" });
    // The same event: the host's tile is gone and the GPUs left are re-tiled; no tile carries the reclaim.
    let st = coord.fleetState();
    expect(st.tiles.map((x) => x.id)).not.toContain("fcvm:2");
    expect(st.tiles.every((x) => x.failure === null || x.failure.kind === "relaunch_failed")).toBe(true);
    expect(st.layout.generation).toBe(gen + 1);
    expect(st.tiles.find((x) => x.id === "fcvm:1")!.rect).toMatchObject({ x: 0, w: 0.5, h: 1 });
    expect(st.failures).toEqual([{ kind: "host_reclaimed", host: "mock-host-2", since: expect.any(Number), retiling: true }]);
    expect(st.fleet.hosts.find((h) => h.name === "mock-host-2")!.draining).toBe(true);
    await admin("/mock/fault", { replace_host: "mock-host-2" });
    st = coord.fleetState();
    expect(st.layout.generation).toBe(gen + 2);
    expect(st.failures).toEqual([]);
    expect(st.fleet.hosts.find((h) => h.name === "mock-host-2")!.draining).toBe(false);
    await until(() => coord.fleetState().tiles.find((x) => x.id === "fcvm:2")?.phase === "running");
  });
});

describe("mock phones", () => {
  type PhonesState = { zoomed_out: boolean; zoom_at: number | null; borrow: { cap: number; lent: number }; tiles: { id: string; slot: string; phase: string; borrowed: { session: string; viewer: string } | null; front: string; last_relaunch: { by: string; first_frame_at: number | null } }[] };
  const phonesNow = () => (coord.fleetState() as unknown as { phones: PhonesState }).phones;
  let seq = 0;
  /** Send an intent and wait for its receipt. */
  async function send(c: Awaited<ReturnType<typeof live>>, name: string, args: Record<string, unknown> = {}) {
    const id = `ph-${++seq}`;
    c.ws.send(JSON.stringify({ type: "intent", id, name, args }));
    return (await c.next((m) => m["type"] === "receipt" && m["id"] === id)) as { outcome: string; reason?: string };
  }
  const settle = async () => {
    await admin("/mock/phones", { release_all: true, zoomed_out: false });
    await until(() => phonesNow().tiles.every((t) => t.phase === "running"));
  };

  it("lays the phones out as one row, with a stream each", async () => {
    await settle();
    const p = phonesNow();
    expect(p.tiles.map((t) => t.id)).toEqual(["phone:1", "phone:2", "phone:3"]);
    expect(coord.fleetState().tiles.some((t) => t.id.startsWith("phone"))).toBe(false);
    const st = coord.fleetState() as unknown as { phones: { image_aspect: number; tiles: { rect: unknown; actions: string[] }[] } };
    expect(st.phones.image_aspect).toBeCloseTo((3 * 720) / 1280, 9);
    expect(st.phones.tiles[1]!.rect).toEqual({ x: 1 / 3, y: 0, w: 1 / 3, h: 1 });
    expect(st.phones.tiles.every((t) => t.actions.length === 11)).toBe(true);
  });

  it("lends a phone to one viewer at a time, up to the cap, and refuses with the coordinator's reasons", async () => {
    await settle();
    const a = await live();
    const b = await live();
    const c = await live();
    expect(await send(a, "claim_phone", { phone: "phone-2" })).toMatchObject({ outcome: "committed" });
    const held = phonesNow().tiles[1]!.borrowed!;
    expect(held.session).toMatch(/^phone-claim-\d+$/);
    expect(await send(a, "claim_phone")).toMatchObject({ outcome: "refused", reason: "one phone per client at a time" });
    expect(await send(b, "claim_phone", { phone: "phone-2" })).toMatchObject({ outcome: "refused", reason: "phone-2 is lent to another viewer" });
    expect(await send(b, "claim_phone", { phone: "phone-9" })).toMatchObject({ outcome: "refused", reason: 'no phone "phone-9"' });
    // Without a name, the lowest-numbered free phone.
    expect(await send(b, "claim_phone")).toMatchObject({ outcome: "committed" });
    expect(phonesNow().tiles[0]!.borrowed).not.toBeNull();
    expect(await send(c, "claim_phone")).toMatchObject({ outcome: "refused", reason: expect.stringMatching(/^2 of 2 phones are already lent; the next comes back in \d+ s$/) });
    for (const x of [a, b, c]) x.ws.close();
  });

  it("refuses claim_gpu and claim_phone from a viewer admitted late, with the coordinator's reason, and records nothing", async () => {
    await settle();
    await admin("/mock/broadcast", { url: "https://broadcast.example/playback.m3u8", late: true });
    const late = await live();
    await admin("/mock/broadcast", { url: "https://broadcast.example/playback.m3u8", late: false });
    const seated = await live();
    try {
      const actions = () => (coord.fleetState() as unknown as { actions: unknown[] }).actions.length;
      const before = actions();
      // The coordinator's own reason (src/fleet/coord/live.rs LATE_CLAIM), answered before the intent is applied (version 0).
      const reason = /pub const LATE_CLAIM: &str =\s*"([^"]+)";/.exec(readFileSync("../../src/fleet/coord/live.rs", "utf8"))?.[1];
      expect(reason).toBeDefined();
      expect(await send(late, "claim_gpu", { token: "c".repeat(32) })).toMatchObject({ outcome: "refused", reason, version: 0 });
      expect(await send(late, "claim_phone")).toMatchObject({ outcome: "refused", reason, version: 0 });
      expect(actions()).toBe(before);
      expect(phonesNow().tiles.every((t) => t.borrowed === null)).toBe(true);
      // A seated viewer still borrows a phone.
      const claim = JSON.stringify({ type: "intent", id: "late-replay-1", name: "claim_phone", args: {} });
      seated.ws.send(claim);
      expect(await seated.next((m) => m["type"] === "receipt" && m["id"] === "late-replay-1")).toMatchObject({ outcome: "committed" });
      // The same intent again from a page admitted late (its receipt lost, the page back as a
      // late viewer): refused, not the receipt already given.
      late.ws.send(claim);
      expect(await late.next((m) => m["type"] === "receipt" && m["id"] === "late-replay-1")).toMatchObject({ outcome: "refused", reason, version: 0 });
    } finally {
      late.ws.close();
      seated.ws.close();
      await admin("/mock/broadcast", { url: null });
    }
  });

  it("answers playback with a signed URL carrying a new token, and an open URL as it is", async () => {
    await settle();
    await admin("/mock/broadcast", { url: "https://broadcast.example/playback.m3u8?token=first", late: false });
    const v = await live();
    try {
      const url = (m: Record<string, unknown>) => (m["broadcast"] as { value: string } | null)?.value;
      const first = url(await v.next((m) => m["type"] === "admission"));
      expect(first).toMatch(/^https:\/\/broadcast\.example\/playback\.m3u8\?token=/);
      v.ws.send(JSON.stringify({ type: "playback" }));
      const fresh = url(await v.next((m) => m["type"] === "admission" && url(m) !== first));
      expect(fresh).toMatch(/^https:\/\/broadcast\.example\/playback\.m3u8\?token=/);
      expect(fresh).not.toBe(first);
      await admin("/mock/broadcast", { url: "https://broadcast.example/playback.m3u8", late: false });
      v.ws.send(JSON.stringify({ type: "playback" }));
      expect(url(await v.next((m) => m["type"] === "admission" && !url(m)?.includes("token=")))).toBe("https://broadcast.example/playback.m3u8");
    } finally {
      v.ws.close();
      await admin("/mock/broadcast", { url: null });
    }
  });

  it("takes only the enumerated actions, from the holder, one a second", async () => {
    await settle();
    const a = await live();
    const b = await live();
    expect(await send(a, "phone_action", { action: "rotate" })).toMatchObject({ outcome: "refused", reason: "phone actions need a phone of your own (claim_phone)" });
    await send(a, "claim_phone", { phone: "phone-1" });
    const session = phonesNow().tiles[0]!.borrowed!.session;
    for (const bad of [{ action: "rm -rf" }, {}, { action: 3 }]) {
      expect(await send(a, "phone_action", { ...bad, claim: session })).toMatchObject({
        outcome: "refused",
        reason: "args.action must be one of switch_screen, rotate, dark_mode, dance, wave, gpu_benchmark, restart_app, open_browser, open_app, reboot_phone, tap",
      });
    }
    expect(await send(a, "phone_action", { action: "rotate", claim: "phone-claim-0" })).toMatchObject({ outcome: "refused", reason: '"phone-claim-0" is not this viewer\'s phone' });
    expect(await send(b, "phone_action", { action: "rotate", claim: session })).toMatchObject({ outcome: "refused" });
    expect(await send(a, "phone_action", { action: "rotate", claim: session })).toMatchObject({ outcome: "committed" });
    expect(await send(a, "phone_action", { action: "wave", claim: session })).toMatchObject({ outcome: "refused", reason: expect.stringMatching(/^one action a second; wait \d+ ms$/) });
    await sleep(1050);
    expect(await send(a, "phone_action", { action: "wave" })).toMatchObject({ outcome: "committed" });
    const recorded = (await (await fetch(`http://localhost:${coord.port}/mock/phone-actions`)).json()) as { actions: { action: string; phone: string; session: string }[] };
    expect(recorded.actions.map((x) => [x.action, x.phone, x.session])).toEqual([["rotate", "phone-1", session], ["wave", "phone-1", session]]);
    a.ws.close();
    b.ws.close();
  });

  it("takes taps from the holder at a point in [0, 1], five a second apart from the actions, with Robot Park in front", async () => {
    await settle();
    const a = await live();
    await send(a, "claim_phone", { phone: "phone-1" });
    const session = phonesNow().tiles[0]!.borrowed!.session;
    expect(phonesNow().tiles[0]!.front).toBe("app");
    for (const [bad, reason] of [
      [{ x: 0.5 }, "args.y must be a number"],
      [{ x: -0.1, y: 0.5 }, "args.x must be between 0 and 1"],
      [{ x: 0.5, y: "0.5" }, "args.y must be a number"],
    ] as const) {
      expect(await send(a, "phone_action", { action: "tap", claim: session, ...bad })).toMatchObject({ outcome: "refused", reason });
    }
    expect(await send(a, "phone_action", { action: "dance", x: 0.5, y: 0.5 })).toMatchObject({ outcome: "refused", reason: "args.x is only for tap" });
    expect(await send(a, "phone_action", { action: "tap", x: 0.25, y: 0.75, claim: session })).toMatchObject({ outcome: "committed" });
    expect(await send(a, "phone_action", { action: "tap", x: 0.25, y: 0.75 })).toMatchObject({ outcome: "refused", reason: expect.stringMatching(/^one tap every 200 ms; wait \d+ ms$/) });
    // a tap does not hold back an action
    expect(await send(a, "phone_action", { action: "open_browser" })).toMatchObject({ outcome: "committed" });
    expect(phonesNow().tiles[0]!.front).toBe("browser");
    await sleep(210);
    expect(await send(a, "phone_action", { action: "tap", x: 0.5, y: 0.5 })).toMatchObject({ outcome: "refused", reason: "taps reach the phone only in Robot Park; phone-1 shows the browser" });
    await sleep(1000);
    expect(await send(a, "phone_action", { action: "open_app" })).toMatchObject({ outcome: "committed" });
    expect(phonesNow().tiles[0]!.front).toBe("app");
    expect(await send(a, "phone_action", { action: "tap", x: 1, y: 0 })).toMatchObject({ outcome: "committed" });
    const recorded = (await (await fetch(`http://localhost:${coord.port}/mock/phone-actions`)).json()) as { actions: { action: string; x?: number; y?: number }[] };
    expect(recorded.actions.map((x) => [x.action, x.x, x.y])).toEqual([["tap", 0.25, 0.75], ["open_browser", undefined, undefined], ["open_app", undefined, undefined], ["tap", 1, 0]]);
    expect(await send(a, "release_phone")).toMatchObject({ outcome: "committed" });
    a.ws.close();
  });

  it("reboots a borrowed phone: unavailable, then running with a new restore", async () => {
    await settle();
    const a = await live();
    await send(a, "claim_phone", { phone: "phone-3" });
    const session = phonesNow().tiles[2]!.borrowed!.session;
    expect(await send(a, "phone_action", { action: "reboot_phone", claim: session })).toMatchObject({ outcome: "committed" });
    expect(phonesNow().tiles[2]).toMatchObject({ phase: "restoring", last_relaunch: { by: `reboot:${session}`, first_frame_at: null } });
    await until(() => phonesNow().tiles[2]!.phase === "running");
    expect(phonesNow().tiles[2]!.last_relaunch.first_frame_at).not.toBeNull();
    expect(phonesNow().tiles[2]!.borrowed!.session).toBe(session);
    a.ws.close();
  });

  it("takes a phone back when it is released, when the viewer leaves and when the time is up, and makes the viewer wait to borrow again", async () => {
    await settle();
    const a = await live();
    await send(a, "claim_phone", { phone: "phone-1" });
    const session = phonesNow().tiles[0]!.borrowed!.session;
    expect(await send(a, "release_phone", { claim: "other" })).toMatchObject({ outcome: "refused" });
    expect(await send(a, "release_phone", { claim: session })).toMatchObject({ outcome: "committed" });
    expect(phonesNow().tiles[0]).toMatchObject({ borrowed: null, last_relaunch: { by: `return:${session}` } });
    expect(await send(a, "release_phone")).toMatchObject({ outcome: "refused", reason: "this viewer holds no phone" });
    expect(await send(a, "claim_phone", { phone: "phone-2" })).toMatchObject({ outcome: "refused", reason: expect.stringMatching(/^your last phone was returned \d+ s ago; borrow again in \d+ s$/) });
    await until(() => phonesNow().tiles[0]!.phase === "running");
    // A viewer that leaves gives its phone back.
    const b = await live();
    await sleep(1100);
    await send(b, "claim_phone", { phone: "phone-2" });
    const s2 = phonesNow().tiles[1]!.borrowed!.session;
    b.ws.close();
    await until(() => phonesNow().tiles[1]!.borrowed === null);
    expect(phonesNow().tiles[1]!.last_relaunch.by).toBe(`return:${s2}`);
    // The borrow ends after claimSecs (2 s here).
    await until(() => phonesNow().tiles.every((t) => t.phase === "running"));
    const c = await live();
    await send(c, "claim_phone", { phone: "phone-3" });
    await until(() => phonesNow().tiles[2]!.borrowed === null, 4000);
    c.ws.close();
    a.ws.close();
  });

  it("shares the zoom: one viewer's phones_zoom is every viewer's, at most one a gap per viewer", async () => {
    await settle();
    const a = await live();
    const b = await live();
    expect(phonesNow().zoomed_out).toBe(false);
    expect(await send(a, "phones_zoom", { out: "yes" })).toMatchObject({ outcome: "refused", reason: "args.out must be true or false" });
    expect(await send(a, "phones_zoom", { out: true })).toMatchObject({ outcome: "committed" });
    expect(phonesNow().zoomed_out).toBe(true);
    const at = phonesNow().zoom_at;
    expect(at).not.toBeNull();
    expect(await send(a, "phones_zoom", { out: false })).toMatchObject({ outcome: "refused", reason: expect.stringMatching(/^one zoom every 0\.3 s; wait \d+ ms$/) });
    expect(phonesNow().zoomed_out).toBe(true);
    // Another viewer is not held by the first one's gap, and asking for the state it is in changes nothing.
    expect(await send(b, "phones_zoom", { out: true })).toMatchObject({ outcome: "committed" });
    expect(phonesNow().zoom_at).toBe(at);
    await sleep(320);
    expect(await send(a, "phones_zoom", { out: false })).toMatchObject({ outcome: "committed" });
    expect(phonesNow().zoomed_out).toBe(false);
    a.ws.close();
    b.ws.close();
  });
});

describe("mock windows", () => {
  type WindowsState = {
    label: string;
    image_aspect: number;
    claim_secs: number;
    borrow: { cap: number; lent: number; next_return_at: number | null };
    image: { age_days: number; warning: string | null; refused: string | null; gold: string } | null;
    last_reset_all: { clicked_at: number; by: string; sandboxes: number } | null;
    tiles: { id: string; slot: string; phase: string; actions: string[]; rect: unknown; borrowed: { session: string; viewer: string } | null; last_relaunch: { by: string; clicked_at: number; first_frame_at: number | null } }[];
  };
  const winNow = () => (coord.fleetState() as unknown as { windows: WindowsState }).windows;
  let seq = 0;
  /** Send an intent and wait for its receipt. */
  async function send(c: Awaited<ReturnType<typeof live>>, name: string, args: Record<string, unknown> = {}) {
    const id = `win-${++seq}`;
    c.ws.send(JSON.stringify({ type: "intent", id, name, args }));
    return (await c.next((m) => m["type"] === "receipt" && m["id"] === id)) as { outcome: string; reason?: string };
  }
  const settle = async () => {
    await admin("/mock/windows", { release_all: true });
    await until(() => winNow().tiles.every((t) => t.phase === "running"));
  };
  const record = async () => (await (await fetch(`http://localhost:${coord.port}/mock/windows-actions`)).json()) as { actions: { action: string; sandbox: string; session: string }[]; intents: { name: string; outcome: string }[] };

  it("lays the sandboxes out as one row of 16:9 desktops, with a stream each, apart from the wall and the phones", async () => {
    await settle();
    const w = winNow();
    expect(w.label).toBe("Windows Server 2025 evaluation, for demonstration only");
    expect(w.tiles.map((t) => [t.id, t.slot])).toEqual([["win:1", "win-1"], ["win:2", "win-2"], ["win:3", "win-3"]]);
    expect(w.image_aspect).toBeCloseTo((3 * 16) / 9, 9);
    expect(w.tiles[1]!.rect).toEqual({ x: 1 / 3, y: 0, w: 1 / 3, h: 1 });
    expect(w.tiles.every((t) => t.actions.join() === "start_menu,notepad,explorer,task_manager,about,terminal,close_all,reset")).toBe(true);
    expect(w.image).toMatchObject({ age_days: 12, warning: null, refused: null, gold: "ready" });
    const st = coord.fleetState();
    expect(st.tiles.some((t) => t.id.startsWith("win"))).toBe(false);
    expect((st as unknown as { phones: { tiles: { id: string }[] } }).phones.tiles.some((t) => t.id.startsWith("win"))).toBe(false);
  });

  it("serves a stream for each sandbox, in the sandboxes' own image", async () => {
    await settle();
    const w = winNow();
    const urls = (coord.fleetState() as unknown as { windows: { tiles: { frame_url: string | null }[] } }).windows.tiles.map((t) => t.frame_url);
    expect(urls.every((u) => typeof u === "string" && u.includes("win-"))).toBe(true);
    const ws = new WebSocket(`${urls[1]}?h=180`);
    const got = await new Promise<number>((res, rej) => {
      const to = setTimeout(() => rej(new Error("no frame")), 8000);
      ws.on("message", (d, bin) => {
        if (!bin) return;
        const p = parseFrame(new Uint8Array(d as Buffer));
        if (p.ok) {
          clearTimeout(to);
          res(p.frame.frame);
        }
      });
      ws.on("error", rej);
    });
    ws.close();
    expect(got).toBeGreaterThanOrEqual(0);
    expect(w.tiles).toHaveLength(3);
  });

  it("resets one sandbox: restoring, then connecting, then running with a new restore, timed from the click", async () => {
    await settle();
    const a = await live();
    const before = winNow().tiles[1]!.last_relaunch.clicked_at;
    expect(await send(a, "windows_reset", { slot: "win-2" })).toMatchObject({ outcome: "committed" });
    const t = winNow().tiles[1]!;
    expect(t).toMatchObject({ phase: "restoring", last_relaunch: { first_frame_at: null } });
    expect(t.last_relaunch.by).toMatch(/^viewer:/);
    expect(t.last_relaunch.clicked_at).toBeGreaterThan(before);
    await until(() => winNow().tiles[1]!.phase === "connecting");
    await until(() => winNow().tiles[1]!.phase === "running");
    const done = winNow().tiles[1]!.last_relaunch;
    expect(done.first_frame_at! - done.clicked_at).toBeGreaterThanOrEqual(250);
    a.ws.close();
  });

  it("limits a client to one reset every 2 s, and refuses the unknown, the lent and badly named", async () => {
    await settle();
    const a = await live();
    const b = await live();
    expect(await send(a, "windows_reset", { slot: "win-1" })).toMatchObject({ outcome: "committed" });
    expect(await send(a, "windows_reset", { slot: "win-3" })).toMatchObject({ outcome: "refused", reason: "one reset per 2 s per client" });
    // another client is not held by the first one's interval
    expect(await send(b, "windows_reset", { slot: "win-3" })).toMatchObject({ outcome: "committed" });
    expect(await send(b, "windows_reset", {})).toMatchObject({ outcome: "refused", reason: "args must name a slot or say all" });
    expect(await send(b, "windows_reset", { slot: "win-1", all: true })).toMatchObject({ outcome: "refused", reason: "args must name a slot or say all" });
    await sleep(2050);
    expect(await send(a, "windows_reset", { slot: "win-9" })).toMatchObject({ outcome: "refused", reason: 'no sandbox "win-9"' });
    expect(await send(a, "claim_windows", { slot: "win-2" })).toMatchObject({ outcome: "committed" });
    expect(await send(b, "windows_reset", { slot: "win-2" })).toMatchObject({ outcome: "refused", reason: "win-2 is lent to a viewer" });
    a.ws.close();
    b.ws.close();
  });

  it("resets every sandbox that is not lent, once per 10 s per client, and records the last reset all", async () => {
    await settle();
    const a = await live();
    const b = await live();
    await send(a, "claim_windows", { slot: "win-3" });
    expect(winNow().last_reset_all).toBeNull();
    expect(await send(b, "windows_reset", { all: true })).toMatchObject({ outcome: "committed" });
    const w = winNow();
    expect(w.last_reset_all).toMatchObject({ sandboxes: 2 });
    expect(w.last_reset_all!.by).toMatch(/^viewer:/);
    expect(w.tiles.map((t) => t.last_relaunch.by === "reset_all")).toEqual([true, true, false]);
    expect(w.tiles[0]!.phase).toBe("restoring");
    expect(w.tiles[2]!.phase).toBe("running");
    expect(await send(b, "windows_reset", { all: true })).toMatchObject({ outcome: "refused", reason: "one reset all per 10 s per client" });
    await until(() => winNow().tiles.every((t) => t.phase === "running"));
    a.ws.close();
    b.ws.close();
  });

  it("reset all from a third viewer resets only the sandboxes that are not lent", async () => {
    await settle();
    const a = await live();
    const b = await live();
    const c = await live();
    await admin("/mock/windows", { release_all: true });
    await send(a, "claim_windows", { slot: "win-1" });
    await send(b, "claim_windows", { slot: "win-2" });
    expect(await send(c, "windows_reset", { all: true })).toMatchObject({ outcome: "committed" });
    expect(winNow().last_reset_all).toMatchObject({ sandboxes: 1 });
    for (const x of [a, b, c]) x.ws.close();
  });

  it("refuses reset all when every sandbox is lent", () => {
    const host = {
      now: () => Date.now(),
      later: (ms: number, fn: () => void) => setTimeout(fn, ms),
      markDirty: () => 1,
      scene: () => coord.patternScene(),
      renderers: { setTile() {}, setAvailable() {}, frameUrl: () => "ws://example-host:1/frames/x", frameUrlV4: () => "ws://example-host-v4:1/frames/x" } as unknown as MockRenderers,
    };
    const only = new MockWindows({ count: 1, cap: 1, claimSecs: 5, cooldownSecs: 0, restoreMs: 50 }, host, Date.now());
    const reply = {
      refuse: (reason: string): { outcome: string; reason?: string } => ({ outcome: "refused", reason }),
      committed: (summary: string): { outcome: string; reason?: string } => ({ outcome: "committed", reason: summary }),
    };
    try {
      expect(only.apply("a", "claim_windows", {}, reply)).toMatchObject({ outcome: "committed" });
      expect(only.apply("b", "windows_reset", { all: true }, reply)).toEqual({ outcome: "refused", reason: "no sandbox can be reset now" });
      expect(only.apply("b", "windows_reset", { slot: "win-1" }, reply)).toEqual({ outcome: "refused", reason: "win-1 is lent to a viewer" });
      expect(only.apply("b", "phone_action", {}, reply)).toBeUndefined();
    } finally {
      only.close();
    }
  });

  it("lends a sandbox to one viewer at a time, up to the cap, with the coordinator's reasons", async () => {
    await settle();
    const a = await live();
    const b = await live();
    const c = await live();
    expect(await send(a, "claim_windows", { slot: "win-2" })).toMatchObject({ outcome: "committed" });
    const held = winNow().tiles[1]!.borrowed!;
    expect(held.session).toMatch(/^windows-claim-\d+$/);
    expect(winNow().borrow).toMatchObject({ cap: 2, lent: 1 });
    expect(await send(a, "claim_windows")).toMatchObject({ outcome: "refused", reason: "one sandbox per client at a time" });
    expect(await send(b, "claim_windows", { slot: "win-2" })).toMatchObject({ outcome: "refused", reason: "win-2 is lent to another viewer" });
    expect(await send(b, "claim_windows", { slot: "win-9" })).toMatchObject({ outcome: "refused", reason: 'no sandbox "win-9"' });
    expect(await send(b, "claim_windows", { slot: 7 })).toMatchObject({ outcome: "refused", reason: "args.slot must be a sandbox slot" });
    // Without a name, the lowest-numbered free sandbox.
    expect(await send(b, "claim_windows")).toMatchObject({ outcome: "committed" });
    expect(winNow().tiles[0]!.borrowed).not.toBeNull();
    expect(await send(c, "claim_windows")).toMatchObject({ outcome: "refused", reason: expect.stringMatching(/^2 of 2 sandboxes are already lent; the next comes back in \d+ s$/) });
    for (const x of [a, b, c]) x.ws.close();
  });

  it("refuses a sandbox that is not running", async () => {
    await settle();
    const a = await live();
    const b = await live();
    await send(a, "windows_reset", { slot: "win-3" });
    expect(await send(b, "claim_windows", { slot: "win-3" })).toMatchObject({ outcome: "refused", reason: "win-3 is not running" });
    await until(() => winNow().tiles[2]!.phase === "running");
    a.ws.close();
    b.ws.close();
  });

  it("refuses claim_windows from a viewer admitted late, with the coordinator's reason, and records nothing", async () => {
    await settle();
    await admin("/mock/broadcast", { url: "https://broadcast.example/playback.m3u8", late: true });
    const late = await live();
    await admin("/mock/broadcast", { url: "https://broadcast.example/playback.m3u8", late: false });
    try {
      expect(await send(late, "claim_windows", { slot: "win-1" })).toMatchObject({ outcome: "refused", version: 0 });
      expect(winNow().tiles.every((t) => t.borrowed === null)).toBe(true);
    } finally {
      late.ws.close();
    }
  });

  it("takes only the fixed actions, from the holder, one a second, and nothing that carries a point, a key or text", async () => {
    await settle();
    const a = await live();
    const b = await live();
    expect(await send(a, "windows_action", { action: "notepad" })).toMatchObject({ outcome: "refused", reason: "sandbox actions need a sandbox of your own (claim_windows)" });
    await send(a, "claim_windows", { slot: "win-1" });
    const session = winNow().tiles[0]!.borrowed!.session;
    const list = "start_menu, notepad, explorer, task_manager, about, terminal, close_all, reset";
    for (const bad of [{ action: "adb shell rm -rf /" }, { action: "" }, { action: 5 }, {}, { action: "Notepad" }, { action: "tap" }]) {
      expect(await send(a, "windows_action", { ...bad, claim: session })).toMatchObject({ outcome: "refused", reason: `args.action must be one of ${list}` });
    }
    for (const extra of [{ x: 0.5 }, { y: 0.5 }, { text: "calc" }]) {
      const [k] = Object.keys(extra);
      expect(await send(a, "windows_action", { action: "notepad", claim: session, ...extra })).toMatchObject({ outcome: "refused", reason: `args.${k} is not accepted` });
    }
    expect(await send(a, "windows_action", { action: "notepad", claim: "windows-claim-0" })).toMatchObject({ outcome: "refused", reason: '"windows-claim-0" is not this viewer\'s sandbox' });
    expect(await send(b, "windows_action", { action: "notepad", claim: session })).toMatchObject({ outcome: "refused", reason: "sandbox actions need a sandbox of your own (claim_windows)" });
    expect(await send(a, "windows_action", { action: "notepad", claim: session })).toMatchObject({ outcome: "committed" });
    expect(await send(a, "windows_action", { action: "explorer", claim: session })).toMatchObject({ outcome: "refused", reason: expect.stringMatching(/^one action a second; wait \d+ ms$/) });
    await sleep(1050);
    expect(await send(a, "windows_action", { action: "explorer" })).toMatchObject({ outcome: "committed" });
    const r = await record();
    expect(r.actions.map((x) => [x.action, x.sandbox, x.session])).toEqual([["notepad", "win-1", session], ["explorer", "win-1", session]]);
    a.ws.close();
    b.ws.close();
  });

  it("refuses an action the sandbox's host does not list, but always offers reset", async () => {
    await settle();
    // the mock does not lend its offers over HTTP; list them through the fault route
    await admin("/mock/fault", { windows_offers: { "win-1": ["notepad"] } });
    try {
      expect(winNow().tiles[0]!.actions).toEqual(["notepad", "reset"]);
      const a = await live();
      await send(a, "claim_windows", { slot: "win-1" });
      expect(await send(a, "windows_action", { action: "terminal" })).toMatchObject({ outcome: "refused", reason: "win-1's host does not support terminal" });
      a.ws.close();
    } finally {
      await admin("/mock/windows", { release_all: true });
    }
  });

  it("the reset action restores the held sandbox and keeps the borrow", async () => {
    await settle();
    const a = await live();
    await send(a, "claim_windows", { slot: "win-2" });
    const session = winNow().tiles[1]!.borrowed!.session;
    expect(await send(a, "windows_action", { action: "reset", claim: session })).toMatchObject({ outcome: "committed" });
    expect(winNow().tiles[1]).toMatchObject({ phase: "restoring", last_relaunch: { by: `reset:${session}`, first_frame_at: null } });
    expect(winNow().tiles[1]!.borrowed!.session).toBe(session);
    // nothing but the reset reached the sandbox
    expect((await record()).actions).toEqual([]);
    await until(() => winNow().tiles[1]!.phase === "running");
    a.ws.close();
  });

  it("takes a sandbox back, restored, when it is released, when the viewer leaves and when the time is up, and makes the viewer wait to borrow again", async () => {
    await settle();
    const a = await live();
    await send(a, "claim_windows", { slot: "win-1" });
    const session = winNow().tiles[0]!.borrowed!.session;
    expect(await send(a, "release_windows", { claim: "other" })).toMatchObject({ outcome: "refused", reason: '"other" is not this viewer\'s sandbox' });
    expect(await send(a, "release_windows", { claim: session })).toMatchObject({ outcome: "committed" });
    expect(winNow().tiles[0]).toMatchObject({ borrowed: null, last_relaunch: { by: `return:${session}` } });
    expect(await send(a, "release_windows")).toMatchObject({ outcome: "refused", reason: "this viewer holds no sandbox" });
    expect(await send(a, "claim_windows", { slot: "win-2" })).toMatchObject({ outcome: "refused", reason: expect.stringMatching(/^your last sandbox was returned \d+ s ago; borrow again in \d+ s$/) });
    await until(() => winNow().tiles[0]!.phase === "running");
    // A viewer that leaves gives its sandbox back.
    const b = await live();
    await sleep(1100);
    await send(b, "claim_windows", { slot: "win-2" });
    const s2 = winNow().tiles[1]!.borrowed!.session;
    b.ws.close();
    await until(() => winNow().tiles[1]!.borrowed === null);
    expect(winNow().tiles[1]!.last_relaunch.by).toBe(`return:${s2}`);
    // The borrow ends after claimSecs (2 s here).
    await until(() => winNow().tiles.every((t) => t.phase === "running"));
    const c = await live();
    await send(c, "claim_windows", { slot: "win-3" });
    const s3 = winNow().tiles[2]!.borrowed!.session;
    await until(() => winNow().tiles[2]!.borrowed === null, 4000);
    expect(winNow().tiles[2]!.last_relaunch.by).toBe(`return:${s3}`);
    c.ws.close();
    a.ws.close();
  });

  it("an image from 150 days old warns and from 170 is refused", async () => {
    try {
      await admin("/mock/windows", { image_age_days: 151 });
      expect(winNow().image).toMatchObject({ age_days: 151, refused: null, warning: expect.stringContaining("151 days old") });
      await admin("/mock/windows", { image_age_days: 171 });
      expect(winNow().image).toMatchObject({ age_days: 171, refused: expect.stringContaining("171 days old"), warning: expect.any(String) });
    } finally {
      await admin("/mock/windows", { image_age_days: 12 });
    }
    expect(winNow().image).toMatchObject({ warning: null, refused: null });
  });

  it("records every Windows intent it received, refused or not", async () => {
    await settle();
    const a = await live();
    await send(a, "windows_reset", { slot: "win-1" });
    await send(a, "windows_reset", { slot: "win-1" });
    expect((await record()).intents.map((i) => [i.name, i.outcome])).toEqual([["windows_reset", "committed"], ["windows_reset", "refused"]]);
    a.ws.close();
  });

  it("a mock without sandboxes has no windows in its snapshot, and none of the four intents", async () => {
    const r = new MockRenderers({ port: 0, publicHost: "localhost", fps: FPS, threads: 1, maxHeight: 360, epochUnixMs: coord.patternScene().epoch_unix_ms, scene: () => other.patternScene() });
    await r.listen();
    const other: MockCoordinator = new MockCoordinator({
      port: 0, fcvmGpus: 2, ec2Gpus: 1, gpusPerHost: 1, fcvmRelaunchMs: 400, ec2RelaunchMs: 900,
      raceEverySecs: 0, firstRaceSecs: 0, cooldownSecs: 1, capacityWaitProb: 0, capacityWaitMs: [0, 0],
      borrowCap: 1, claimSecs: 1, holdSecs: 600, travelSecs: 0.5, turnstileSitekey: null,
      sleepAfterSecs: 0, wakeMs: 800, mediaDir: MEDIA,
      refusedWords: ["forbidden"], checkMs: 20, epochUnixMs: coord.patternScene().epoch_unix_ms, renderers: r,
    });
    try {
      expect(Object.keys(other.fleetState())).not.toContain("windows");
      expect(Object.keys(other.fleetState())).not.toContain("phones");
    } finally {
      await other.close();
      await r.close();
    }
  });
});

describe("mock minecraft", () => {
  type McTile = { id: string; slot: string; phase: string; rect: unknown; host: string; frame_url: string; join: string | null; forked_from: string | null; generation: number; borrowed: { session: string; viewer: string } | null; last_relaunch: { by: string; clicked_at: number; first_frame_at: number | null; phases: Record<string, number> } };
  type McState = { server: string; image_aspect: number; claim_secs: number; borrow: { cap: number; lent: number }; last_reset_all: { servers: number; by: string } | null; last_fork: Record<string, unknown> | null; tiles: McTile[] };
  const mcNow = () => (coord.fleetState() as unknown as { minecraft: McState }).minecraft;
  const tile = (slot: string) => mcNow().tiles.find((t) => t.slot === slot)!;
  let seq = 0;
  async function send(c: Awaited<ReturnType<typeof live>>, name: string, args: Record<string, unknown> = {}) {
    const id = `mc-${++seq}`;
    c.ws.send(JSON.stringify({ type: "intent", id, name, args }));
    return (await c.next((m) => m["type"] === "receipt" && m["id"] === id)) as { outcome: string; reason?: string; version?: number };
  }
  const settle = async () => {
    await admin("/mock/minecraft", { release_all: true });
    await until(() => mcNow().tiles.every((t) => t.phase === "running"), 8000);
  };
  const token = async (c: Awaited<ReturnType<typeof live>>) => ((await c.next((m) => m["type"] === "admission")) as { direct: { value: string } }).direct.value;

  type ViewSocket = { ws: WebSocket; msgs: Record<string, unknown>[]; next: (pred: (m: Record<string, unknown>) => boolean, ms?: number, from?: number) => Promise<Record<string, unknown>>; closed: Promise<number> };
  /** A tile's view socket, sending `first` once open. */
  function view(url: string, first: unknown): Promise<ViewSocket> {
    return new Promise((resolve, reject) => {
      const ws = new WebSocket(url);
      const msgs: Record<string, unknown>[] = [];
      const waiters: { pred: (m: Record<string, unknown>) => boolean; res: (m: Record<string, unknown>) => void }[] = [];
      const closed = new Promise<number>((r) => ws.on("close", (code) => r(code)));
      ws.on("message", (d) => {
        const m = JSON.parse(d.toString()) as Record<string, unknown>;
        msgs.push(m);
        for (const w of [...waiters]) if (w.pred(m)) { waiters.splice(waiters.indexOf(w), 1); w.res(m); }
      });
      const next = (pred: (m: Record<string, unknown>) => boolean, ms = 5000, from = 0) =>
        new Promise<Record<string, unknown>>((res, rej) => {
          const hit = msgs.slice(from).find(pred);
          if (hit) return res(hit);
          const to = setTimeout(() => rej(new Error("no such view message in time")), ms);
          waiters.push({ pred, res: (m) => { clearTimeout(to); res(m); } });
        });
      ws.on("open", () => {
        ws.send(JSON.stringify(first));
        resolve({ ws, msgs, next, closed });
      });
      ws.on("error", reject);
    });
  }
  let driveSeq = 1000;
  const drive = (v: ViewSocket, over: Record<string, unknown> = {}) => {
    const s = (over["seq"] as number | undefined) ?? ++driveSeq;
    const from = v.msgs.length;
    v.ws.send(JSON.stringify({ type: "drive", seq: s, keys: [], yaw: 0, pitch: 45, action: null, ...over }));
    return v.next((m) => m["type"] === "drive_ack" && m["seq"] === s, 5000, from) as Promise<{ ok: boolean; reason?: string }>;
  };
  const driven = (m: Record<string, unknown>) => (m["players"] as { x: number; z: number; yaw: number; driven: boolean }[]).find((p) => p.driven);

  it("lays the servers out as one row of square tiles, each with its view socket and join address, apart from the wall", async () => {
    await settle();
    const m = mcNow();
    expect(m.server).toBe("Pumpkin 3ea7d281 (Java Edition 26.3)");
    expect(m.tiles.map((t) => [t.id, t.slot])).toEqual([["mc:1", "mc-1"], ["mc:2", "mc-2"], ["mc:3", "mc-3"]]);
    expect(m.image_aspect).toBe(3);
    expect(m.tiles[1]!.rect).toEqual({ x: 1 / 3, y: 0, w: 1 / 3, h: 1 });
    expect(m.tiles.map((t) => t.join)).toEqual(["mc-1.example.test", "mc-2.example.test", "mc-3.example.test"]);
    for (const t of m.tiles) expect(t.frame_url).toMatch(new RegExp(`^ws://localhost:\\d+/${t.slot}/view$`));
    expect(coord.fleetState().tiles.some((t) => t.id.startsWith("mc"))).toBe(false);
  });

  it("a view socket takes only a direct token, then sends the hello, the whole map and ten statuses a second", async () => {
    await settle();
    const bad = await view(tile("mc-1").frame_url, { viewer: "v-1" });
    expect(await bad.closed).toBe(1008);
    const forged = await view(tile("mc-1").frame_url, { admit: "v1.1.v-1.mock" });
    expect(await forged.closed).toBe(1008);
    const a = await live();
    const v = await view(tile("mc-1").frame_url, { admit: await token(a) });
    const hello = await v.next((m) => m["type"] === "hello");
    expect(hello).toMatchObject({ tile: "mc-1", bots: 3, bot_names: ["fcvm_bot1", "fcvm_bot2", "fcvm_bot3"], driver: null });
    expect(hello["viewer"]).toMatch(/^v-\d+$/);
    expect((hello["materials"] as string[]).length).toBe(48);
    const map = await v.next((m) => m["type"] === "map");
    const region = map["region"] as { w: number; h: number };
    expect([region.w, region.h]).toEqual([128, 128]);
    const cells = Buffer.from(map["cells"] as string, "base64");
    expect(cells.length).toBe(128 * 128 * 2);
    // a world of more than one material, every column known
    const mats = new Set<number>();
    for (let i = 0; i < cells.length; i += 2) mats.add(cells[i]!);
    expect(mats.size).toBeGreaterThan(3);
    expect(mats.has(0)).toBe(false);
    const t0 = Date.now();
    await sleep(1100);
    const statuses = v.msgs.filter((m) => m["type"] === "status" && (m["t"] as number) >= t0);
    expect(statuses.length).toBeGreaterThanOrEqual(8);
    expect(statuses.at(-1)!["tps"]).toBeGreaterThan(19.9);
    expect((statuses.at(-1)!["players"] as unknown[]).length).toBe(3);
    // the bots build: columns change, sent as deltas
    await v.next((m) => m["type"] === "delta", 6000);
    v.ws.close();
    a.ws.close();
  });

  it("a server that sends its ground keeps it with its world: a block a bot placed is the ground of its column, in the delta and in a later map", async () => {
    await settle();
    const a = await live();
    const first = { admit: await token(a) };
    // mc-2 sends the optional fields (every other server does)
    const v = await view(tile("mc-2").frame_url, first);
    const map = await v.next((m) => m["type"] === "map");
    expect(typeof map["ground"]).toBe("string");
    const d = (await v.next((m) => m["type"] === "delta" && (m["cells"] as number[][]).some((c) => c[1]! >= 32), 8000)) as { cells: number[][]; ground: number[][] };
    // the delta carries the ground of the columns that changed: under a block of wool, the wool
    const built = d.cells.find((c) => c[1]! >= 32)!;
    expect(d.ground.find((g) => g[0] === built[0])).toEqual(built);
    v.ws.close();
    // a page that connects afterwards gets that ground in its map, not the snapshot's
    const again = await view(tile("mc-2").frame_url, first);
    const later = await again.next((m) => m["type"] === "map");
    const ground = Buffer.from(later["ground"] as string, "base64");
    const cells = Buffer.from(later["cells"] as string, "base64");
    const i = built[0]!;
    expect([ground[i * 2], ground[i * 2 + 1]]).toEqual([cells[i * 2], cells[i * 2 + 1]]);
    expect(cells[i * 2]).toBeGreaterThanOrEqual(32);
    again.ws.close();
    // a server that does not send its ground sends none in its deltas either
    const plain = await view(tile("mc-1").frame_url, first);
    const pd = await plain.next((m) => m["type"] === "delta", 8000);
    expect("ground" in pd).toBe(false);
    plain.ws.close();
    a.ws.close();
  });

  it("resets one server: restoring, then running with a new launch timed from the click, and its sockets close", async () => {
    await settle();
    const a = await live();
    const v = await view(tile("mc-2").frame_url, { admit: await token(a) });
    await v.next((m) => m["type"] === "map");
    const gen = tile("mc-2").generation;
    expect(await send(a, "minecraft_reset", { slot: "mc-2" })).toMatchObject({ outcome: "committed" });
    expect(tile("mc-2")).toMatchObject({ phase: "restoring", forked_from: null });
    expect(await v.closed).toBe(1001);
    await until(() => tile("mc-2").phase === "running");
    const lr = tile("mc-2").last_relaunch;
    expect(lr.by).toMatch(/^viewer:v-\d+$/);
    expect(lr.first_frame_at! - lr.clicked_at).toBeGreaterThanOrEqual(290);
    expect(lr.phases["total_ms"]).toBe(lr.first_frame_at! - lr.clicked_at);
    expect(tile("mc-2").generation).toBe(gen + 1);
    expect(await send(a, "minecraft_reset", { slot: "mc-1" })).toMatchObject({ outcome: "refused", reason: "one reset per 2 s per client" });
    const b = await live();
    expect(await send(b, "minecraft_reset", {})).toMatchObject({ outcome: "refused", reason: "args must name a slot or say all" });
    expect(await send(b, "minecraft_reset", { slot: "mc-9" })).toMatchObject({ outcome: "refused", reason: 'no server "mc-9"' });
    expect(await send(b, "minecraft_reset", { all: true })).toMatchObject({ outcome: "committed" });
    // the coordinator counts the reset's own servers back: none yet
    expect(mcNow().last_reset_all).toEqual({ clicked_at: expect.any(Number), by: expect.stringMatching(/^viewer:/), servers: 3, back: 0 });
    expect(mcNow().tiles.map((t) => t.last_relaunch.by)).toEqual(["reset_all", "reset_all", "reset_all"]);
    expect(await send(b, "minecraft_reset", { all: true })).toMatchObject({ outcome: "refused", reason: "one reset all per 10 s per client" });
    // all three, and the time from the click to the last of them
    await until(() => mcNow().tiles.every((t) => t.phase === "running"), 8000);
    const all = mcNow().last_reset_all as unknown as { clicked_at: number; back: number; took_ms: number };
    expect(all.back).toBe(3);
    expect(all.took_ms).toBe(Math.max(...mcNow().tiles.map((t) => t.last_relaunch.first_frame_at!)) - all.clicked_at);
    a.ws.close();
    b.ws.close();
  });

  it("sends blocks to the view socket that asks, and to one that does not the map it always had", async () => {
    await settle();
    const a = await live();
    const t = await token(a);
    const plain = await view(tile("mc-1").frame_url, { admit: t });
    const asked = await view(tile("mc-1").frame_url, { admit: t, blocks: true });
    expect(await plain.next((m) => m["type"] === "hello")).not.toHaveProperty("blocks");
    expect(await plain.next((m) => m["type"] === "map")).not.toHaveProperty("blocks");
    const hello = parseViewMsg(JSON.stringify(await asked.next((m) => m["type"] === "hello")));
    const map = parseViewMsg(JSON.stringify(await asked.next((m) => m["type"] === "map")));
    if (hello?.type !== "hello" || map?.type !== "map") throw new Error("not a hello and a map");
    expect(map.blocksError ?? null).toBeNull();
    // every column's first run is its top block, as the map's cells name it
    const world = worldFromMap(map, blockCodes(hello.blocks!));
    const runs = world.blocks!.runs;
    expect(runs).toHaveLength(map.region.w * map.region.h);
    expect(runs.every((r) => r.length >= 2 && r[0] !== 0)).toBe(true);
    // a tower goes up: each socket hears of it in its own form, and the page's world has the block
    expect(await send(a, "claim_minecraft", { slot: "mc-1" })).toMatchObject({ outcome: "committed" });
    expect(await drive(asked, { action: "place" })).toMatchObject({ ok: true });
    const red = MATERIALS.indexOf("red");
    const has = (m: Record<string, unknown>) => m["type"] === "delta" && (m["cells"] as number[][]).some((c) => c[1] === red);
    expect(await plain.next(has)).not.toHaveProperty("blocks");
    const delta = await asked.next(has);
    const col = (delta["cells"] as number[][]).find((c) => c[1] === red)![0]!;
    expect((delta["blocks"] as number[][]).find((b) => b[0] === col)!.slice(0, 2)).toEqual([col, red + 1]);
    for (const x of [plain, asked]) x.ws.close();
    a.ws.close();
    await settle();
  });

  it("forks a running server into the next one on its host: the copy holds the source's world, and the source keeps running", async () => {
    await settle();
    const a = await live();
    const t = await token(a);
    // build on mc-1 by hand, so the copy has something only the source had
    expect(await send(a, "claim_minecraft", { slot: "mc-1" })).toMatchObject({ outcome: "committed" });
    const v = await view(tile("mc-1").frame_url, { admit: t });
    await v.next((m) => m["type"] === "map");
    expect(await drive(v, { action: "place" })).toMatchObject({ ok: true });
    const placed = (await v.next((m) => m["type"] === "delta" && (m["cells"] as number[][]).some((c) => c[1] === MATERIALS.indexOf("red")))) as { cells: number[][] };
    const [col, material, height] = placed.cells.find((c) => c[1] === MATERIALS.indexOf("red"))!;
    const before = tile("mc-1").generation;
    expect(await send(a, "minecraft_fork", { slot: "mc-1" })).toMatchObject({ outcome: "committed" });
    expect(tile("mc-2")).toMatchObject({ phase: "forking", forked_from: "mc-1" });
    expect(tile("mc-2").last_relaunch.by).toBe("fork:mc-1");
    await until(() => tile("mc-2").phase === "running");
    const copy = coord.minecraftMock!.peek("mc-2")!;
    expect([copy.world[col! * 2], copy.world[col! * 2 + 1]]).toEqual([material, height]);
    // the source was never restarted, and its socket stayed open
    expect(tile("mc-1")).toMatchObject({ phase: "running", generation: before });
    expect(v.ws.readyState).toBe(v.ws.OPEN);
    const f = mcNow().last_fork!;
    expect(f).toMatchObject({ from: "mc-1", to: "mc-2", snapshot_ms: 100 });
    expect(f["total_ms"]).toBe((f["snapshot_ms"] as number) + (f["restore_ms"] as number));
    expect(tile("mc-2").last_relaunch.phases).toMatchObject({ snapshot_ms: 100 });
    // one fork per 10 s per client; a target that is lent or not running is passed over
    expect(await send(a, "minecraft_fork", { slot: "mc-2" })).toMatchObject({ outcome: "refused", reason: "one fork per 10 s per client" });
    const b = await live();
    expect(await send(b, "minecraft_fork", { slot: "mc-9" })).toMatchObject({ outcome: "refused", reason: 'no server "mc-9"' });
    expect(await send(b, "claim_minecraft", { slot: "mc-3" })).toMatchObject({ outcome: "committed" });
    expect(await send(b, "minecraft_fork", { slot: "mc-2" })).toMatchObject({ outcome: "refused", reason: "no server on mc-2's host can take a copy" });
    // a reset clears the fork's mark
    const c = await live();
    expect(await send(c, "minecraft_reset", { slot: "mc-2" })).toMatchObject({ outcome: "committed" });
    expect(tile("mc-2").forked_from).toBeNull();
    expect(await send(c, "minecraft_fork", { slot: "mc-2" })).toMatchObject({ outcome: "refused", reason: "mc-2 is not running" });
    v.ws.close();
    for (const x of [a, b, c]) x.ws.close();
  });

  it("lends a server to one viewer at a time, up to the cap, with the coordinator's reasons, and resets it when it comes back", async () => {
    await settle();
    const a = await live();
    const b = await live();
    const c = await live();
    expect(await send(a, "claim_minecraft", { slot: "mc-2" })).toMatchObject({ outcome: "committed" });
    const held = tile("mc-2").borrowed!;
    expect(held.session).toMatch(/^minecraft-claim-\d+$/);
    expect(await send(a, "claim_minecraft")).toMatchObject({ outcome: "refused", reason: "one server per client at a time" });
    expect(await send(b, "claim_minecraft", { slot: "mc-2" })).toMatchObject({ outcome: "refused", reason: "mc-2 is lent to another viewer" });
    expect(await send(b, "minecraft_reset", { slot: "mc-2" })).toMatchObject({ outcome: "refused", reason: "mc-2 is lent to a viewer" });
    expect(await send(b, "claim_minecraft", { slot: 7 })).toMatchObject({ outcome: "refused", reason: "args.slot must be a server slot" });
    expect(await send(b, "claim_minecraft")).toMatchObject({ outcome: "committed" });
    expect(await send(c, "claim_minecraft")).toMatchObject({ outcome: "refused", reason: expect.stringMatching(/^2 of 2 servers are already lent; the next comes back in \d+ s$/) });
    expect(await send(b, "release_minecraft", { claim: held.session })).toMatchObject({ outcome: "refused", reason: `"${held.session}" is not this viewer's server` });
    expect(await send(c, "release_minecraft")).toMatchObject({ outcome: "refused", reason: "this viewer holds no server" });
    expect(await send(a, "release_minecraft", { claim: held.session })).toMatchObject({ outcome: "committed" });
    expect(tile("mc-2").borrowed).toBeNull();
    expect(tile("mc-2").last_relaunch.by).toBe(`return:${held.session}`);
    expect(await send(a, "claim_minecraft")).toMatchObject({ outcome: "refused", reason: expect.stringMatching(/^your last server was returned 0 s ago; borrow again in 1 s$/) });
    for (const x of [a, b, c]) x.ws.close();
  });

  it("refuses claim_minecraft from a viewer admitted late, and records nothing", async () => {
    await settle();
    await admin("/mock/broadcast", { url: "https://broadcast.example/playback.m3u8", late: true });
    const late = await live();
    await admin("/mock/broadcast", {});
    try {
      expect(await send(late, "claim_minecraft", { slot: "mc-1" })).toMatchObject({ outcome: "refused", version: 0 });
      expect(mcNow().tiles.every((t) => t.borrowed === null)).toBe(true);
    } finally {
      late.ws.close();
    }
  });

  it("drives the first bot only from the holder's socket, with the tile's checks, and reports the drive it saw move", async () => {
    await settle();
    const a = await live();
    const b = await live();
    const va = await view(tile("mc-3").frame_url, { admit: await token(a) });
    const vb = await view(tile("mc-3").frame_url, { admit: await token(b) });
    await va.next((m) => m["type"] === "map");
    await vb.next((m) => m["type"] === "map");
    expect(await drive(va)).toMatchObject({ ok: false, reason: "nobody holds this tile; take it over first" });
    expect(await send(a, "claim_minecraft", { slot: "mc-3" })).toMatchObject({ outcome: "committed" });
    expect(await drive(vb)).toMatchObject({ ok: false, reason: "another viewer holds this tile" });
    for (const [over, reason] of [
      [{ text: "hi" }, "unknown field `text`"],
      [{ keys: ["chat"] }, "keys must be from forward, back, left, right, jump, sprint"],
      [{ yaw: 4000 }, "yaw must be a finite angle within 3600 degrees"],
      [{ pitch: 120 }, "pitch must be within 90 degrees"],
      [{ action: "explode" }, "action must be place, dig or null"],
    ] as const) expect(await drive(va, over), reason).toMatchObject({ ok: false, reason });
    const s0 = driven(await va.next((m) => m["type"] === "status" && driven(m) !== undefined))!;
    const t0 = Date.now();
    const fwd = ++driveSeq;
    expect(await drive(va, { seq: fwd, keys: ["forward"], yaw: s0.yaw })).toMatchObject({ ok: true });
    expect(await drive(va, { seq: fwd })).toMatchObject({ ok: false, reason: `seq ${fwd} is not after ${fwd}` });
    const moved = await va.next((m) => m["type"] === "status" && (m["t"] as number) >= t0 && (m["drive"] as { seq: number } | null)?.seq === fwd);
    const s1 = driven(moved)!;
    expect(Math.hypot(s1.x - s0.x, s1.z - s0.z)).toBeGreaterThan(0.05);
    // the keys are a lease: a second after the last message the bot stands
    await sleep(1300);
    const p1 = driven(va.msgs.filter((m) => m["type"] === "status").at(-1)!)!;
    await sleep(400);
    const p2 = driven(va.msgs.filter((m) => m["type"] === "status").at(-1)!)!;
    expect([p2.x, p2.z]).toEqual([p1.x, p1.z]);
    // at most 30 messages a second per socket
    const acks = await Promise.all(Array.from({ length: 34 }, () => drive(va)));
    expect(acks.filter((x) => !x.ok).map((x) => x.reason)).toContain("at most 30 drive messages a second");
    for (const x of [va.ws, vb.ws, a.ws, b.ws]) x.close();
  });

  it("a large fleet is a field and status rows, in the coordinator's shapes, and the page reads them", async () => {
    const r = new MockRenderers({ port: 0, publicHost: "localhost", fps: FPS, threads: 1, maxHeight: 360, epochUnixMs: coord.patternScene().epoch_unix_ms, scene: () => big.patternScene() });
    await r.listen();
    const big: MockCoordinator = new MockCoordinator({
      port: 0, fcvmGpus: 2, ec2Gpus: 1, gpusPerHost: 1, fcvmRelaunchMs: 400, ec2RelaunchMs: 900,
      raceEverySecs: 0, firstRaceSecs: 0, cooldownSecs: 1, capacityWaitProb: 0, capacityWaitMs: [0, 0],
      borrowCap: 1, claimSecs: 1, holdSecs: 600, travelSecs: 0.5, turnstileSitekey: null,
      sleepAfterSecs: 0, wakeMs: 800, mediaDir: MEDIA,
      refusedWords: ["forbidden"], checkMs: 20, epochUnixMs: coord.patternScene().epoch_unix_ms, renderers: r,
      minecraft: { count: 40, perHost: 20, cap: 2, claimSecs: 2, cooldownSecs: 1, restoreMs: 300, forkSnapshotMs: 100, port: 0, publicHost: "localhost" },
    });
    await big.listen();
    try {
      const mc = (big.fleetState() as unknown as { minecraft: { tiles: { id: string }[]; field: { servers: number; hosts: Record<string, unknown>[] } } }).minecraft;
      // 16 tiles listed, every server named: the keys a coordinator sent for 256 servers (2026-11-24)
      expect(mc.tiles.map((t) => t.id)).toEqual(Array.from({ length: 16 }, (_, k) => `mc:${k + 1}`));
      expect(mc.field.servers).toBe(40);
      expect(mc.field.hosts.map((h) => Object.keys(h).sort())).toEqual([["frames", "frames_v4", "key", "servers"], ["frames", "frames_v4", "key", "servers"]]);
      expect(Object.keys(mc.field.hosts[0]!["frames"] as object).sort()).toEqual(["names", "prefix", "suffix"]);
      const msgs = (big as unknown as { minecraft: { statusMessages(): Record<string, unknown>[] } }).minecraft.statusMessages();
      expect(msgs.map((m) => Object.keys(m).sort())).toEqual(Array(2).fill(["busy", "cpus", "host", "mem_total_mib", "mem_used_mib", "received_at", "rows", "t", "type"]));
      // the page's own parser and field read them: 40 cells, each running with its numbers
      const field = parseMinecraftField(mc.field);
      const statuses = Object.fromEntries(msgs.map((m) => [m["host"] as string, { ...(parseServerMsg(JSON.stringify(m)) as MinecraftStatusMsg), at: 0 }]));
      const cells = fieldCells(field!, statuses, 0);
      expect(cells.map((c) => c.n)).toEqual(Array.from({ length: 40 }, (_, k) => k + 1));
      expect(cells.every((c) => c.phase === "running" && c.tps !== null && c.players === 3 && c.ageS !== null && c.launchMs !== null && c.frame !== null && c.seenAt !== null)).toBe(true);
      expect(cells[20]!.frame).toMatch(/^ws:\/\/localhost:\d+\/mc-21\/view$/);
    } finally {
      await big.close();
      await r.close();
    }
  });

  it("the hang fault leaves a handshake unanswered while it is on, and lifting it resets the ones it held", async () => {
    const url = new URL(tile("mc-2").frame_url);
    // A handshake as a browser sends it, over a plain socket: what comes back, and whether the server ended it.
    const handshake = () => {
      const sock = net.connect(Number(url.port), "127.0.0.1");
      const got = { data: "", closed: false };
      sock.on("data", (d) => (got.data += d.toString()));
      sock.on("close", () => (got.closed = true));
      sock.on("error", () => {});
      sock.on("connect", () =>
        sock.write(`GET ${url.pathname} HTTP/1.1\r\nHost: ${url.host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n`),
      );
      return { sock, got };
    };
    await admin("/mock/fault", { minecraft_hang: true });
    const held = handshake();
    try {
      // held: connected, never answered, not ended
      await new Promise((r) => setTimeout(r, 300));
      expect(held.got).toEqual({ data: "", closed: false });
    } finally {
      await admin("/mock/fault", { minecraft_hang: false });
    }
    // Lifted: the held one is ended at once, so it cannot keep a browser's next handshake to this
    // address and port unsent (Chromium sends them one at a time), and a new one is answered.
    await until(() => held.got.closed, 1000);
    expect(held.got.data).toBe("");
    const fresh = handshake();
    await until(() => fresh.got.data.startsWith("HTTP/1.1 101 "), 1000);
    fresh.sock.destroy();
  });
});

describe("pages mode in the mock coordinator", () => {
  it("the renders host is no host of the wall's: never in fleet.hosts, draining or not; its notice is state.renders.draining", async () => {
    const names = () => (coord.fleetState().fleet.hosts as { name: string }[]).map((h) => h.name).sort();
    const before = names();
    await admin("/mock/renders", { draining: true });
    const st = coord.fleetState() as unknown as { renders?: { draining?: boolean; host: string }; fleet: { hosts: { name: string; draining: boolean }[] } };
    expect(st.renders?.draining).toBe(true);
    expect(names()).toEqual(before);
    expect(st.fleet.hosts.some((h) => h.name === st.renders!.host)).toBe(false);
    expect(st.fleet.hosts.some((h) => h.draining)).toBe(false);
    await admin("/mock/renders", { reset: true });
  });
});

describe("the mock speaks the coordinator's snapshot shapes", () => {
  // The coordinator's own states (#1146, core/test/fixtures/coordinator.json): every
  // field the mock sends must be one the coordinator sends, at the same path.
  const fixture = JSON.parse(readFileSync(new URL("../../core/test/fixtures/coordinator.json", import.meta.url), "utf8")) as { views: Record<string, unknown> };
  /**
   * In PROTOCOL.md's "Snapshot state" but in no vector's final view (none ends mid-loan
   * or with GPU readings), so listed by hand with the line that documents it.
   */
  const DOCUMENTED: Record<string, string> = {
    "windows": 'PROTOCOL.md, "Windows mode": `state.windows`',
    "minecraft": 'PROTOCOL.md, "Minecraft mode": `state.minecraft` (the coordinator PR of the stack brings its vectors)',
    "renders": 'PROTOCOL.md, "Pages mode": `state.renders` (vector 46 ends with the host gone; mock/test/renders.test.ts holds it to RendersView)',
    "actions[].args.slot": "windows_reset and claim_windows: the sandbox, in the activity log",
    "actions[].args.all": "windows_reset: every sandbox, in the activity log",
    "actions[].args.action": "windows_action: the fixed action, in the activity log",
    "actions[].args.claim": "windows_action and release_windows: the borrow, in the activity log",
    "phones.tiles[].borrowed": '"borrowed": {"session", "viewer", "since", "until"}',
    "phones.tiles[].gpu_stats": "as a wall tile's",
    "phones.tiles[].last_relaunch.phases": "as a wall tile's",
    "actions[].args.out": "phones_zoom's argument, in the activity log",
    "actions[].args.x": "phone_action tap's point, in the activity log",
    "actions[].args.y": "the same",
    "phones.tiles[].front": '"front": "app" or "browser", the app in front',
    "phones.zoomed_out": "phones_zoom: the zoom every viewer shares",
    "phones.zoom_at": "phones_zoom: when the current zoom state took effect",
    "tiles[].borrowed.until": '"borrowed": {"session", "viewer", "since", "until"}',
    "tiles[].gpu_stats": '"gpu_stats": { ... }, the agent\'s readings',
    "fleet.power.hosts[]": '"hosts": [{"host": "i-...", "phases": [{"phase", "at"}]}]',
    "tiles[].last_relaunch.phases.ack_ms": "Agent, `timings`: fcvm's own restore clock",
    "tiles[].last_relaunch.phases.total_ms": "Agent, `timings`: the relaunch start to the first frame",
  };
  /** The mock's own, read by nothing the real coordinator feeds. */
  const MOCK_ONLY: Record<string, string> = {
    "scene.camera[].x": "the mock renderer's flat test pattern pans by x, y and zoom, not pos and look",
    "scene.camera[].y": "the same",
    "scene.camera[].zoom": "the same",
  };
  const shapes = (v: unknown, at = "", out = new Set<string>()): Set<string> => {
    if (v !== null && typeof v === "object") {
      const arr = Array.isArray(v);
      for (const [k, x] of arr ? v.map((y, i) => [i, y] as const) : Object.entries(v)) shapes(x, arr ? `${at}[]` : at ? `${at}.${k}` : String(k), out);
      if (!arr) out.add(at);
    } else out.add(at);
    return out;
  };
  it("sends nothing the coordinator does not", () => {
    expect(seenStates.length).toBeGreaterThan(20);
    const coordinator = new Set<string>();
    for (const v of Object.values(fixture.views)) shapes(v, "", coordinator);
    const allowed = (p: string) =>
      coordinator.has(p) || [...Object.keys(DOCUMENTED), ...Object.keys(MOCK_ONLY)].some((d) => p === d || p.startsWith(`${d}.`) || p.startsWith(`${d}[]`));
    const mock = new Set<string>();
    for (const st of seenStates) shapes(st, "", mock);
    expect([...mock].filter((p) => p !== "" && !allowed(p)).sort()).toEqual([]);
  });
});

describe("mock renderer, more streams than it can draw", () => {
  it("drops whole frames: every stream gets the same frame numbers, so the page can draw them at one t", async () => {
    // One render thread asked for eight 360-high tiles at 30 fps: it draws a few frames a
    // second. A renderer behind on its clock skips frames for every tile at once; skipping
    // per stream gives each tile a different subset of t, and the page, which draws every
    // tile at one common t, then has no t that all of them hold.
    const scene = coord.patternScene();
    const r = new MockRenderers({ port: 0, publicHost: "localhost", fps: 30, threads: 1, maxHeight: 360, epochUnixMs: scene.epoch_unix_ms, scene: () => scene });
    await r.listen();
    const ids = Array.from({ length: 8 }, (_, i) => `t${i}`);
    ids.forEach((id, i) => r.setTile(id, { x: (i % 4) / 4, y: Math.floor(i / 4) / 2, w: 0.25, h: 0.5 }));
    const got = new Map<string, number[]>(ids.map((id) => [id, []]));
    const sockets = ids.map((id) => {
      const ws = new WebSocket(`${r.frameUrl(id)}?h=360`);
      ws.on("message", (d, bin) => {
        if (!bin) return;
        const p = parseFrame(new Uint8Array(d as Buffer));
        if (p.ok) got.get(id)!.push(p.frame.frame);
      });
      return ws;
    });
    await new Promise((res) => setTimeout(res, 4000));
    for (const ws of sockets) ws.close();
    await r.close();
    // Frames after the first second, once every encoder has started.
    const first = Math.max(...ids.map((id) => got.get(id)![0] ?? Infinity));
    const sets = ids.map((id) => new Set(got.get(id)!.filter((n) => n >= first + 30)));
    const all = new Set<number>();
    for (const s of sets) for (const n of s) all.add(n);
    const everywhere = [...all].filter((n) => sets.every((s) => s.has(n)));
    // It is behind (far fewer than 30 frames a second) ...
    expect(all.size).toBeGreaterThan(0);
    expect(all.size).toBeLessThan(2.5 * 30);
    // ... and still every frame number it sent, it sent on every stream (the last one may be in flight).
    expect(everywhere.length, `frames on all 8 streams: ${everywhere.length} of ${all.size}`).toBeGreaterThanOrEqual(all.size - 1);
  }, 20_000);
});

// Last: it takes the mock's GPUs away, which restarts every aggregate.
describe("the mock's machine reports", () => {
  const isMachines = (m: Record<string, unknown>) => m["type"] === "machines";
  const wallHosts = (m: Record<string, unknown>) =>
    (m["hosts"] as { modes: { mode: string }[] }[]).filter((h) => h.modes.some((x) => x.mode === "wall")).length;

  it("lists the GPU hosts it has now, and says them again to a page that is shown again", async () => {
    const page = await live();
    expect(wallHosts(await page.next(isMachines))).toBe(2);
    await admin("/mock/fault", { fcvm_gpus: 0 });
    try {
      const from = page.msgs.length;
      page.ws.send(JSON.stringify({ type: "visibility", visible: false }));
      page.ws.send(JSON.stringify({ type: "visibility", visible: true }));
      // The reply to a ping follows whatever the two before it were answered with.
      page.ws.send(JSON.stringify({ type: "ping", client_unix_ms: 1 }));
      await page.next((m) => m["type"] === "clock");
      const again = page.msgs.slice(from).find(isMachines);
      expect(again, "nothing on being shown again").toBeDefined();
      expect(wallHosts(again!)).toBe(0);
    } finally {
      await admin("/mock/fault", { fcvm_gpus: 2 });
      page.ws.close();
    }
  });

  type Report = { key: string; modes: { mode: string; vms: number | null }[] };
  const wall = (m: unknown) =>
    (m as { hosts: Report[] }).hosts.flatMap((h) => {
      const mode = h.modes.find((x) => x.mode === "wall");
      return mode === undefined ? [] : [[h.key, mode.vms]];
    });
  const report = (c: MockCoordinator) => (c as unknown as { machinesMsg(): unknown }).machinesMsg();

  it("keeps the second host's key when the first is reclaimed", async () => {
    expect(wall(report(coord))).toEqual([["a00000000000", 1], ["a00000000001", 1]]);
    await admin("/mock/fault", { reclaim: "mock-host-1" });
    try {
      expect(wall(report(coord))).toEqual([["a00000000001", 1]]);
    } finally {
      await admin("/mock/fault", { replace_host: "mock-host-1" });
    }
    expect(wall(report(coord))).toEqual([["a00000000000", 1], ["a00000000001", 1]]);
  });

  it("counts a host's wall VMs by the slots it has, not by the GPUs a host can hold", async () => {
    const r = new MockRenderers({ port: 0, publicHost: "localhost", fps: FPS, threads: 1, maxHeight: 360, epochUnixMs: coord.patternScene().epoch_unix_ms, scene: () => one.patternScene() });
    await r.listen();
    const one: MockCoordinator = new MockCoordinator({
      port: 0, fcvmGpus: 1, ec2Gpus: 0, gpusPerHost: 8, fcvmRelaunchMs: 400, ec2RelaunchMs: 900,
      raceEverySecs: 0, firstRaceSecs: 0, cooldownSecs: 1, capacityWaitProb: 0, capacityWaitMs: [0, 0],
      borrowCap: 1, claimSecs: 1, holdSecs: 600, travelSecs: 0.5, turnstileSitekey: null,
      sleepAfterSecs: 0, wakeMs: 800, mediaDir: MEDIA,
      refusedWords: ["forbidden"], checkMs: 20, epochUnixMs: coord.patternScene().epoch_unix_ms, renderers: r,
    });
    await one.listen();
    try {
      expect(wall(report(one))).toEqual([["a00000000000", 1]]);
    } finally {
      await one.close();
      await r.close();
    }
  });
});
