// A mock renders host for Pages mode (`?mode=pages`): two sides rendering the recorded campaign's
// pages on timers, a scripted search for each side's limit, the frame socket of the contract
// written for the frame server's PR (hello, render, stats; want), the images at `/shot`, the
// coordinator's part of the overlay (the three intents, their limits, the expiry) and faults on
// demand. Nothing here is measured: render times are drawn round the recorded campaign's per-page
// medians (fleet/web/core/renders-reference.gen.ts), and every image is drawn here and encoded by
// ffmpeg, never fetched from a site.

import { spawn } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import http from "node:http";
import { WebSocketServer, type WebSocket } from "ws";
import { RENDERS_REFERENCE } from "../core/renders-reference.gen.ts";
import { FFMPEG } from "./encoder.ts";
import type { Reply } from "./phones.ts";

export interface MockRendersOptions {
  /** The frame socket's port (0 asks the kernel) and the names frame_url and frame_url_v4 carry. */
  port: number;
  publicHost: string;
  publicHostV4: string;
  /** The least seconds between two overlay changes from one viewer, and from anyone. */
  changeIntervalS: number;
  globalIntervalS: number;
  /** How long an overlay stays after its last change. */
  overlayMs: number;
  /** A side adds one render in flight this often while it searches. */
  stepMs: number;
  /** Render times are the recorded medians times this. */
  speed: number;
}

export interface MockRendersHost {
  now(): number;
  later(ms: number, fn: () => void): NodeJS.Timeout;
  markDirty(): number;
  /** The fleet is awake: the host runs. */
  awake(): boolean;
  /** The fake text check: words it refuses, and its delay. */
  refusedWords: readonly string[];
  checkMs: number;
}

export const RENDERS_HOST = "mock-renders-1";
const SIDES = ["fcvm", "kitesurf"] as const;
type Side = (typeof SIDES)[number];
export const TRANSFORMS_BOTH = ["mirror", "flip", "rotate", "scale", "zoom", "skew"];
export const TRANSFORMS_CHROMIUM_ONLY = ["invert", "tilt", "blur"];
const MAX_OVERLAY_CHARS = 40;
/** What the mock's fcvm renders say of their restore, at most half of the render: a made-up figure. */
const MOCK_RESTORE_MS = 90;
/** A render out this long is told to the viewers (src/fleet/renders/frames.rs, RENDERING_TOLD_MS). */
export const RENDERING_TOLD_MS = 2000;
/** A slow tile's render (`slow`). */
const SLOW_MS = 30_000;
/** Renders a tile fails in a row before the host says it stopped (fleet/core/src/renders_wall.rs, STOPPED_AFTER). */
const STOPPED_AFTER = 5;
/** The search's hold after a back-off (renders_search.rs, hold_ms). */
const HOLD_MS = 300_000;
/** Connections at most, and from one source address (the contract's limits). */
const MAX_CONNECTIONS = 256;
const MAX_PER_SOURCE = 8;
/** The host lowers a `want` above this to it. */
const MAX_WANT_MS = 3_600_000;
/** A viewer whose socket has not drained for this long is closed. */
const READ_STALL_MS = 20_000;
/** Images kept per tile after it moved on. */
const SHOTS_KEPT = 5;
const WINDOW_MS = 30_000;
/** Unused image grants a connection holds, for each tile. */
const GRANTS_PER_TILE = 16;
/** How long a socket has to send its admission. */
const ADMIT_WAIT_MS = 5000;
/** The drawn screenshot's size: 16:9, small so the mock stays light. */
const W = 480;
const H = 270;

/** The live sites behind the recorded campaign's page ids (public addresses). */
const SITES: Record<string, string> = {
  "blog.cloudflare.com": "https://blog.cloudflare.com/",
  "developer.mozilla.org-en-us": "https://developer.mozilla.org/en-US/",
  "developers.cloudflare.com": "https://developers.cloudflare.com/",
  "en.wikipedia.org": "https://en.wikipedia.org/",
  "example.com": "https://example.com/",
  "news.ycombinator.com": "https://news.ycombinator.com/",
  "todomvc.com-examples-angular-dist-browser": "https://todomvc.com/examples/angular/dist/browser/",
  "todomvc.com-examples-javascript-es6-dist": "https://todomvc.com/examples/javascript-es6/dist/",
  "todomvc.com-examples-preact-dist": "https://todomvc.com/examples/preact/dist/",
  "todomvc.com-examples-react-dist-index.html": "https://todomvc.com/examples/react/dist/index.html",
  "todomvc.com-examples-vue-dist": "https://todomvc.com/examples/vue/dist/",
  "www.elmundo.es": "https://www.elmundo.es/",
  "www.rtp.pt-noticias": "https://www.rtp.pt/noticias/",
  "www.theguardian.com-international": "https://www.theguardian.com/international",
};
/** Pages whose image changes on every render (a clock or a feed on the page), as the busiest did in the campaign. */
const BUSY = new Set(["news.ycombinator.com", "www.theguardian.com-international"]);

const HELD = RENDERS_REFERENCE.regimes.held.sides;
/** The pages in the wall's order: lightest first, by the recorded fcvm median. */
export const MOCK_PAGES: { id: string; url: string }[] = Object.entries(HELD.fcvm.pageMedianMs)
  .sort((a, b) => a[1] - b[1])
  .map(([id]) => ({ id, url: SITES[id] ?? `https://${id}/` }));

function mulberry32(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

interface RenderMsg {
  type: "render";
  side: Side;
  page: string;
  seq: number;
  at: number;
  ms: number;
  restore_ms?: number;
  ok: boolean;
  sha256?: string;
  bytes?: number;
  error?: string;
  level: number;
  skipped: number;
}

interface TileState {
  done: number;
  failed: number;
  failedInRow: number;
  lastMs: number | null;
  lastAt: number | null;
  recent: number[];
  variant: number;
  latest: RenderMsg | null;
  shots: { sha: string; jpeg: Buffer }[];
}

interface Search {
  level: number;
  phase: "starting" | "adding" | "holding";
  limit: number | null;
  backedOff: { from: number; cause: string; ratio?: number; pressure?: number; at: number } | null;
  curve: Map<number, { renders_per_s: number; render_ms: number }>;
  nextAt: number;
}

interface SideState {
  since: number;
  done: number;
  failed: number;
  seq: number;
  next: number;
  active: { page: number; start: number; end: number; ms: number }[];
  recent: { at: number; page: number; ms: number }[];
  search: Search;
  tiles: TileState[];
}

interface Conn {
  ws: WebSocket;
  source: string;
  viewer: string;
  /** Since when its send buffer has held bytes, or null while it reads. */
  stalledSince: number | null;
  perTileMs: number;
  pending: Map<string, RenderMsg>;
  sentAt: Map<string, number>;
  /** Per tile: since when it renders, as this connection was last told. */
  told: Map<string, number | null>;
  /** The images it may fetch, by grant, each once. */
  grants: Map<string, { side: Side; page: string; sha: string }>;
}

interface Overlay {
  text: string | null;
  transform: string | null;
  chromium_only: boolean;
  until: number;
  seq: number;
  by: string;
}

/** A 3x5 pixel font for the overlay's text: letters, digits, a few marks; anything else is a block. */
const FONT: Record<string, string> = {
  A: "010101111101101", B: "110101110101110", C: "011100100100011", D: "110101101101110", E: "111100110100111",
  F: "111100110100100", G: "011100101101011", H: "101101111101101", I: "111010010010111", J: "001001001101010",
  K: "101101110101101", L: "100100100100111", M: "101111111101101", N: "110101101101101", O: "010101101101010",
  P: "110101110100100", Q: "010101101110011", R: "110101110101101", S: "011100010001110", T: "111010010010010",
  U: "101101101101111", V: "101101101101010", W: "101101111111101", X: "101101010101101", Y: "101101010010010",
  Z: "111001010100111", "0": "111101101101111", "1": "010110010010111", "2": "110001010100111", "3": "110001010001110",
  "4": "101101111001001", "5": "111100110001110", "6": "011100111101111", "7": "111001010010010", "8": "111101111101111",
  "9": "111101111001110", " ": "000000000000000", "!": "010010010000010", ".": "000000000000010", ",": "000000000010100",
  "?": "110001010000010", "'": "010010000000000", "-": "000000111000000",
};

/** The page as the mock draws it: an RGB colour at (x, y), with the overlay's band. */
function drawPage(page: string, variant: number, text: string | null): (x: number, y: number) => [number, number, number] {
  const h = createHash("sha256").update(page).digest();
  const hue: [number, number, number] = [60 + (h[0]! % 160), 60 + (h[1]! % 160), 60 + (h[2]! % 160)];
  const lines = Array.from({ length: 9 }, (_, i) => 0.35 + ((h[3 + i]! % 60) / 100));
  const glyphs = text === null ? null : [...text.toUpperCase()].map((c) => FONT[c] ?? "111111111111111");
  const scale = 4;
  const textW = glyphs === null ? 0 : glyphs.length * 4 * scale;
  const tx0 = Math.round((W - textW) / 2);
  const ty0 = Math.round(H * 0.72);
  return (x, y) => {
    if (x < 0 || y < 0 || x >= W || y >= H) return [235, 238, 242];
    if (glyphs !== null && y >= ty0 - 8 && y < ty0 + 5 * scale + 8) {
      const gx = Math.floor((x - tx0) / scale);
      const gy = Math.floor((y - ty0) / scale);
      const g = glyphs[Math.floor(gx / 4)];
      if (g && gx >= 0 && gx % 4 < 3 && gy >= 0 && gy < 5 && g[gy * 3 + (gx % 4)] === "1") return [255, 236, 120];
      return [20, 22, 28];
    }
    if (y < H * 0.12) return hue;
    // a block that moves with the variant: the page's changing part
    const bx = 20 + ((variant * 53) % (W - 140));
    if (y > H * 0.18 && y < H * 0.5 && x > bx && x < bx + 100) return [hue[2], hue[0], hue[1]];
    const row = Math.floor((y - H * 0.18) / (H * 0.07));
    if (row >= 0 && row < lines.length && (y - H * 0.18) % (H * 0.07) < H * 0.035 && x > 20 && x < 20 + lines[row]! * (W - 40)) return [168, 172, 180];
    return [250, 251, 252];
  };
}

/** The transform's inverse on a point of the image: where on the page it comes from. */
function sourcePoint(name: string | null, x: number, y: number): [number, number] {
  const cx = W / 2;
  const cy = H / 2;
  switch (name) {
    case "mirror":
      return [W - 1 - x, y];
    case "flip":
      return [x, H - 1 - y];
    case "rotate":
      return [W - 1 - x, H - 1 - y];
    case "scale":
      return [cx + (x - cx) / 0.7, cy + (y - cy) / 0.7];
    case "zoom":
      return [cx + (x - cx) / 1.5, cy + (y - cy) / 1.5];
    case "skew":
      return [x - (y - cy) * 0.35, y];
    case "tilt":
      return [x, y - (x - cx) * 0.25];
    default:
      return [x, y];
  }
}

function drawImage(page: string, variant: number, text: string | null, transform: string | null): Buffer {
  const at = drawPage(page, variant, text);
  const px = Buffer.alloc(W * H * 3);
  for (let y = 0; y < H; y++) {
    for (let x = 0; x < W; x++) {
      const [sx, sy] = sourcePoint(transform, x, y);
      let c = at(Math.round(sx), Math.round(sy));
      if (transform === "invert") c = [255 - c[0], 255 - c[1], 255 - c[2]];
      const o = (y * W + x) * 3;
      px[o] = c[0];
      px[o + 1] = c[1];
      px[o + 2] = c[2];
    }
  }
  if (transform === "blur") {
    const src = Buffer.from(px);
    const r = 3;
    for (let y = 0; y < H; y++) {
      for (let x = 0; x < W; x++) {
        for (let ch = 0; ch < 3; ch++) {
          let s = 0;
          let n = 0;
          for (let dx = -r; dx <= r; dx++) {
            const xx = x + dx;
            if (xx < 0 || xx >= W) continue;
            s += src[(y * W + xx) * 3 + ch]!;
            n++;
          }
          px[(y * W + x) * 3 + ch] = Math.round(s / n);
        }
      }
    }
  }
  return px;
}

/** One JPEG from RGB pixels, by ffmpeg. */
function encodeJpeg(rgb: Buffer): Promise<Buffer> {
  return new Promise((resolve, reject) => {
    const p = spawn(FFMPEG, ["-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", `${W}x${H}`, "-i", "pipe:0", "-frames:v", "1", "-c:v", "mjpeg", "-q:v", "5", "-f", "image2pipe", "pipe:1"], { stdio: ["pipe", "pipe", "pipe"] });
    const out: Buffer[] = [];
    let err = "";
    p.stdout.on("data", (d: Buffer) => out.push(d));
    p.stderr.on("data", (d: Buffer) => (err += d.toString()));
    p.on("error", reject);
    p.on("close", (code) => (code === 0 ? resolve(Buffer.concat(out)) : reject(new Error(`ffmpeg exited ${code}: ${err}`))));
    p.stdin.end(rgb);
  });
}

function normaliseText(text: string): { ok: string } | { refused: string } {
  // eslint-disable-next-line no-control-regex
  if (/[\u0000-\u001f\u007f-\u009f]/.test(text)) return { refused: "text holds control characters" };
  if (/[‪-‮⁦-⁩]/.test(text)) return { refused: "text holds direction controls" };
  const t = text.split(/\s+/).filter(Boolean).join(" ");
  if (t === "") return { refused: "text is empty" };
  const n = [...t].length;
  if (n > MAX_OVERLAY_CHARS) return { refused: `text is ${n} characters; the limit is ${MAX_OVERLAY_CHARS}` };
  return { ok: t };
}

export class MockRenders {
  private opts: MockRendersOptions;
  private host: MockRendersHost;
  private rand = mulberry32(2116);
  private sides: Record<Side, SideState>;
  private overlay: Overlay | null = null;
  private overlaySeq = 0;
  private lastChangeBy = new Map<string, number>();
  private lastChangeAt: number | null = null;
  private http: http.Server;
  private wss: WebSocketServer;
  private conns = new Set<Conn>();
  private timers: NodeJS.Timeout[] = [];
  private encoding = new Map<string, Promise<Buffer>>();
  private reportAt: number | null = null;
  private lastReport: Record<string, unknown> | null = null;
  // faults
  private v6Down = false;
  private down = false;
  private draining = false;
  private absent = false;
  private stopped = new Set<string>();
  private unsupported = new Set<string>();
  /** Tiles whose renders take SLOW_MS, one at a time. */
  private slow = new Set<string>();
  /** Tiles (`side/page`) whose images answer 404, and a delay before every image answers. */
  private shotsFail = new Set<string>();
  /** Tests: every handshake is held unanswered, as a host whose packets are dropped. */
  private hang = false;
  /** Tests: every admission is refused, as with keys that have changed. */
  private refuseAll = false;
  private held = new Set<import("node:stream").Duplex>();
  private shotsSlowMs = 0;

  constructor(opts: MockRendersOptions, host: MockRendersHost) {
    this.opts = opts;
    this.host = host;
    const now = host.now();
    const side = (): SideState => ({
      since: now,
      done: 0,
      failed: 0,
      seq: 0,
      next: 0,
      active: [],
      recent: [],
      search: { level: 1, phase: "starting", limit: null, backedOff: null, curve: new Map(), nextAt: now + opts.stepMs * 2 },
      tiles: MOCK_PAGES.map(() => ({ done: 0, failed: 0, failedInRow: 0, lastMs: null, lastAt: null, recent: [], variant: 0, latest: null, shots: [] })),
    });
    this.sides = { fcvm: side(), kitesurf: side() };
    this.http = http.createServer((req, res) => this.serve(req, res));
    this.wss = new WebSocketServer({ noServer: true, perMessageDeflate: false });
    this.http.on("upgrade", (req, socket, head) => {
      socket.on("error", () => {});
      const url = new URL(req.url ?? "/", "http://mock");
      if (url.pathname !== "/frames") {
        socket.end("HTTP/1.1 404 Not Found\r\n\r\n");
        return;
      }
      if (this.hang) {
        this.held.add(socket);
        socket.on("close", () => this.held.delete(socket));
        return;
      }
      // The host is down, gone or asleep, or this viewer has no IPv6 and asked by the IPv6 name.
      if (this.down || this.absent || !this.host.awake() || (this.v6Down && (req.headers.host ?? "").replace(/:\d+$/, "") !== this.opts.publicHostV4)) {
        socket.destroy();
        return;
      }
      // The host checks no Origin. Over its IPv4 name the host's front closes a connection over a
      // limit without a byte; over IPv6 the host answers 503 with the reason.
      const v4 = (req.headers.host ?? "").replace(/:\d+$/, "") === this.opts.publicHostV4;
      const refuse = (why: string) => {
        if (v4) {
          socket.destroy();
          return;
        }
        const body = JSON.stringify({ error: why });
        socket.end(`HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
      };
      const source = req.socket.remoteAddress ?? "";
      if (this.conns.size >= MAX_CONNECTIONS) return refuse(`${MAX_CONNECTIONS} viewers are connected, the most this host takes`);
      if ([...this.conns].filter((c) => c.source === source).length >= MAX_PER_SOURCE) return refuse(`${MAX_PER_SOURCE} connections from this address are open, the most this host takes from one`);
      this.wss.handleUpgrade(req, socket, head, (ws) => this.connect(ws, source));
    });
  }

  listen(): Promise<void> {
    return new Promise((resolve) => {
      this.http.listen(this.opts.port, () => {
        this.timers.push(setInterval(() => this.tick(), 50));
        this.timers.push(setInterval(() => this.statsTick(), 1000));
        resolve();
      });
    });
  }

  get port(): number {
    const a = this.http.address();
    return typeof a === "object" && a ? a.port : this.opts.port;
  }

  frameUrl(): string {
    return `ws://${this.opts.publicHost}:${this.port}/frames`;
  }

  frameUrlV4(): string {
    return `ws://${this.opts.publicHostV4}:${this.port}/frames`;
  }

  // ---- the renders -------------------------------------------------------------------------

  private medianMs(side: Side, page: number): number {
    const id = MOCK_PAGES[page]!.id;
    const m = (HELD[side].pageMedianMs as Record<string, number>)[id] ?? 500;
    return m * this.opts.speed;
  }

  private tick(): void {
    const now = this.host.now();
    if (this.overlay !== null && now >= this.overlay.until) {
      this.overlay = null;
      this.overlaySeq += 1;
      this.restartSearch(now);
      this.host.markDirty();
    }
    if (!this.host.awake() || this.absent) return;
    for (const side of SIDES) this.sideTick(side, now);
    this.flush(now);
    this.tellRendering(now);
  }

  private sideTick(side: Side, now: number): void {
    const s = this.sides[side];
    // finished renders
    const done = s.active.filter((a) => a.end <= now);
    s.active = s.active.filter((a) => a.end > now);
    for (const a of done) void this.complete(side, a.page, a.ms, now);
    // the search
    this.searchTick(side, now);
    // start renders, pages in rotation
    for (let tries = 0; s.active.length < s.search.level && tries < MOCK_PAGES.length * 4; tries++) {
      const page = s.next;
      s.next = (s.next + 1) % MOCK_PAGES.length;
      const failing = this.stopped.has(`${side}/${MOCK_PAGES[page]!.id}`);
      const unsupported = side === "kitesurf" && this.unsupported.has(MOCK_PAGES[page]!.id);
      if (unsupported) continue;
      const slow = this.slow.has(`${side}/${MOCK_PAGES[page]!.id}`);
      if (slow && s.active.some((a) => a.page === page)) continue;
      const ms = slow ? SLOW_MS : failing ? 200 : this.medianMs(side, page) * (0.85 + 0.3 * this.rand()) * (1 + Math.max(0, s.search.level - 10) * 0.004);
      s.active.push({ page, start: now, end: now + ms, ms });
    }
  }

  private searchTick(side: Side, now: number): void {
    const se = this.sides[side].search;
    if (now < se.nextAt) return;
    se.nextAt = now + this.opts.stepMs;
    const knee = Math.round(HELD[side].inFlight) + 1;
    this.recordCurve(side);
    if (se.phase === "starting") {
      se.phase = "adding";
      se.level = 2;
      return;
    }
    if (se.phase === "adding") {
      if (se.level < knee) {
        se.level += 1;
        return;
      }
      // the level that spiked: back to the one below, which held
      se.backedOff = side === "fcvm" ? { from: se.level, cause: "render_time", ratio: 1.31, at: now } : { from: se.level, cause: "cpu_pressure", pressure: 0.21, at: now };
      se.level -= 1;
      se.limit = se.level;
      se.phase = "holding";
      se.nextAt = now + HOLD_MS;
      return;
    }
    // the hold is over: one probe
    se.phase = "adding";
    se.level += 1;
  }

  private recordCurve(side: Side): void {
    const s = this.sides[side];
    const m = this.sideFigures(side, this.host.now());
    if (m.renders_per_s > 0 && m.render_ms !== null) s.search.curve.set(s.search.level, { renders_per_s: m.renders_per_s, render_ms: m.render_ms });
  }

  private restartSearch(now: number): void {
    for (const side of SIDES) {
      const se = this.sides[side].search;
      se.level = 1;
      se.phase = "starting";
      se.limit = null;
      se.backedOff = null;
      se.curve = new Map();
      se.nextAt = now + this.opts.stepMs * 2;
    }
  }

  /** The image a tile's render returned: drawn for the page, its variant, and the overlay as that side's replay serves it. */
  private async shot(side: Side, page: number, variant: number): Promise<{ sha: string; jpeg: Buffer }> {
    const o = this.overlay;
    const transform = o?.transform ?? null;
    const applied = transform !== null && (!o!.chromium_only || side === "fcvm") ? transform : null;
    const key = `${MOCK_PAGES[page]!.id}|${variant}|${o?.text ?? ""}|${applied ?? ""}`;
    let p = this.encoding.get(key);
    if (!p) {
      p = encodeJpeg(drawImage(MOCK_PAGES[page]!.id, variant, o?.text ?? null, applied));
      this.encoding.set(key, p);
      if (this.encoding.size > 400) this.encoding.delete(this.encoding.keys().next().value!);
    }
    const jpeg = await p;
    return { sha: createHash("sha256").update(jpeg).digest("hex"), jpeg };
  }

  private async complete(side: Side, page: number, ms: number, at: number): Promise<void> {
    const s = this.sides[side];
    const t = s.tiles[page]!;
    const id = MOCK_PAGES[page]!.id;
    const level = s.search.level;
    s.seq += 1;
    const seq = s.seq;
    if (this.stopped.has(`${side}/${id}`)) {
      s.failed += 1;
      t.failed += 1;
      t.failedInRow += 1;
      this.publish(side, page, { type: "render", side, page: id, seq, at, ms: Math.round(ms * 10) / 10, ok: false, error: "the page did not load in 30 s", level, skipped: 0 });
      return;
    }
    if (BUSY.has(id)) t.variant += 1;
    const shot = await this.shot(side, page, t.variant % 6);
    s.done += 1;
    t.done += 1;
    t.failedInRow = 0;
    t.lastMs = ms;
    t.lastAt = at;
    t.recent.push(at);
    s.recent.push({ at, page, ms });
    if (!t.shots.some((x) => x.sha === shot.sha)) t.shots = [...t.shots, shot].slice(-SHOTS_KEPT);
    const restore = side === "fcvm" ? { restore_ms: Math.min(MOCK_RESTORE_MS, Math.round(ms * 5) / 10) } : {};
    this.publish(side, page, { type: "render", side, page: id, seq, at, ms: Math.round(ms * 10) / 10, ...restore, ok: true, sha256: shot.sha, bytes: shot.jpeg.length, level, skipped: 0 });
  }

  /** A render into the tile's latest-value cell, and into each connection's one pending slot for the tile. */
  private publish(side: Side, page: number, msg: RenderMsg): void {
    this.sides[side].tiles[page]!.latest = msg;
    const key = `${side}/${msg.page}`;
    for (const c of this.conns) {
      const prev = c.pending.get(key);
      c.pending.set(key, prev ? { ...msg, skipped: prev.skipped + 1 } : msg);
    }
  }

  private flush(now: number): void {
    for (const c of this.conns) {
      // A viewer that does not read is closed once its socket has not drained for READ_STALL_MS.
      if (c.ws.bufferedAmount > 0) {
        c.stalledSince ??= now;
        if (now - c.stalledSince >= READ_STALL_MS) {
          c.ws.terminate();
          continue;
        }
      } else c.stalledSince = null;
      for (const [key, msg] of c.pending) {
        const last = c.sentAt.get(key) ?? -Infinity;
        if (now - last < c.perTileMs) continue;
        c.pending.delete(key);
        c.sentAt.set(key, now);
        if (c.ws.readyState === c.ws.OPEN) c.ws.send(JSON.stringify(this.granted(c, msg)));
      }
    }
  }

  /** As the host does: since when a tile has a render out, once for RENDERING_TOLD_MS, then null when it is over. */
  private tellRendering(now: number): void {
    for (const side of SIDES) {
      MOCK_PAGES.forEach((p, page) => {
        const starts = this.sides[side].active.filter((a) => a.page === page).map((a) => a.start);
        const oldest = starts.length === 0 ? null : Math.min(...starts);
        const since = oldest !== null && now - oldest >= RENDERING_TOLD_MS ? oldest : null;
        const key = `${side}/${p.id}`;
        for (const c of this.conns) {
          if ((c.told.get(key) ?? null) === since || c.ws.readyState !== c.ws.OPEN) continue;
          c.told.set(key, since);
          c.ws.send(JSON.stringify({ type: "rendering", side, page: p.id, since }));
        }
      });
    }
  }

  /** The render as this connection is sent it: with a grant of its image, if it has one. */
  private granted(c: Conn, msg: RenderMsg): RenderMsg & { grant?: string } {
    if (msg.sha256 === undefined) return msg;
    const grant = `v1.${Math.floor(this.host.now() / 1000) + 60}.image.${randomUUID()}.mock`;
    c.grants.set(grant, { side: msg.side, page: msg.page, sha: msg.sha256 });
    while (c.grants.size > GRANTS_PER_TILE * 2 * MOCK_PAGES.length) c.grants.delete(c.grants.keys().next().value!);
    return { ...msg, grant };
  }

  /** The viewer the mock coordinator's admission (`v1.<expiry s>.<viewer>.mock`) names, or null. */
  private admits(data: unknown): string | null {
    try {
      const token = (JSON.parse(String(data)) as { admit?: unknown }).admit;
      const m = typeof token === "string" ? /^v1\.(\d+)\.([A-Za-z0-9:_-]+)\.mock$/.exec(token) : null;
      return m && Number(m[1]) * 1000 >= this.host.now() ? m[2]! : null;
    } catch {
      return null;
    }
  }

  /** A socket is served once its first message is an admission, and closed with 1008 otherwise. */
  private connect(ws: WebSocket, source: string): void {
    const refuse = () => ws.close(1008, "a direct token is required");
    const late = setTimeout(refuse, ADMIT_WAIT_MS);
    ws.on("close", () => clearTimeout(late));
    ws.on("error", () => {});
    ws.once("message", (data) => {
      clearTimeout(late);
      const viewer = this.refuseAll ? null : this.admits(data);
      if (viewer === null) return refuse();
      // One socket a viewer: a newer one closes the older.
      for (const c of this.conns) if (c.viewer === viewer) c.ws.close(1008, "a newer stream holds this viewer's token");
      this.serveViewer(ws, source, viewer);
    });
  }

  private serveViewer(ws: WebSocket, source: string, viewer: string): void {
    const c: Conn = { ws, source, viewer, stalledSince: null, perTileMs: 500, pending: new Map(), sentAt: new Map(), told: new Map(), grants: new Map() };
    this.conns.add(c);
    ws.on("close", () => this.conns.delete(c));
    ws.on("message", (data) => {
      try {
        const m = JSON.parse(String(data)) as { type?: unknown; per_tile_ms?: unknown };
        if (m.type === "want" && typeof m.per_tile_ms === "number" && Number.isFinite(m.per_tile_ms)) c.perTileMs = Math.min(MAX_WANT_MS, Math.max(100, m.per_tile_ms));
      } catch {
        // a message the host cannot read is ignored
      }
    });
    // As the host does: hello, the report at once, then each tile's latest render with skipped 0.
    const now = this.host.now();
    ws.send(JSON.stringify({ type: "hello", v: 1, pages: MOCK_PAGES, sides: [...SIDES], shot: "/shot", at: now }));
    this.lastReport ??= this.report(now);
    ws.send(JSON.stringify({ type: "stats", at: this.lastReport["at"], report: this.lastReport }));
    for (const side of SIDES) {
      for (const t of this.sides[side].tiles) {
        if (!t.latest) continue;
        ws.send(JSON.stringify(this.granted(c, { ...t.latest, skipped: 0 })));
        c.sentAt.set(`${side}/${t.latest.page}`, now);
      }
    }
  }

  private statsTick(): void {
    const now = this.host.now();
    if (!this.host.awake() || this.absent) return;
    const report = this.report(now);
    this.lastReport = report;
    const msg = JSON.stringify({ type: "stats", at: now, report });
    for (const c of this.conns) if (c.ws.readyState === c.ws.OPEN) c.ws.send(msg);
    // the coordinator's copy, every few seconds as a host sends it
    if (this.reportAt === null || now - this.reportAt >= 2000) {
      this.reportAt = now;
      this.host.markDirty();
    }
  }

  private sideFigures(side: Side, now: number): { renders_per_s: number; render_ms: number | null } {
    const s = this.sides[side];
    s.recent = s.recent.filter((r) => r.at >= now - WINDOW_MS);
    const span = Math.min(WINDOW_MS, Math.max(1000, now - s.since));
    const byPage = new Map<number, number[]>();
    for (const r of s.recent) byPage.set(r.page, [...(byPage.get(r.page) ?? []), r.ms]);
    const medians = [...byPage.values()].map((xs) => [...xs].sort((a, b) => a - b)[Math.floor(xs.length / 2)]!);
    return {
      renders_per_s: Math.round((s.recent.length / (span / 1000)) * 100) / 100,
      render_ms: medians.length === 0 ? null : Math.round((medians.reduce((a, b) => a + b, 0) / medians.length) * 10) / 10,
    };
  }

  private report(now: number): Record<string, unknown> {
    const sides: Record<string, unknown> = {};
    const tiles: unknown[] = [];
    for (const side of SIDES) {
      const s = this.sides[side];
      const f = this.sideFigures(side, now);
      const se = s.search;
      sides[side] = {
        search: {
          in_flight: se.level,
          phase: se.phase,
          ...(se.backedOff ? { backed_off: se.backedOff } : {}),
          ...(se.phase === "holding" ? { hold_until: se.nextAt } : {}),
          ...(se.limit !== null ? { limit: se.limit } : {}),
          ...(se.curve.size > 0 ? { curve: [...se.curve.entries()].sort((a, b) => a[0] - b[0]).map(([in_flight, p]) => ({ in_flight, ...p })) } : {}),
        },
        renders_per_s: f.renders_per_s,
        ...(f.render_ms !== null ? { render_ms: f.render_ms } : {}),
        cpus_busy: Math.min(40, Math.round(se.level * (side === "fcvm" ? 2.3 : 1.05) * 10) / 10),
        ...(s.done > 0 ? { cpu_ms_per_render: HELD[side].cpuMsPerRender } : {}),
        done: s.done,
        failed: s.failed,
        since: s.since,
        ...(side === "kitesurf" ? { engines: se.level, recycles: 0 } : {}),
        setup: side === "fcvm" ? { vcpus: "4", memory_mib: "1024", page_size: "2 MiB" } : { recycle_mib: "4096" },
      };
      s.tiles.forEach((t, i) => {
        const id = MOCK_PAGES[i]!.id;
        t.recent = t.recent.filter((a) => a >= now - WINDOW_MS);
        const span = Math.min(WINDOW_MS, Math.max(1000, now - s.since));
        const unsupported = side === "kitesurf" && this.unsupported.has(id);
        const state = unsupported ? "unsupported" : t.failedInRow >= STOPPED_AFTER ? "stopped" : t.done === 0 ? "waiting" : "rendering";
        tiles.push({
          page: id,
          side,
          state,
          ...(state === "unsupported" ? { reason: "WebGL" } : state === "stopped" ? { reason: "the page did not load in 30 s" } : {}),
          renders_per_s: Math.round((t.recent.length / (span / 1000)) * 100) / 100,
          ...(t.lastMs !== null ? { last_ms: Math.round(t.lastMs * 10) / 10, last_at: t.lastAt } : {}),
          done: t.done,
          failed: t.failed,
        });
      });
    }
    return {
      at: now,
      frame_url: this.frameUrl(),
      frame_url_v4: this.frameUrlV4(),
      sides,
      tiles,
      ...(this.overlay !== null ? { overlay_seq: this.overlay.seq } : {}),
    };
  }

  // ---- the coordinator's part ----------------------------------------------------------------

  /** `state.renders` (PROTOCOL.md, "Pages mode"), or undefined while no host runs the mode. */
  state(): Record<string, unknown> | undefined {
    if (this.absent || !this.host.awake()) return undefined;
    const now = this.host.now();
    const o = this.overlay !== null && this.overlay.until > now ? this.overlay : null;
    return {
      host: RENDERS_HOST,
      pages: MOCK_PAGES,
      cpus: 40,
      confined: true,
      // PROTOCOL.md, "Pages mode", `build` names; made-up values
      build: {
        instance_type: "example-instance",
        kernel: "example-kernel",
        fcvm_commit: "0123456789ab",
        kitesurf_commit: "fedcba9876543210fedcba9876543210fedcba98",
        bundle_sha256: "ab".repeat(32),
        viewport: "1280x720",
        vcpus: "4",
        page_size: "2 MiB",
        recycle_mib: "4096",
      },
      ...(this.lastReport !== null && this.reportAt !== null ? { report: this.lastReport, report_at: this.reportAt } : {}),
      // the names the coordinator publishes for the host's socket
      frame_url: this.frameUrl(),
      frame_url_v4: this.frameUrlV4(),
      ...(this.draining ? { draining: true } : {}),
      ...(o !== null ? { overlay: { ...(o.text !== null ? { text: o.text } : {}), ...(o.transform !== null ? { transform: o.transform } : {}), chromium_only: o.chromium_only, until: o.until, seq: o.seq } } : {}),
      transforms: { both: TRANSFORMS_BOTH, chromium_only: TRANSFORMS_CHROMIUM_ONLY },
      max_overlay_chars: MAX_OVERLAY_CHARS,
      change_interval_s: this.opts.changeIntervalS,
    };
  }

  /** The three intents, as the coordinator applies them (fleet/core/src/renders.rs); undefined for any other. */
  async apply<R>(viewer: string, name: string, args: Record<string, unknown>, reply: Reply<R>): Promise<R | undefined> {
    if (name !== "renders_overlay" && name !== "renders_transform" && name !== "renders_clear") return undefined;
    const now = this.host.now();
    if (this.state() === undefined) return reply.refuse("no host runs the pages now");
    let text: string | null = null;
    let transform: string | null = null;
    if (name === "renders_overlay") {
      if (typeof args["text"] !== "string") return reply.refuse("args.text must be a string");
      const n = normaliseText(args["text"]);
      if ("refused" in n) return reply.refuse(n.refused);
      await new Promise((r) => setTimeout(r, this.host.checkMs));
      if (this.host.refusedWords.some((w) => n.ok.toLowerCase().includes(w.toLowerCase()))) return reply.refuse("the text check refused it: not for this wall");
      text = n.ok;
    } else if (name === "renders_transform") {
      const all = [...TRANSFORMS_BOTH, ...TRANSFORMS_CHROMIUM_ONLY];
      if (typeof args["name"] !== "string" || !all.includes(args["name"])) return reply.refuse(`args.name must be one of ${all.join(", ")}`);
      transform = args["name"];
    } else if (this.overlay === null || this.overlay.until <= now) {
      return reply.refuse("nothing is set");
    }
    const mine = this.lastChangeBy.get(viewer);
    if (mine !== undefined && now < mine + this.opts.changeIntervalS * 1000) return reply.refuse(`one change every ${this.opts.changeIntervalS} s`);
    if (this.lastChangeAt !== null && now < this.lastChangeAt + this.opts.globalIntervalS * 1000) return reply.refuse(`the pages changed less than ${this.opts.globalIntervalS} s ago; try again`);
    this.lastChangeBy.set(viewer, now);
    this.lastChangeAt = now;
    this.overlaySeq += 1;
    if (name === "renders_clear") {
      this.overlay = null;
    } else {
      const base = this.overlay !== null && this.overlay.until > now ? this.overlay : null;
      const t = transform ?? base?.transform ?? null;
      this.overlay = {
        text: text ?? base?.text ?? null,
        transform: t,
        chromium_only: t !== null && TRANSFORMS_CHROMIUM_ONLY.includes(t),
        until: now + this.opts.overlayMs,
        seq: this.overlaySeq,
        by: viewer,
      };
    }
    this.restartSearch(now);
    return reply.committed(name === "renders_overlay" ? "text" : name === "renders_transform" ? "transform" : "clear");
  }

  // ---- faults ----------------------------------------------------------------------------------

  /** Tests: `POST /mock/renders` with any of these. `reset` turns every fault off first. */
  fault(b: Record<string, unknown>): void {
    if (b["reset"] === true) {
      this.v6Down = this.down = this.draining = this.absent = false;
      this.stopped.clear();
      this.unsupported.clear();
      for (const side of SIDES) this.sides[side].active = this.sides[side].active.filter((a) => a.ms !== SLOW_MS);
      this.slow.clear();
      this.shotsFail.clear();
      this.shotsSlowMs = 0;
      this.hang = false;
      this.refuseAll = false;
      for (const h of this.held) h.destroy();
      this.held.clear();
      this.overlay = null;
      this.lastChangeBy.clear();
      this.lastChangeAt = null;
    }
    if (typeof b["ipv6_down"] === "boolean") this.v6Down = b["ipv6_down"];
    if (typeof b["down"] === "boolean") {
      this.down = b["down"];
      if (this.down) for (const c of this.conns) c.ws.terminate();
    }
    // A spot interruption notice: the host goes on serving until it is gone (`absent`).
    if (typeof b["draining"] === "boolean") this.draining = b["draining"];
    if (typeof b["absent"] === "boolean") {
      this.absent = b["absent"];
      if (this.absent) for (const c of this.conns) c.ws.terminate();
    }
    if (typeof b["stopped"] === "string") this.stopped.add(b["stopped"]);
    if (typeof b["unsupported"] === "string") this.unsupported.add(b["unsupported"]);
    if (typeof b["slow"] === "string") this.slow.add(b["slow"]);
    if (typeof b["shots_fail"] === "string") this.shotsFail.add(b["shots_fail"]);
    if (typeof b["shots_ok"] === "string") this.shotsFail.delete(b["shots_ok"]);
    if (b["hang"] === true) this.hang = true;
    // Every admission is refused from now on, and the sockets open now end.
    if (typeof b["refuse_admission"] === "boolean") {
      this.refuseAll = b["refuse_admission"];
      if (this.refuseAll) for (const c of this.conns) c.ws.close();
    }
    if (typeof b["shots_slow_ms"] === "number") this.shotsSlowMs = Math.max(0, b["shots_slow_ms"]);
    this.host.markDirty();
  }

  /** Tests: what each connection last asked for. */
  wants(): number[] {
    return [...this.conns].map((c) => c.perTileMs);
  }

  // ---- images -----------------------------------------------------------------------------------

  private serve(req: http.IncomingMessage, res: http.ServerResponse): void {
    res.setHeader("Access-Control-Allow-Origin", "*");
    res.setHeader("Cache-Control", "no-store");
    if ((req.url ?? "/").split("?", 1)[0] !== "/shot") return void res.writeHead(404).end();
    if (req.method === "OPTIONS") {
      res.writeHead(204, { "Access-Control-Allow-Methods": "GET", "Access-Control-Allow-Headers": "authorization", "Access-Control-Max-Age": "86400" }).end();
      return;
    }
    const grant = /^Bearer (.+)$/.exec(req.headers.authorization ?? "")?.[1] ?? "";
    const conn = [...this.conns].find((c) => c.grants.has(grant));
    if (conn === undefined) return void res.writeHead(401).end();
    const { side, page, sha } = conn.grants.get(grant)!;
    conn.grants.delete(grant);
    const shot = this.sides[side].tiles[MOCK_PAGES.findIndex((p) => p.id === page)]!.shots.find((x) => x.sha === sha);
    if (!shot || this.shotsFail.has(`${side}/${page}`)) return void res.writeHead(404).end();
    setTimeout(() => {
      res.writeHead(200, { "Content-Type": "image/jpeg", "Content-Length": shot.jpeg.length }).end(shot.jpeg);
    }, this.shotsSlowMs);
  }

  async close(): Promise<void> {
    for (const t of this.timers) clearInterval(t);
    for (const h of this.held) h.destroy();
    for (const c of this.conns) c.ws.terminate();
    this.wss.close();
    await new Promise<void>((r) => this.http.close(() => r()));
  }
}
