/// <reference lib="webworker" />
// The frame worker: one WebSocket and one WebCodecs VideoDecoder per visible
// tile, a short buffer of decoded frames per tile, and one OffscreenCanvas that
// draws every tile at one common t. The rules (which t, which frame, when to
// reconnect, which height) come from core/; this file is the platform glue.

import {
  BORROW_FADE_MS,
  chooseCommonT,
  SeparatePictures,
  dimByArrival,
  type SeparateTile,
  holdFrame,
  codecFromSps,
  admitChunk,
  heightMessage,
  heightSent,
  heightToSend,
  innerRect,
  frameFitsBox,
  gridBox,
  deviceBox,
  type DeviceBox,
  NO_CROP,
  nalType,
  newStream,
  streamOpened,
  wantHeight,
  type Crop,
  type StreamCtl,
  type TileShow,
  NAL_SPS,
  parseFrame,
  parseStreamHeader,
  reconnectDelayMs,
  RestartCounter,
  frameOpenDeadlineMs,
  admitMessage,
  sameStreamAtAnyHeight,
  releaseBefore,
  SAME_T_EPS,
  splitNals,
  type Box,
  type DrawPlan,
  type DrawSource,
  type DrawTile,
  type ZoomDraw,
  type StreamMode,
  type FrameStats,
  type SyncChoice,
  acquireFrozen,
  FrameLog,
  FramePacer,
  type TileFrameStats,
  accessUnitWithNoReorder,
} from "../../core/index.ts";
import type { BenchStats, CaptureResult, DrawSettings, FromWorker, ToWorker, TraceEntry } from "./worker-msgs.ts";

declare const self: DedicatedWorkerGlobalScope;

const now = () => performance.timeOrigin + performance.now();

interface Held {
  t: number;
  frame: VideoFrame;
  /** The stream's margins when this frame was decoded. */
  crop: Crop;
  grid: Grid | null;
}

type Grid = { fullWidth: number; fullHeight: number; x0: number; y0: number };

class TileStream {
  readonly id: string;
  baseUrl: string;
  url: string;
  height: number;
  /** What height this socket was opened with and has been sent. */
  ctl: StreamCtl;
  ws: WebSocket | null = null;
  decoder: VideoDecoder | null = null;
  codec: string | null = null;
  codedW = 0;
  codedH = 0;
  waitingKey = true;
  frames: Held[] = [];
  attempt = 0;
  retry: ReturnType<typeof setTimeout> | null = null;
  /** Local Unix ms the retry timer fires, while it is set (the tile's "retrying in" readout). */
  retryAt: number | null = null;
  /** Closes a socket that has not opened by its deadline (frameOpenDeadlineMs). */
  openDeadline: ReturnType<typeof setTimeout> | null = null;
  closed = false;
  decodedTimes: number[] = [];
  /** Local ms at which the newest frame was decoded. */
  decodedLast: number | null = null;
  decodeStart = new Map<number, number>();
  /** The header in force when each chunk went to the decoder: its frame is placed by it, not by a newer header. */
  decodeMeta = new Map<number, { crop: Crop; grid: Grid | null }>();
  decodeMs: number[] = [];
  lastW = 0;
  lastH = 0;
  /** The decoded picture's height before its crop (a phone's whole screen, with Robot Park's stamp band). */
  lastFullH = 0;
  /** Margins of the stream as the last header gave them. */
  crop: Crop = NO_CROP;
  /** Where the inner rectangle sits in the whole image's pixel grid (from the header). */
  grid: Grid | null = null;
  /** Bytes of frame messages received, for the bandwidth reading. */
  bytes = 0;
  /** When the tile last went from nothing shown to a frame (for the fade-in). */
  appearedAt: number | null = null;
  /** When each recent frame arrived, was decoded and was first drawn in step (core/lag.ts). */
  readonly log = new FrameLog();
  /** Times the renderer dropped this stream's queue: the link did not carry it (core/linkbudget.ts). */
  readonly restarts = new RestartCounter();

  /** The direct token the next socket sends first (the newest the page was given). */
  admit: string | null;

  constructor(id: string, baseUrl: string, url: string, height: number, admit: string | null) {
    this.id = id;
    this.baseUrl = baseUrl;
    this.url = url;
    this.height = height;
    this.admit = admit;
    this.ctl = newStream(height);
    this.open();
  }

  /** Send the wanted height if the open socket does not have it yet. */
  private syncHeight(): void {
    const h = heightToSend(this.ctl);
    if (h === null || !this.ws) return;
    this.ws.send(heightMessage(h));
    this.ctl = heightSent(this.ctl, h);
  }

  open(): void {
    if (this.closed) return;
    const ws = new WebSocket(this.url);
    ws.binaryType = "arraybuffer";
    this.ws = ws;
    this.ctl = { ...newStream(this.height), wanted: this.height };
    this.restarts.opened();
    this.clearOpenDeadline();
    // A connect whose packets are dropped never fails on its own: close it, which retries.
    this.openDeadline = setTimeout(() => {
      this.openDeadline = null;
      if (this.ws === ws && ws.readyState === WebSocket.CONNECTING) ws.close();
    }, frameOpenDeadlineMs(this.attempt));
    ws.onopen = () => {
      if (this.ws !== ws) return;
      this.clearOpenDeadline();
      // The token first: a renderer that needs one reads it before anything else.
      if (this.admit !== null) ws.send(admitMessage(this.admit));
      this.ctl = streamOpened(this.ctl, true);
      this.syncHeight();
    };
    ws.onmessage = (e) => {
      if (typeof e.data === "string") this.onHeader(e.data);
      else this.onFrame(new Uint8Array(e.data as ArrayBuffer));
    };
    ws.onclose = () => {
      if (this.ws !== ws) return;
      this.ws = null;
      this.clearOpenDeadline();
      this.resetDecoder();
      if (this.closed) return;
      const delay = reconnectDelayMs(this.attempt++);
      this.retryAt = now() + delay;
      this.retry = setTimeout(() => {
        this.retry = null;
        this.retryAt = null;
        this.open();
      }, delay);
    };
    ws.onerror = () => {};
  }

  setHeight(height: number, url: string, admit: string | null): void {
    const reopen = !sameStreamAtAnyHeight(this.url, url);
    this.height = height;
    this.url = url;
    // A renewed token is for the next socket; the open one was admitted when it opened.
    this.admit = admit;
    if (reopen) {
      this.reopen();
      return;
    }
    this.ctl = wantHeight(this.ctl, height);
    this.syncHeight();
  }

  /**
   * The renderer reads the quality from the URL when a socket opens and takes
   * only a height afterwards, so a new quality needs a new socket. The frames
   * already decoded stay up until the new stream's frames replace them.
   */
  private reopen(): void {
    if (this.retry) clearTimeout(this.retry);
    this.retry = null;
    this.retryAt = null;
    this.attempt = 0;
    const old = this.ws;
    // Detached first: the old socket's onclose ignores a socket that is no longer this.ws.
    this.ws = null;
    old?.close();
    this.resetDecoder();
    this.open();
  }

  private onHeader(text: string): void {
    const h = parseStreamHeader(text);
    if (!h) return;
    this.restarts.onHeader(text);
    this.crop = h.crop;
    this.grid = h.grid;
    this.configure(h.codec, h.width, h.height);
  }

  private configure(codec: string, w: number, h: number): void {
    if (this.decoder && this.decoder.state === "configured" && this.codec === codec && this.codedW === w && this.codedH === h) return;
    if (!this.decoder || this.decoder.state === "closed") {
      this.decoder = new VideoDecoder({
        output: (f) => this.onDecoded(f),
        error: () => this.resetDecoder(),
      });
    }
    this.decoder.configure({ codec, codedWidth: w, codedHeight: h, optimizeForLatency: true });
    this.codec = codec;
    this.codedW = w;
    this.codedH = h;
    this.waitingKey = true;
  }

  private onFrame(buf: Uint8Array): void {
    this.bytes += buf.byteLength;
    const arrivedAt = now();
    const p = parseFrame(buf);
    if (!p.ok) return;
    const f = p.frame;
    this.log.arrived(f.t, arrivedAt);
    this.restarts.arrived(f);
    if (f.keyframe && (f.width !== this.codedW || f.height !== this.codedH || !this.decoder || this.decoder.state !== "configured")) {
      // A size change, or no header: take the codec from the keyframe's SPS.
      const sps = splitNals(f.data).find((n) => nalType(n) === NAL_SPS);
      const codec = sps ? codecFromSps(sps) : this.codec;
      if (codec) this.configure(codec, f.width, f.height);
    }
    if (!this.decoder || this.decoder.state !== "configured") return;
    const admit = admitChunk({ waitingKey: this.waitingKey }, { keyframe: f.keyframe, queueSize: this.decoder.decodeQueueSize });
    this.waitingKey = admit.waitingKey;
    if (!admit.decode) return;
    this.attempt = 0;
    const ts = Math.round(f.t * 1e6);
    this.decodeStart.set(ts, performance.now());
    if (this.decodeStart.size > 64) this.decodeStart.delete(this.decodeStart.keys().next().value!);
    this.decodeMeta.set(ts, { crop: this.crop, grid: this.grid });
    if (this.decodeMeta.size > 64) this.decodeMeta.delete(this.decodeMeta.keys().next().value!);
    try {
      // An SPS without a VUI bitstream_restriction makes the decoder hold the
      // level's whole DPB (7 or 8 frames on the wall's tiles) before it outputs
      // each frame; the rewrite says no frame is reordered (core/sps.ts).
      this.decoder.decode(new EncodedVideoChunk({ type: f.keyframe ? "key" : "delta", timestamp: ts, data: accessUnitWithNoReorder(f.data) }));
    } catch {
      this.resetDecoder();
    }
  }

  private onDecoded(frame: VideoFrame): void {
    const t = frame.timestamp / 1e6;
    this.log.decoded(t, now());
    const started = this.decodeStart.get(frame.timestamp);
    if (started !== undefined) {
      this.decodeMs.push(performance.now() - started);
      if (this.decodeMs.length > 120) this.decodeMs.shift();
      this.decodeStart.delete(frame.timestamp);
    }
    if (this.closed) {
      frame.close();
      return;
    }
    const meta = this.decodeMeta.get(frame.timestamp);
    this.decodeMeta.delete(frame.timestamp);
    const crop = meta?.crop ?? this.crop;
    const grid = meta ? meta.grid : this.grid;
    this.lastW = frame.displayWidth - crop.left - crop.right;
    this.lastH = frame.displayHeight - crop.top - crop.bottom;
    this.lastFullH = frame.displayHeight;
    this.decodedLast = now();
    this.decodedTimes.push(this.decodedLast);
    // While a re-tile waits, the frame on screen is kept: the old tiles are drawn from it.
    // While paused, so is the frame the frozen choice shows for this stream: a resize or a new plan redraws from it.
    const heldT = plan.paused ? shownT(lastChoice.show.get(this.id)) : null;
    const keeps = (h: Held) => (pinT !== null && Math.abs(h.t - pinT) <= SAME_T_EPS) || (heldT !== null && Math.abs(h.t - heldT) <= SAME_T_EPS);
    for (const h of holdFrame(this.frames, { t, frame, crop, grid }, keeps)) h.frame.close();
  }

  resetDecoder(): void {
    if (this.decoder && this.decoder.state !== "closed") {
      try {
        this.decoder.close();
      } catch {
        // Already closed.
      }
    }
    this.decoder = null;
    this.codec = null;
    this.codedW = 0;
    this.codedH = 0;
    this.waitingKey = true;
    this.decodeStart.clear();
    this.decodeMeta.clear();
  }

  dropFrames(): void {
    for (const h of this.frames) h.frame.close();
    this.frames = [];
    this.appearedAt = null;
  }

  releaseOlder(t: number): void {
    while (this.frames.length > 1 && this.frames[0]!.t < t) this.frames.shift()!.frame.close();
  }

  frameAt(t: number): Held | null {
    for (const h of this.frames) if (Math.abs(h.t - t) <= SAME_T_EPS) return h;
    return null;
  }

  fps(at: number): number {
    while (this.decodedTimes.length > 0 && this.decodedTimes[0]! < at - 2000) this.decodedTimes.shift();
    return this.decodedTimes.length / 2;
  }

  /** The viewer's Retry: open a socket now instead of after the backoff or the open deadline. */
  retryNow(): void {
    if (this.closed || (this.ws !== null && this.ws.readyState === WebSocket.OPEN)) return;
    if (this.retry) clearTimeout(this.retry);
    this.retry = null;
    this.retryAt = null;
    const old = this.ws;
    // Detached first: the old socket's onclose ignores a socket that is no longer this.ws.
    this.ws = null;
    old?.close();
    this.open();
  }

  private clearOpenDeadline(): void {
    if (this.openDeadline) clearTimeout(this.openDeadline);
    this.openDeadline = null;
  }

  close(): void {
    this.closed = true;
    if (this.retry) clearTimeout(this.retry);
    this.retryAt = null;
    this.clearOpenDeadline();
    const ws = this.ws;
    this.ws = null;
    ws?.close();
    this.resetDecoder();
    this.dropFrames();
  }
}

// ---- state -------------------------------------------------------------------

let canvas: OffscreenCanvas | null = null;
let ctx: OffscreenCanvasRenderingContext2D | null = null;
let dpr = 1;
let plan: DrawPlan = {
  mode: "direct",
  direct: [],
  aggregated: [],
  tiles: [],
  focus: null,
  zoom: null,
  image: null,
  dpr: 1,
  darkFill: "#06080B",
  estimatedBps: 0,
  poster: null,
  paused: false,
  darkFadeMs: 0,
  suspended: false,
  posterFull: false,
  posterFixed: false,
  gen: 0,
  atT: 0,
};
/** A newer layout generation, waiting until every one of its regions has a frame at or after its atT. */
let nextPlan: DrawPlan | null = null;
let retileStarted = 0;
/** The t on screen while a re-tile waits: buffers keep that frame. */
let pinT: number | null = null;
/** The mode being drawn. It becomes plan.mode only once that mode can be drawn whole. */
let shownMode: StreamMode = "direct";
/** The page has been told the mode drawn (its own copy starts out unknown, whatever this worker started with). */
let modeAnnounced = false;
/** When each tile last stopped being dark, for its fade back in. */
const litAt = new Map<string, number>();
const wasDark = new Set<string>();
/** When each tile went dark, for its fade out when the viewer asked for less motion. */
const darkAt = new Map<string, number>();
/** Draws recorded for a test: the t drawn, the mode, regions drawn without a frame, tiles fading dark. */
let trace: TraceEntry[] | null = null;
/** The still (the coordinator's poster, or the video's first frame), drawn where no stream has shown a frame yet. */
let poster: ImageBitmap | null = null;
/** The last picture drawn before the streams closed (a hidden tab), shown until they are back. */
let held: ImageBitmap | null = null;
/** Streams reopened after a suspension; the picture holds until every region has a frame at one t. */
let resuming = false;
/** When the live picture started fading in over the held one. */
let heldFadeFrom: number | null = null;
let resumeStarted = 0;
let posterUrl: string | null = null;
/** Every stream has shown a frame: the poster is no longer drawn. */
let posterRetired = false;
let painted = false;
/** When the current switch began; after SWITCH_HOLD_LIMIT_MS the image stops waiting for it. */
let switchStarted: number | null = null;
const SWITCH_HOLD_LIMIT_MS = 4000;
let settings: DrawSettings = { background: "#000000", dimAlpha: 0.5, fadeInMs: 280 };
/** Broadcast mode: the opened VM's stream whose frame is drawn, and the box drawn in, as last told to the page. */
let zoomDrawn: { key: string; box: Box } | null = null;
const sameDrawn = (a: { key: string; box: Box } | null, b: { key: string; box: Box } | null) =>
  a === b || (a !== null && b !== null && a.key === b.key && a.box.x === b.box.x && a.box.y === b.box.y && a.box.w === b.box.w && a.box.h === b.box.h);
const streams = new Map<string, TileStream>();
let prevT: number | null = null;
let lastChoice: SyncChoice = { T: null, show: new Map() };
let watches: { id: string; tEff: number }[] = [];
const reported = new Set<string>();
let captures: { req: number; points: { x: number; y: number }[] }[] = [];
const drawMs: number[] = [];
const rafMs: number[] = [];
const drawTimes: number[] = [];
/** Local ms at which each new common time was first drawn (the last 2 s): the wall's rate. */
const newTimes: number[] = [];
let lastFrameAt: number | null = null;
/** The even schedule of a paced plan, and the display's refresh interval as measured (report). */
const pacer = new FramePacer();
/** The choice for tiles that are separate pictures (core/separate.ts). */
const separate = new SeparatePictures();
let refreshMs = 1000 / 60;
/** Slower than this is a throttled tab, not a display. */
const MAX_REFRESH_MS = 1000 / 24;

let mainTicks = false;
/** Something other than a new common t needs a redraw (plan, size, a fade, a capture). */
let dirty = true;
let lastSig = "";
/** The background needs painting (a new plan or size); otherwise tiles repaint only their own boxes. */
let needsClear = true;

function post(m: FromWorker): void {
  self.postMessage(m);
}

function sourcesOf(mode: StreamMode, p: DrawPlan = plan): DrawSource[] {
  return mode === "direct" ? p.direct : p.aggregated;
}

/** What a draw shows: the viewer's own GPU alone, else the mosaic, with an opened VM's own stream last (over it). */
function shownSources(p: DrawPlan = plan, mode: StreamMode = shownMode): DrawSource[] {
  if (p.focus) return [p.focus];
  return p.zoom?.source ? [...sourcesOf(mode, p), p.zoom.source] : sourcesOf(mode, p);
}

/** The streams to hold: the mode drawn, the mode wanted (while switching), and an opened tile. */
function wantedSources(): Map<string, DrawSource> {
  const out = new Map<string, DrawSource>();
  if (plan.suspended) return out;
  for (const src of sourcesOf(shownMode)) out.set(keyOf(src), src);
  if (plan.mode !== shownMode) for (const src of sourcesOf(plan.mode)) out.set(keyOf(src), src);
  if (plan.focus) out.set(keyOf(plan.focus), plan.focus);
  if (plan.zoom?.source) out.set(keyOf(plan.zoom.source), plan.zoom.source);
  // A waiting re-tile's streams open now, so its tiles have frames by its frame.
  if (nextPlan) for (const src of shownSources(nextPlan)) out.set(keyOf(src), src);
  return out;
}

/** The t a tile's choice draws, or null when it draws no frame. */
function shownT(show: TileShow | undefined): number | null {
  return show && (show.kind === "sync" || show.kind === "behind") ? show.t : null;
}

/**
 * A stream is the renderer behind a source, so it is keyed by the source and its
 * URL: when a re-tile gives a place another GPU, the old stream keeps drawing the
 * old tiling while the new one starts.
 */
function keyOf(src: DrawSource): string {
  return `${src.id} ${src.baseUrl ?? ""}`;
}

function streamOf(src: DrawSource): TileStream | undefined {
  return streams.get(keyOf(src));
}

function syncStreams(): void {
  const wanted = wantedSources();
  for (const [key, src] of wanted) {
    if (src.url === null || src.baseUrl === null) continue;
    const st = streams.get(key);
    if (!st) streams.set(key, new TileStream(src.id, src.baseUrl, src.url, src.height, src.admit));
    else st.setHeight(src.height, src.url, src.admit);
  }
  for (const [key, st] of streams) {
    const w = wanted.get(key);
    if (!w || w.url === null) {
      st.close();
      streams.delete(key);
    }
  }
}

function loadPoster(url: string | null, fixed: boolean): void {
  if (url === posterUrl) return;
  posterUrl = url;
  if (url === null) return;
  void (async () => {
    try {
      const res = await fetch(url, { cache: fixed ? "default" : "no-store" });
      if (!res.ok || posterUrl !== url) return;
      const bmp = await createImageBitmap(await res.blob());
      if (posterUrl !== url) {
        bmp.close();
        return;
      }
      poster?.close();
      poster = bmp;
      dirty = true;
      needsClear = true;
    } catch {
      // No poster: the image starts dark and fills in as streams arrive.
    }
  })();
}

/** The poster, while it is still drawn under streams that have not arrived. */
function posterOn(): boolean {
  return poster !== null && !posterRetired && plan.image !== null && plan.focus === null;
}

/** Paint the part of the poster under a box. */
function drawPoster(b: Box): void {
  if (!ctx || !poster || !plan.image) return;
  const img = plan.image;
  const [x, y, w, h] = devBox(b);
  // It covers the image, as the video does (wall.css).
  const px = Math.max(img.w / poster.width, img.h / poster.height);
  const sx = (poster.width - img.w / px) / 2 + (b.x - img.x) / px;
  const sy = (poster.height - img.h / px) / 2 + (b.y - img.y) / px;
  ctx.drawImage(poster, sx, sy, b.w / px, b.h / px, x, y, w, h);
}

/** What fills a region with no frame: the held picture while the live one fades in, the poster at first, dark after. */
function fillEmpty(b: Box): void {
  if (held && heldFadeFrom !== null && ctx) {
    const [x, y, w, h] = devBox(b);
    ctx.drawImage(held, x, y, w, h, x, y, w, h);
  } else if (posterOn()) drawPoster(b);
  else fillDark(b);
}

/** The schedules start over when the next plan chooses its frames another way than the one drawn. */
function resetPacing(next: DrawPlan): void {
  if (next.paced === plan.paced && next.separate === plan.separate) return;
  pacer.reset();
  separate.reset();
}

function applyPlan(p: DrawPlan): void {
  // A re-tile: keep drawing the tiles on screen until every tile of the new
  // generation has a frame at or after its first frame, then swap them all at once.
  if (nextPlan !== null && p.gen === nextPlan.gen && !p.suspended) {
    nextPlan = p;
    plan = { ...plan, paused: p.paused, darkFadeMs: p.darkFadeMs };
    dirty = true;
    syncStreams();
    return;
  }
  if (p.gen > plan.gen && prevT !== null && !p.suspended && !plan.suspended && !p.posterFull) {
    nextPlan = p;
    retileStarted = now();
    pinT = prevT;
    plan = { ...plan, paused: p.paused, darkFadeMs: p.darkFadeMs };
    dirty = true;
    syncStreams();
    return;
  }
  nextPlan = null;
  pinT = null;
  const was = plan.suspended;
  if (!was && p.suspended && canvas) {
    // Keep what is on screen: it stays up while hidden and when the tab comes back.
    held?.close();
    held = null;
    void createImageBitmap(canvas).then((b) => {
      if (plan.suspended) held = b;
      else b.close();
    });
  }
  if (was && !p.suspended) {
    resuming = true;
    resumeStarted = now();
    heldFadeFrom = null;
  }
  if (p.posterFull && !plan.posterFull) {
    // Asleep or waking: the poster comes back; the coordinator's is fetched again for the latest picture.
    posterRetired = false;
    if (!p.posterFixed) posterUrl = null;
  }
  resetPacing(p);
  const genChanged = p.gen !== plan.gen;
  plan = p;
  // The opened VM's frame told to the page is no longer what this plan draws there (closed, or another VM).
  const zoomKey = p.zoom?.overBroadcast && p.zoom.source ? keyOf(p.zoom.source) : null;
  if (zoomDrawn !== null && zoomKey !== zoomDrawn.key) {
    zoomDrawn = null;
    post({ type: "zoom-drawn", drawn: null });
  }
  // Taken at once (nothing on screen yet, or suspended): the page's overlays follow now.
  if (genChanged) post({ type: "gen-shown", gen: plan.gen });
  // Once the live image is whole the poster is drawn no more, until the fleet sleeps again.
  if (!posterRetired) loadPoster(p.poster, p.posterFixed);
  dirty = true;
  needsClear = true;
  // Before anything is on screen there is nothing to keep: start in the wanted mode, and say so
  // even when it is the one this worker starts in: the page's record of it starts unset.
  if (prevT === null && (plan.mode !== shownMode || !modeAnnounced)) {
    shownMode = plan.mode;
    modeAnnounced = true;
    post({ type: "mode-shown", mode: shownMode });
  }
  syncStreams();
}

/**
 * Switch to the wanted mode once every one of its regions holds a decoded
 * frame at one t no older than the t on screen: then the next draw shows it
 * whole, at a t that does not go back, and the old streams close after it.
 */
/**
 * While switching: the newest t every incoming region holds. The image on
 * screen does not advance past it, so a later incoming stream (an aggregator
 * joins tiles before it encodes) can catch up with what is shown; the shown
 * streams keep their frames meanwhile. Null when nothing caps.
 */
function switchCap(): number {
  if (plan.mode === shownMode || plan.focus) return Infinity;
  const target = sourcesOf(plan.mode).filter((src) => src.box !== null && src.url !== null);
  if (target.length === 0 || !target.every((src) => (streamOf(src)?.frames.length ?? 0) > 0)) return Infinity;
  if (switchStarted !== null && now() - switchStarted > SWITCH_HOLD_LIMIT_MS) return Infinity;
  const newest = Math.min(...target.map((src) => { const f = streamOf(src)!.frames; return f[f.length - 1]!.t; }));
  // Never below what is on screen: the shown frames at prevT are still held.
  return prevT === null ? newest : Math.max(newest, prevT);
}

function trySwitch(): void {
  if (plan.mode === shownMode) {
    switchStarted = null;
    return;
  }
  switchStarted ??= now();
  const target = sourcesOf(plan.mode).filter((src) => src.box !== null && src.url !== null);
  if (target.length > 0) {
    if (!target.every((src) => streams.has(keyOf(src)))) return;
    const c = chooseCommonT(
      target.map((src) => ({ id: src.id, ts: streamOf(src)!.frames.map((h) => h.t) })),
      prevT,
    );
    if (c.T === null || (prevT !== null && c.T < prevT - SAME_T_EPS)) return;
    if (!target.every((src) => c.show.get(src.id)?.kind === "sync")) return;
  }
  shownMode = plan.mode;
  switchStarted = null;
  dirty = true;
  needsClear = true;
  modeAnnounced = true;
  post({ type: "mode-shown", mode: shownMode });
}

/**
 * Swap to the waiting generation once every one of its regions holds a frame at
 * one t at or after its first frame (or after the switch's 4 s limit, so a region
 * that never answers cannot hold the image forever).
 */
function tryRetile(): void {
  const n = nextPlan;
  if (!n) return;
  const target = shownSources(n).filter((src) => src.box !== null && src.url !== null);
  let ready = now() - retileStarted > SWITCH_HOLD_LIMIT_MS;
  if (!ready && target.every((src) => streams.has(keyOf(src)))) {
    const c = chooseCommonT(
      target.map((src) => ({ id: src.id, ts: streamOf(src)!.frames.filter((h) => h.t >= n.atT - SAME_T_EPS && fitsPlan(h, src, n)).map((h) => h.t) })),
      prevT,
    );
    ready = c.T !== null && c.T >= n.atT - SAME_T_EPS && target.every((src) => c.show.get(src.id)?.kind === "sync");
  }
  if (!ready) return;
  resetPacing(n);
  plan = n;
  nextPlan = null;
  pinT = null;
  dirty = true;
  needsClear = true;
  post({ type: "gen-shown", gen: plan.gen });
  syncStreams();
}

function resize(w: number, h: number, d: number): void {
  dpr = d;
  if (!canvas) return;
  const pw = Math.max(1, Math.round(w * d));
  const ph = Math.max(1, Math.round(h * d));
  if (canvas.width !== pw || canvas.height !== ph) {
    canvas.width = pw;
    canvas.height = ph;
  }
  dirty = true;
  needsClear = true;
}

// ---- drawing -----------------------------------------------------------------

function devBox(b: Box): DeviceBox {
  return deviceBox(b, dpr);
}

/**
 * Whether a frame was rendered for the place a plan draws its source in. After a
 * re-tile's frame the renderers draw the new rectangles, so until the page has the
 * new plan (a late snapshot), those frames do not fit the old boxes and are not drawn:
 * the image holds on the last frame that fits instead of drawing pixels in the wrong place.
 */
function fitsPlan(h: Held, src: DrawSource, p: DrawPlan): boolean {
  if (!p.image || !h.grid || !src.box || p.focus) return true;
  const inner = innerRect({ width: h.frame.displayWidth, height: h.frame.displayHeight, crop: h.crop });
  return frameFitsBox(p.image, h.grid, inner, src.box, dpr);
}

/** A region with no frame to show. */
function fillDark(b: Box): void {
  if (!ctx) return;
  const [x, y, w, h] = devBox(b);
  ctx.fillStyle = plan.darkFill;
  ctx.fillRect(x, y, w, h);
}

/** A dark tile, outlined in its half's colour, at an opacity (for its fade). */
function drawDark(t: DrawTile, alpha: number): void {
  if (!ctx || !t.box) return;
  const [x, y, w, h] = devBox(t.box);
  ctx.globalAlpha = alpha;
  ctx.fillStyle = plan.darkFill;
  ctx.fillRect(x, y, w, h);
  if (w > 2 && h > 2) {
    ctx.strokeStyle = t.outline;
    ctx.lineWidth = Math.max(1, Math.round(dpr));
    const inset = ctx.lineWidth / 2;
    ctx.strokeRect(x + inset, y + inset, w - ctx.lineWidth, h - ctx.lineWidth);
  }
  ctx.globalAlpha = 1;
}

/**
 * The dim around an opened VM: black over the image outside its box, `near` at the box and
 * rising to `far` at the canvas corner farthest from it.
 */
function drawZoomDim(z: ZoomDraw): void {
  if (!ctx || !canvas || !plan.image || (z.near <= 0 && z.far <= 0)) return;
  const [ix, iy, iw, ih] = devBox(plan.image);
  const x0 = Math.max(0, ix);
  const y0 = Math.max(0, iy);
  const x1 = Math.min(canvas.width, ix + iw);
  const y1 = Math.min(canvas.height, iy + ih);
  if (x1 <= x0 || y1 <= y0) return;
  ctx.save();
  ctx.beginPath();
  ctx.rect(x0, y0, x1 - x0, y1 - y0);
  let fill: string | CanvasGradient = `rgba(0,0,0,${z.near})`;
  if (z.box) {
    const [bx, by, bw, bh] = devBox(z.box);
    ctx.rect(bx, by, bw, bh);
    const cx = bx + bw / 2;
    const cy = by + bh / 2;
    const r0 = Math.max(bw, bh) / 2;
    const r1 = Math.max(r0 + 1, Math.hypot(Math.max(cx, canvas.width - cx), Math.max(cy, canvas.height - cy)));
    const g = ctx.createRadialGradient(cx, cy, r0, cx, cy, r1);
    g.addColorStop(0, `rgba(0,0,0,${z.near})`);
    g.addColorStop(1, `rgba(0,0,0,${z.far})`);
    fill = g;
  }
  ctx.clip("evenodd");
  ctx.fillStyle = fill;
  ctx.fillRect(x0, y0, x1 - x0, y1 - y0);
  ctx.restore();
}

/** The frames each shown source's stream holds for the place the plan draws it. */
function buffersOf(shown: DrawSource[]): { id: string; ts: number[] }[] {
  return shown
    .filter((src) => src.box !== null && streams.has(keyOf(src)))
    .map((src) => ({ id: src.id, ts: streamOf(src)!.frames.filter((h) => fitsPlan(h, src, plan)).map((h) => h.t) }));
}

/** Each shown source's frames, for tiles that are separate pictures. */
function separateTiles(drawable: DrawSource[]): SeparateTile[] {
  return buffersOf(drawable).map((b, i) => {
    const st = streamOf(drawable[i]!)!;
    return { id: b.id, ts: b.ts, freshAt: st.decodedLast, decodedAt: (t: number) => st.log.decodedAt(t) };
  });
}

/** When the last of the sources in step at a choice's t had its frame decoded, local Unix ms. */
function readyMs(c: SyncChoice, sources: DrawSource[]): number | null {
  let ms: number | null = null;
  for (const src of sources) {
    const show = c.show.get(src.id);
    if (show?.kind !== "sync") continue;
    const at = streamOf(src)!.log.decodedAt(show.t);
    if (at !== null && (ms === null || at > ms)) ms = at;
  }
  return ms;
}

function draw(): void {
  if (!ctx || !canvas) return;
  const t0 = performance.now();
  if (lastFrameAt !== null) {
    rafMs.push(t0 - lastFrameAt);
    if (rafMs.length > 240) rafMs.shift();
  }
  lastFrameAt = t0;

  // Suspended (a hidden tab): no streams, nothing new to draw; the canvas keeps its picture.
  if (plan.suspended) {
    answerCaptures(null);
    return;
  }
  // Paused, the picture holds the frozen choice. It is taken again over what is shown now when
  // a shown source is not in it (an opened tile, once its stream has a frame), or when the frame
  // every shown source's entry names is gone (suspension closed the streams and dropped their frames).
  // A source that lost its frame while others kept theirs (its stream closed and reopened) is not
  // a reason to move the picture: it takes a frame of its own and the rest stay as they were.
  let unfrozen = false;
  let acquired: SyncChoice | null = null;
  if (plan.paused) {
    const shown = shownSources();
    const lost = new Set<string>();
    let kept = 0;
    for (const src of shown) {
      const st = src.box !== null ? streamOf(src) : undefined;
      if (st === undefined) continue;
      const entry = lastChoice.show.get(src.id);
      if (entry === undefined) {
        if (st.frames.some((h) => fitsPlan(h, src, plan))) unfrozen = true;
        continue;
      }
      const t = shownT(entry);
      if (t === null) continue;
      if (st.frameAt(t) === null) lost.add(src.id);
      else kept++;
    }
    if (lost.size > 0 && kept === 0) unfrozen = true;
    if (!unfrozen) {
      let base = lastChoice;
      if (lost.size > 0) {
        base = { T: lastChoice.T, show: new Map(lastChoice.show) };
        for (const id of lost) base.show.set(id, { kind: "empty" });
      }
      acquired = acquireFrozen(base, buffersOf(shown));
    }
    // A frozen picture stops drawing, which is when the held bitmap would be let go.
    if (heldFadeFrom !== null) dirty = true;
  }
  // Paused: the picture holds what it shows; only a new plan, a size or a newly shown source redraws it.
  if (plan.paused && !unfrozen && acquired === null && !dirty && captures.length === 0) return;
  if (!plan.paused) trySwitch();
  if (nextPlan && !plan.paused) tryRetile();
  // The mode drawn can have changed in the switch above.
  const shown = shownSources();
  const drawable = shown.filter((src) => src.box !== null && streams.has(keyOf(src)));
  const buffers = buffersOf(shown);
  // Frames that do not fit (a re-tile the page has not heard of yet): keep the one on screen.
  if (!nextPlan) pinT = drawable.some((src) => streamOf(src)!.frames.some((h) => !fitsPlan(h, src, plan))) ? prevT : null;
  // While a re-tile waits, the old tiles show only frames from before its first frame.
  const cap = nextPlan ? Math.min(switchCap(), nextPlan.atT - SAME_T_EPS) : switchCap();
  // The tiles in step on the previous draw may lag a little more before they stop holding the image (sync.ts).
  const inStep = new Set([...lastChoice.show].filter(([, sh]) => sh.kind === "sync" && Math.abs(sh.t - lastChoice.T!) <= SAME_T_EPS).map(([id]) => id));
  const pick = (maxT: number) => chooseCommonT(buffers, prevT, undefined, maxT, inStep);
  const common = () => {
    const c = plan.paced ? pacer.choose({ now: now(), refreshMs, prevT, maxT: cap, pick, readyMs: (x) => readyMs(x, drawable) }) : pick(cap);
    return plan.dimByArrival ? dimByArrival(c, separateTiles(drawable), now()) : c;
  };
  const choice =
    plan.paused && !unfrozen
      ? (acquired ?? lastChoice)
      : plan.separate
        ? separate.choose({ tiles: separateTiles(drawable), prev: lastChoice, now: now(), refreshMs, paced: plan.paced === true })
        : common();
  if (resuming) {
    // Back from hidden: the picture holds until every region has a frame at one
    // t (the mode switch's rule), then the live image fades in over it.
    const live = shown.filter((src) => src.box !== null && src.url !== null);
    // A region that never sends a frame stops holding the rest after the switch's limit.
    const ready =
      (choice.T !== null && live.every((src) => choice.show.get(src.id)?.kind === "sync")) || now() - resumeStarted > SWITCH_HOLD_LIMIT_MS || plan.zoom?.overBroadcast === true;
    if (!ready) {
      if (held && (dirty || needsClear) && ctx && canvas) {
        ctx.drawImage(held, 0, 0, canvas.width, canvas.height);
        dirty = false;
        needsClear = false;
      }
      if (trace) trace.push({ T: prevT, mode: shownMode, missing: 0, darkIn: 0, poster: false, held: true, gen: plan.gen });
      answerCaptures(prevT);
      return;
    }
    resuming = false;
    heldFadeFrom = now();
    for (const src of live) {
      const st = streamOf(src);
      if (st) st.appearedAt = null;
    }
    dirty = true;
  }
  if (choice.T !== null && (lastChoice.T === null || Math.abs(choice.T - lastChoice.T) > SAME_T_EPS)) newTimes.push(now());
  lastChoice = choice;
  if (choice.T !== null) prevT = choice.T;

  // Frames change at the renderers' rate, not the display's: draw only when
  // what would be drawn changed.
  let sig = `${shownMode}|${String(choice.T)}`;
  for (const [id, sh] of choice.show) sig += `|${id}:${sh.kind}${"t" in sh ? sh.t : ""}`;
  if (!dirty && sig === lastSig && captures.length === 0) return;
  lastSig = sig;
  dirty = false;

  ctx.globalAlpha = 1;
  // Zoomed, the dim goes over the whole image each draw, so the image is painted whole each draw.
  if (plan.zoom) needsClear = true;
  if (needsClear) {
    ctx.fillStyle = settings.background;
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    if (posterOn()) drawPoster(plan.image!);
    needsClear = false;
  }
  ctx.imageSmoothingEnabled = true;
  ctx.imageSmoothingQuality = "high";
  const at = now();
  let missing = 0;
  // What this draw put on the canvas part-way through a fade: a capture says so, since its
  // pixels are blended with what is under them, not the picture at T.
  const fading = new Set<string>();
  for (const src of shown) {
    if (!src.box) continue;
    const st = streamOf(src);
    const show = choice.show.get(src.id);
    const frame = st && show && (show.kind === "sync" || show.kind === "behind") ? st.frameAt(show.t) : null;
    if (!st || !show || !frame) {
      if (st) st.appearedAt = null;
      if (src.url !== null) missing++;
      // An opened VM's own stream with no frame yet leaves its aggregate's picture of it showing.
      if (src !== plan.zoom?.source || shownMode === "direct") fillEmpty(src.box);
      continue;
    }
    const inner = innerRect({ width: frame.frame.displayWidth, height: frame.frame.displayHeight, crop: frame.crop });
    // In the mosaic the inner rectangle goes where the stream says it sits in
    // the whole image (x0, y0 of full_width x full_height); opened, it fills its box.
    const [x, y, w, h] = plan.image && frame.grid && !plan.focus ? gridBox(plan.image, frame.grid, inner.sw, inner.sh, dpr) : devBox(src.box);
    if (st.appearedAt === null) st.appearedAt = at;
    if (show.kind === "sync") st.log.drawn(show.t, at);
    // Over the broadcast the canvas is shown only once this frame is drawn: nothing to fade in over.
    const fade = src === plan.zoom?.source && plan.zoom.overBroadcast ? 1 : Math.min(1, (at - st.appearedAt) / settings.fadeInMs);
    if (fade < 1) {
      fillEmpty(src.box);
      dirty = true;
      fading.add(src.id);
    }
    ctx.globalAlpha = fade;
    // Only the inner rectangle shows: the whole frame is drawn scaled so its
    // inner rectangle covers the box, clipped to the box. (WebKit ignores a
    // VideoFrame's source rectangle and visibleRect when drawing.)
    const kx = w / inner.sw;
    const ky = h / inner.sh;
    if (inner.sx === 0 && inner.sy === 0 && inner.sw === frame.frame.displayWidth && inner.sh === frame.frame.displayHeight) {
      ctx.drawImage(frame.frame, x, y, w, h);
    } else {
      ctx.save();
      ctx.beginPath();
      ctx.rect(x, y, w, h);
      ctx.clip();
      ctx.drawImage(frame.frame, x - inner.sx * kx, y - inner.sy * ky, frame.frame.displayWidth * kx, frame.frame.displayHeight * ky);
      ctx.restore();
    }
    ctx.globalAlpha = 1;
    if (show.kind === "behind") {
      ctx.fillStyle = `rgba(0,0,0,${settings.dimAlpha})`;
      ctx.fillRect(x, y, w, h);
    }
  }
  // Each tile's own state, the same in both modes: dark while it relaunches
  // (outlined in its half's colour), fading out when it comes back.
  let darkIn = 0;
  if (!plan.focus) {
    for (const t of plan.tiles) {
      if (!t.box) continue;
      if (t.dark) {
        if (!wasDark.has(t.id)) {
          wasDark.add(t.id);
          // A tile still fading back in starts its dark-out from where it is.
          darkAt.set(t.id, at);
        }
        litAt.delete(t.id);
        const since = darkAt.get(t.id) ?? at;
        const fadeMs = Math.max(plan.darkFadeMs, t.slowFade ? BORROW_FADE_MS : 0);
        const alpha = fadeMs > 0 ? Math.min(1, (at - since) / fadeMs) : 1;
        if (alpha < 1) {
          darkIn++;
          dirty = true;
        }
        drawDark(t, alpha);
        continue;
      }
      darkAt.delete(t.id);
      if (wasDark.has(t.id)) {
        wasDark.delete(t.id);
        litAt.set(t.id, at);
      }
      const since = litAt.get(t.id);
      if (since === undefined) continue;
      const left = 1 - (at - since) / settings.fadeInMs;
      if (left <= 0) {
        litAt.delete(t.id);
        continue;
      }
      drawDark(t, left);
      dirty = true;
      fading.add(t.id);
    }
  }
  if (plan.zoom) drawZoomDim(plan.zoom);
  // Broadcast mode: tell the page once the opened VM's own frame is in its box, and where this draw
  // put it (the plan drawn, which during a re-tile's hold is not yet the page's newest).
  const zs = plan.zoom?.overBroadcast ? plan.zoom.source : null;
  const zsShow = zs ? choice.show.get(zs.id) : undefined;
  const zsDrawn = zs !== null && zs.box !== null && shownT(zsShow) !== null && streamOf(zs)?.frameAt(shownT(zsShow)!) != null ? { key: keyOf(zs), box: zs.box } : null;
  if (!sameDrawn(zsDrawn, zoomDrawn)) {
    zoomDrawn = zsDrawn;
    post({ type: "zoom-drawn", drawn: zsDrawn });
  }
  for (const src of shown) {
    const st = streamOf(src);
    if (!st) continue;
    const keep = releaseBefore(choice, src.id);
    if (keep !== null) st.releaseOlder(keep);
  }
  // The held picture goes once the live one has faded in over it.
  if (heldFadeFrom !== null && at - heldFadeFrom > settings.fadeInMs + 50) {
    heldFadeFrom = null;
    held?.close();
    held = null;
  }
  if (trace) {
    trace.push({ T: choice.T, mode: shownMode, missing, darkIn, poster: posterOn(), held: heldFadeFrom !== null, gen: plan.gen });
    if (trace.length > 20_000) trace.shift();
  }
  // The poster goes once every stream drawn has shown a frame.
  if (!posterRetired && !plan.posterFull && poster && shown.length > 0 && shown.every((src) => src.box === null || src.url === null || streamOf(src)?.appearedAt != null)) {
    posterRetired = true;
    dirty = true;
  }
  if (!painted && (posterOn() || shown.some((src) => streamOf(src)?.appearedAt != null))) {
    painted = true;
    post({ type: "painted" });
  }

  // Captures read back exactly what this draw put on the canvas.
  if (captures.length > 0) {
    const shownBy: Record<string, string> = {};
    for (const [id, sh] of choice.show) shownBy[id] = sh.kind === "sync" || sh.kind === "behind" ? `${sh.kind}@${sh.t}` : sh.kind;
    for (const t of plan.tiles) if (t.dark) shownBy[t.id] = "dark";
    for (const id of fading) shownBy[id] = `fade@${shownBy[id] ?? ""}`;
    answerCaptures(choice.T, shownBy);
  }

  if (choice.T !== null) {
    for (const w of watches) {
      if (!reported.has(w.id) && choice.T >= w.tEff - SAME_T_EPS) {
        reported.add(w.id);
        post({ type: "camera-drawn", id: w.id, drawnAt: at });
      }
    }
  }

  const spent = performance.now() - t0;
  drawMs.push(spent);
  if (drawMs.length > 240) drawMs.shift();
  drawTimes.push(at);
}

/** Answer pending captures from what the canvas holds now. */
function answerCaptures(T: number | null, shownBy: Record<string, string> = {}): void {
  if (captures.length === 0 || !ctx) return;
  for (const c of captures) {
    const pixels = c.points.map((p) => {
      const d = ctx!.getImageData(Math.floor(p.x * dpr), Math.floor(p.y * dpr), 1, 1).data;
      return [d[0]!, d[1]!, d[2]!, d[3]!] as [number, number, number, number];
    });
    const result: CaptureResult = { req: c.req, T, shown: shownBy, pixels, mode: shownMode };
    post({ type: "capture", result });
  }
  captures = [];
}

/** Every region the image draws has a stream that has shown a frame, and no resume is holding the picture. */
function allLive(): boolean {
  if (plan.focus || resuming || plan.suspended) return false;
  const drawn = sourcesOf(shownMode).filter((src) => src.box !== null && src.url !== null);
  return drawn.length > 0 && drawn.every((src) => streamOf(src)?.appearedAt != null);
}

/** The drawn sources whose stream has shown a frame, by stream key. */
function liveKeys(): string[] {
  return sourcesOf(shownMode)
    .filter((src) => src.box !== null && src.url !== null && streamOf(src)?.appearedAt != null)
    .map(keyOf);
}

function pct(xs: readonly number[], p: number): number {
  if (xs.length === 0) return 0;
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.min(s.length - 1, Math.floor(p * s.length))]!;
}

function report(): void {
  const at = now();
  while (drawTimes.length > 0 && drawTimes[0]! < at - 2000) drawTimes.shift();
  while (newTimes.length > 0 && newTimes[0]! < at - 2000) newTimes.shift();
  if (rafMs.length > 0) refreshMs = Math.min(MAX_REFRESH_MS, pct(rafMs, 0.5));
  const tiles: Record<string, TileFrameStats> = {};
  let decoded = 0;
  let bytes = 0;
  const decodeAll: number[] = [];
  for (const s of streams.values()) {
    const id = s.id;
    const fps = s.fps(at);
    decoded += fps;
    bytes += s.bytes;
    decodeAll.push(...s.decodeMs.slice(-20));
    const show = lastChoice.show.get(id);
    tiles[id] = {
      connected: s.ws !== null && s.ws.readyState === WebSocket.OPEN,
      fps,
      newestT: s.frames.length > 0 ? s.frames[s.frames.length - 1]!.t : null,
      width: s.lastW,
      height: s.lastH,
      fullHeight: s.lastFullH,
      behind: show?.kind === "behind",
      decodeMs: s.decodeMs.length > 0 ? pct(s.decodeMs, 0.5) : null,
      lag: s.log.summary(),
      bytes: s.bytes,
      failures: s.attempt,
      restarts: s.restarts.count,
      retryAt: s.retryAt,
    };
  }
  const stats: FrameStats = {
    at,
    T: lastChoice.T,
    tiles,
    drawMsP50: pct(drawMs, 0.5),
    drawMsP95: pct(drawMs, 0.95),
    rafMsP50: pct(rafMs, 0.5),
    rafMsP95: pct(rafMs, 0.95),
    allLive: allLive(),
    live: liveKeys(),
    mode: shownMode,
    wallFps: newTimes.length / 2,
  };
  const kinds = [...lastChoice.show.values()];
  const bench: BenchStats = {
    decodeMsP50: pct(decodeAll, 0.5),
    decodeMsP95: pct(decodeAll, 0.95),
    decodedPerSec: decoded,
    bytesReceived: bytes,
    drawsPerSec: drawTimes.length / 2,
    tilesSynced: kinds.filter((k) => k.kind === "sync").length,
    tilesBehind: kinds.filter((k) => k.kind === "behind").length,
    tilesDrawn: shownSources().filter((src) => src.box !== null).length,
  };
  post({ type: "stats", stats, bench });
}

function loop(): void {
  draw();
  if (!mainTicks) self.requestAnimationFrame(loop);
}

self.onmessage = (e: MessageEvent<ToWorker>) => {
  const m = e.data;
  switch (m.type) {
    case "init":
      canvas = m.canvas;
      ctx = canvas.getContext("2d", { alpha: false, desynchronized: true, ...(m.cpuCanvas ? { willReadFrequently: true } : {}) }) as OffscreenCanvasRenderingContext2D | null;
      if (!ctx) {
        post({ type: "error", message: "no 2D context on the offscreen canvas" });
        return;
      }
      resize(m.width, m.height, m.dpr);
      mainTicks = m.mainTicks || typeof self.requestAnimationFrame !== "function";
      if (mainTicks) post({ type: "need-ticks" });
      else self.requestAnimationFrame(loop);
      setInterval(report, 500);
      break;
    case "resize":
      resize(m.width, m.height, m.dpr);
      break;
    case "retry":
      for (const st of streams.values()) if (st.id === m.id) st.retryNow();
      break;
    case "plan":
      settings = m.settings;
      applyPlan(m.plan);
      break;
    case "watch":
      watches = m.targets;
      for (const id of [...reported]) if (!watches.some((w) => w.id === id)) reported.delete(id);
      break;
    case "tick":
      if (mainTicks) draw();
      break;
    case "trace":
      if (m.on) {
        trace = [];
      } else {
        post({ type: "trace", req: m.req, entries: trace ?? [] });
        trace = null;
      }
      break;
      case "capture":
      captures.push({ req: m.req, points: m.points });
      break;
  }
};
