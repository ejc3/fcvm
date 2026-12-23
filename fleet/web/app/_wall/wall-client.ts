// Platform glue for the page: the coordinator socket, the clock pings, the
// frame worker, and the store. Every rule lives in core/; this file only moves
// events in and view models out.

import {
  afterLiveFailure,
  cameraTargets,
  FIRST_LIVE_TRY,
  lastLiveOpenDeadlineMs,
  LIVE_OPEN_DEADLINE_MS,
  type LiveTry,
  FAMILY_PROBE_ATTEMPTS,
  FAMILY_PROBE_MS,
  FAMILY_PROBE_RETRY_MS,
  FAMILY_V6_HEAD_START_MS,
  familyProbeTargets,
  frameSocketUrl,
  STREAM_HEIGHTS,
  initialState,
  intentsToResend,
  LinkBudget,
  WALL_LINK,
  makeIntent,
  needsVerify,
  nextPingDelay,
  NOTICE_MS,
  playbackMessage,
  reconnectDelayMs,
  reduce,
  seatMessage,
  shouldPing,
  takeSeatMessage,
  type ClientEvent,
  type ClientState,
  type DrawPlan,
  type Family,
  type FleetState,
  type IntentName,
  type LinkPolicy,
  type LinkReport,
  type HistoryEntry,
  type ShownFrame,
  type Tile,
  type UiState,
  type Box,
} from "../../core/index.ts";
import type { BenchStats, CaptureResult, DrawSettings, FromWorker, ToWorker, TraceEntry } from "./worker-msgs.ts";

const now = () => performance.timeOrigin + performance.now();
/** This tab's seat ticket, kept across a reload so a page that comes back keeps its seat. */
const SEAT_KEY = "fleet-wall.seat";

function savedSeat(): string | null {
  try {
    return window.sessionStorage.getItem(SEAT_KEY);
  } catch {
    return null;
  }
}

function saveSeat(seat: string | null): void {
  try {
    if (seat === null) window.sessionStorage.removeItem(SEAT_KEY);
    else window.sessionStorage.setItem(SEAT_KEY, seat);
  } catch {
    // Not kept: a reconnect is admitted afresh.
  }
}

/** How long the page waits for the browser's id before it connects without one. */
const BROWSER_ID_WAIT_MS = 1_000;

/**
 * A random id every tab of this browser reads. With it the coordinator moves the live video
 * between two tabs of one person, and never takes it from someone else behind the same address.
 * It is made where the database is, in the upgrade that IndexedDB runs once for all tabs: with
 * localStorage, two tabs opened together could each make their own. Null without storage:
 * nothing can be moved.
 */
function browserId(onLate?: (id: string) => void): Promise<string | null> {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (id: string | null) => {
      if (settled) {
        if (id !== null) onLate?.(id);
        return;
      }
      settled = true;
      clearTimeout(timer);
      resolve(id);
    };
    const timer = setTimeout(() => finish(null), BROWSER_ID_WAIT_MS);
    try {
      const open = window.indexedDB.open("fleet-wall", 1);
      open.onupgradeneeded = () => open.result.createObjectStore("browser").put(newId(), "id");
      open.onerror = () => finish(null);
      open.onsuccess = () => {
        const db = open.result;
        const get = db.transaction("browser").objectStore("browser").get("id");
        get.onsuccess = () => finish(typeof get.result === "string" ? get.result : null);
        get.onerror = () => finish(null);
        db.close();
      };
    } catch {
      finish(null);
    }
  });
}

/**
 * Whether this browser was asked (localStorage `fleet-wall.canvas` = `cpu`) to draw the frames
 * into a canvas kept in memory. The e2e WebKit project asks: Playwright's WebKit for Linux
 * aborts in Skia's GPU flush for a 2D OffscreenCanvas drawn in a worker (#1523), and a canvas
 * in memory does not take that path. Nothing else asks.
 */
function cpuCanvasAsked(): boolean {
  try {
    return window.localStorage.getItem("fleet-wall.canvas") === "cpu";
  } catch {
    return false;
  }
}

function newId(): string {
  return crypto.randomUUID();
}

/** A claim's token, made by the page so it can take the claim back after a reconnect. */
export function newClaimToken(): string {
  return crypto.randomUUID().replace(/-/g, "");
}

export class WallClient {
  private state: ClientState = initialState();
  private listeners = new Set<() => void>();
  private ws: WebSocket | null = null;
  private attempt = 0;
  /** Rounds over every URL without a socket open, since one last was. */
  private unopened = 0;
  /** A socket of this page has opened before: the next one is a reconnect, not a new viewer. */
  private opened = false;
  private stopped = false;
  /** Counts start(): only the latest one connects. */
  private starts = 0;
  /** This browser's id, the same in every tab (browserId); set before the first connect. */
  browser: string | null = null;
  /** Whether the current `/live` socket has received an `admission` message. */
  private socketAdmitted = false;
  /** Late browser id arrived on an open socket before its first admission; reconnect if unseated. */
  private reconnectForBrowserId = false;
  private pingTimer: ReturnType<typeof setTimeout> | null = null;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private noticeTimer: ReturnType<typeof setInterval> | null = null;
  private worker: Worker | null = null;
  private lastPlan = "";
  private lastWatch = "";
  private captureReq = 0;
  private captureWaiters = new Map<number, (r: CaptureResult) => void>();
  bench: BenchStats | null = null;
  /** Share of drawn tiles behind the common t, over the last ten seconds of direct mode. */
  lateShare: number | null = null;
  private lateSamples: number[] = [];
  /** The direct streams' budget from what this link carries (core/linkbudget.ts). */
  private readonly link: LinkBudget;
  linkBudgetBps: number;
  /** What the plan in force would cost with every stream at its best (DrawPlan.bestBps). */
  private bestBps: number | undefined = undefined;
  private traceWaiters = new Map<number, (e: TraceEntry[]) => void>();
  /** The canvas has painted the poster or a frame. */
  painted = false;
  private paintedListeners = new Set<() => void>();
  /**
   * Broadcast mode: the opened VM's own stream drawn (source id and base URL), the box the canvas
   * drew it in, and when the page heard so (performance.now()); null when none is.
   */
  zoomDrawn: { key: string; box: Box; at: number } | null = null;
  private zoomDrawnListeners = new Set<() => void>();
  /** The family probe's sockets while it runs; it settles once per page load. */
  private probe: WebSocket[] | null = null;
  /** Failed probes so far, and the timer for the next one. */
  private probeFailures = 0;
  private probeRetry: ReturnType<typeof setTimeout> | null = null;
  /** The /live URLs, fastest first (core/net.ts, LiveTry); the last is the page's own origin when it has two. */
  readonly urls: readonly string[];
  private live: LiveTry = FIRST_LIVE_TRY;
  private openDeadline: ReturnType<typeof setTimeout> | null = null;
  /** In broadcast mode, the frame the player presented last (set by the player, read each draw). */
  shown: ShownFrame | null = null;
  /** The snapshot the overlay drew for that frame, kept while the picture is frozen. */
  pinned: HistoryEntry | null = null;
  /** The tiles whose renderers the address-family probe tries: the wall's, or the phones' in phones mode. */
  private probeTiles: (st: FleetState) => readonly Tile[];

  /** The /live URL in use, or to be tried next. */
  get url(): string {
    return this.urls[this.live.index]!;
  }

  /**
   * `minecraft`: this page shows Minecraft mode, and asks for the servers' status rows with its visibility.
   * `starts`: this page is the Starts page, which says so with its visibility (see `setStartsShown`).
   * `link`: how its streams' budget follows the link. `waits`: this page has no broadcast, so the
   * coordinator seats it as soon as there is room. `lastOpenDeadlineMs`: how long the last URL
   * may take to open on a round (tests shorten it).
   */
  constructor(
    url: string,
    probeTiles: (st: FleetState) => readonly Tile[] = (st) => st.tiles,
    directUrl: string | null = null,
    { minecraft = false, starts = false, link = WALL_LINK, waits = false, lastOpenDeadlineMs = lastLiveOpenDeadlineMs }: { minecraft?: boolean; starts?: boolean; link?: LinkPolicy; waits?: boolean; lastOpenDeadlineMs?: (round: number) => number } = {},
  ) {
    this.link = new LinkBudget(link);
    this.linkBudgetBps = this.link.budgetBps;
    this.urls = directUrl === null ? [url] : [directUrl, url];
    this.probeTiles = probeTiles;
    this.minecraft = minecraft;
    this.startsShown = starts ? true : null;
    this.waits = waits;
    this.lastOpenDeadlineMs = lastOpenDeadlineMs;
  }

  private readonly minecraft: boolean;
  private readonly waits: boolean;
  private readonly lastOpenDeadlineMs: (round: number) => number;
  /** Null on every page but the Starts page; there, whether it still shows Starts. */
  private startsShown: boolean | null;

  /**
   * The visibility message: a page that shows Minecraft mode says so, and only then (an older
   * coordinator ignores it). The Starts page says `starts: true` while it is visible and shows
   * Starts, and `starts: false` once it is hidden or has left the mode.
   */
  private visibilityText(): string {
    const base = { type: "visibility", visible: this.visible };
    if (this.startsShown !== null) return JSON.stringify({ ...base, starts: this.startsShown && this.visible });
    return JSON.stringify(this.minecraft ? { ...base, minecraft: true } : base);
  }

  /** The Starts page no longer shows Starts (it is leaving the mode): say so now, while the socket is open. */
  setStartsShown(shown: boolean): void {
    if (this.startsShown === null) return;
    this.startsShown = shown;
    if (this.ws && this.ws.readyState === WebSocket.OPEN) this.ws.send(this.visibilityText());
  }

  // ---- store ------------------------------------------------------------------

  getState = (): ClientState => this.state;

  subscribe = (fn: () => void): (() => void) => {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  };

  dispatch(e: ClientEvent): void {
    const before = this.state;
    const next = reduce(this.state, e);
    if (next === this.state) return;
    // Verified just now: send what the viewer pressed while it was being checked.
    if (!before.turnstile.verified && next.turnstile.verified && next.turnstile.queued.length > 0) {
      const queued = next.turnstile.queued;
      this.state = next;
      this.dispatch({ type: "queue-sent" });
      for (const q of queued) this.send(q.name, q.args);
      return;
    }
    const hadWatches = cameraTargets(this.state);
    this.state = next;
    const watches = cameraTargets(next);
    if (watches.length !== hadWatches.length || watches.some((w, i) => w.tEff !== hadWatches[i]?.tEff)) this.postWatch();
    for (const l of this.listeners) l();
    if (next.admission !== before.admission && next.admission !== null) {
      saveSeat(next.admission.seat);
      this.socketAdmitted = true;
      if (this.reconnectForBrowserId && this.ws && this.ws.readyState === WebSocket.OPEN) {
        this.reconnectForBrowserId = false;
        if (next.admission.seat === null && !next.admission.movable) {
          this.reconnectNow();
        }
      }
    }
    // A late viewer opens no direct stream, so it has no family to find.
    if (next.net.family === null && this.probe === null && next.accepted && next.admission?.locked !== true) this.probeFamily(next);
    // A claim came for a request the viewer dismissed: give the GPU back.
    const release = next.own.release;
    if (release !== null && before.own.release !== release) {
      this.send("release_gpu", { claim: release });
      this.dispatch({ type: "own-released", claim: release });
    }
    // A new connection while the page held a claim: present its token (held until the
    // Turnstile check passes when the coordinator asks for one).
    const resume = next.own.resume;
    if (resume !== null && before.own.resume !== resume) this.act("resume_claim", { token: resume });
  }

  // ---- coordinator socket -----------------------------------------------------

  start(): void {
    this.stopped = false;
    const start = ++this.starts;
    void browserId((id) => {
      if (this.stopped || start !== this.starts || this.browser !== null) return;
      this.browser = id;
      // The coordinator reads `browser` only on a connection's first `seat` message. Wait for
      // this socket's admission before deciding so we never drop an in-flight seat before its
      // ticket is saved; once admission confirms no seat, reconnect at once so the coordinator
      // can offer "Watch here instead".
      if (this.ws && this.ws.readyState === WebSocket.OPEN) {
        if (this.socketAdmitted) {
          if (this.state.admission?.seat === null && !this.state.admission.movable) {
            this.reconnectNow();
          }
        } else {
          this.reconnectForBrowserId = true;
        }
      }
    }).then((id) => {
      if (this.stopped || start !== this.starts) return;
      if (id !== null) this.browser = id;
      this.connect();
    });
    this.noticeTimer = setInterval(() => this.dispatch({ type: "notice-expired", before: now() - NOTICE_MS }), 1000);
  }

  /**
   * Once per page load, happy-eyeballs style: open the IPv6 frame sockets of up to three
   * tiles at once, and their IPv4 ones FAMILY_V6_HEAD_START_MS later (at once when every
   * IPv6 socket has failed). The first socket to open sets the family for every tile. One
   * tile can be down without its family being down, hence several. A probe in which nothing
   * opens within FAMILY_PROBE_MS, or everything fails, is tried again, and after
   * FAMILY_PROBE_ATTEMPTS of them the page settles on IPv4.
   */
  private probeFamily(s: ClientState): void {
    const { urls, v4Urls, v4Only, v6Only } = familyProbeTargets(this.probeTiles(s.accepted!));
    if (v4Only || v6Only) {
      this.probe = [];
      this.dispatch({ type: "family", family: v4Only ? "v4" : "v6", probeMs: null, via: "one-family" });
      return;
    }
    if (urls.length === 0) return; // no tile has an address yet: probe on a later snapshot
    const started = performance.now();
    const tried = { v6: 0, v4: 0 };
    const failed = { v6: 0, v4: 0 };
    let v4Started = false;
    let done = false;
    const sockets: WebSocket[] = [];
    this.probe = sockets;
    const finish = (family: Family | null) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      clearTimeout(headStart);
      for (const ws of sockets) {
        ws.onopen = ws.onerror = ws.onclose = null;
        try {
          ws.close();
        } catch {
          // Already closed.
        }
      }
      if (this.stopped) return;
      if (family !== null) {
        this.dispatch({ type: "family", family, probeMs: performance.now() - started, via: "race" });
        return;
      }
      if (++this.probeFailures < FAMILY_PROBE_ATTEMPTS) {
        // Not settled yet: probe again on the snapshot current then.
        this.probeRetry = setTimeout(() => {
          this.probeRetry = null;
          this.probe = null;
          if (!this.stopped && this.state.net.family === null && this.state.accepted) this.probeFamily(this.state);
        }, FAMILY_PROBE_RETRY_MS);
        return;
      }
      this.dispatch({ type: "family", family: "v4", probeMs: null, via: "no-answer" });
    };
    // After every failure: IPv4 starts once IPv6 has nothing left, and the probe fails once
    // neither has.
    const check = () => {
      if (done) return;
      if (!v4Started && failed.v6 === tried.v6) startV4();
      else if (v4Started && failed.v6 === tried.v6 && failed.v4 === tried.v4) finish(null);
    };
    const open = (family: Family, list: string[]) => {
      for (const url of list) {
        tried[family]++;
        let ws: WebSocket;
        try {
          ws = new WebSocket(frameSocketUrl(url, STREAM_HEIGHTS[0]!, "std"));
        } catch {
          failed[family]++;
          continue;
        }
        sockets.push(ws);
        let gone = false;
        ws.onopen = () => finish(family);
        ws.onerror = ws.onclose = () => {
          if (gone) return;
          gone = true;
          failed[family]++;
          check();
        };
      }
    };
    const startV4 = () => {
      if (v4Started || done) return;
      v4Started = true;
      clearTimeout(headStart);
      open("v4", v4Urls);
      check();
    };
    const timer = setTimeout(() => finish(null), FAMILY_PROBE_MS);
    const headStart = setTimeout(startV4, FAMILY_V6_HEAD_START_MS);
    open("v6", urls);
    check();
  }

  stop(): void {
    this.stopped = true;
    this.socketAdmitted = false;
    this.reconnectForBrowserId = false;
    if (this.probeRetry) clearTimeout(this.probeRetry);
    if (this.pingTimer) clearTimeout(this.pingTimer);
    if (this.reconnectTimer) clearTimeout(this.reconnectTimer);
    this.clearOpenDeadline();
    if (this.noticeTimer) clearInterval(this.noticeTimer);
    this.ws?.close();
    this.ws = null;
    this.worker?.terminate();
    this.worker = null;
  }

  /** Whether the tab is visible: hidden tabs do not count as viewers. */
  private visible = true;

  /** Ask for a fresh admission: the broadcast player is about to load and its token is used. */
  requestPlayback(): void {
    if (this.ws && this.ws.readyState === WebSocket.OPEN) this.ws.send(playbackMessage());
  }

  /** Show the live video in this tab: a free place, or the one another tab of this browser holds. */
  takeSeat(): void {
    if (this.ws && this.ws.readyState === WebSocket.OPEN) this.ws.send(takeSeatMessage());
  }

  /** Tell the coordinator whether this tab is visible (also sent on every connect). */
  setVisible(visible: boolean): void {
    this.visible = visible;
    if (this.ws && this.ws.readyState === WebSocket.OPEN) this.ws.send(this.visibilityText());
  }

  private connect(): void {
    if (this.stopped) return;
    this.socketAdmitted = false;
    this.reconnectForBrowserId = false;
    this.dispatch({ type: "socket", status: "connecting", at: now() });
    const ws = new WebSocket(this.url);
    this.ws = ws;
    let opened = false;
    let ended = false;
    // The socket's end, once: a close, or before it opened an error or the deadline. Not every
    // WebSocket implementation fires close after a refused handshake (Node's fires only error).
    const end = () => {
      if (ended || this.ws !== ws) return;
      ended = true;
      this.ws = null;
      this.clearOpenDeadline();
      if (this.pingTimer) clearTimeout(this.pingTimer);
      this.dispatch({ type: "socket", status: "closed", at: now() });
      if (this.stopped) return;
      if (!opened) {
        try {
          ws.close();
        } catch {
          // Already closed.
        }
        const { next, now: atOnce } = afterLiveFailure(this.live, this.urls.length);
        this.live = next;
        if (atOnce) {
          this.connect();
          return;
        }
        this.unopened++;
      }
      this.reconnectTimer = setTimeout(() => this.connect(), reconnectDelayMs(this.attempt++));
    };
    // A URL that is not the last gives way to the next one; the last is asked again after the
    // reconnect delay, with more time each round.
    const last = this.live.index === this.urls.length - 1;
    this.openDeadline = setTimeout(() => {
      this.openDeadline = null;
      if (!opened) end();
    }, last ? this.lastOpenDeadlineMs(this.unopened) : LIVE_OPEN_DEADLINE_MS);
    ws.onopen = () => {
      if (ended) return;
      opened = true;
      this.clearOpenDeadline();
      this.attempt = 0;
      this.unopened = 0;
      this.live = { index: this.live.index, failedInRow: 0 };
      this.dispatch({ type: "socket", status: "open", at: now() });
      ws.send(seatMessage(savedSeat(), this.opened, this.browser, this.waits));
      this.opened = true;
      ws.send(this.visibilityText());
      for (const intent of intentsToResend(this.state)) ws.send(JSON.stringify(intent));
      this.ping();
    };
    ws.onmessage = (e) => {
      if (typeof e.data === "string") this.dispatch({ type: "message", text: e.data, at: now() });
      if (this.state.resync) ws.close();
    };
    ws.onclose = end;
    ws.onerror = () => {
      if (!opened) end();
    };
  }

  private reconnectNow(): void {
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.clearOpenDeadline();
    if (this.pingTimer) {
      clearTimeout(this.pingTimer);
      this.pingTimer = null;
    }
    const prev = this.ws;
    this.ws = null;
    if (prev) {
      prev.onopen = prev.onmessage = prev.onclose = prev.onerror = null;
      try {
        prev.close();
      } catch {
        // Already closed.
      }
    }
    this.connect();
  }

  private clearOpenDeadline(): void {
    if (this.openDeadline) clearTimeout(this.openDeadline);
    this.openDeadline = null;
  }

  private ping(): void {
    const ws = this.ws;
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    const at = now();
    if (shouldPing(this.state.clock, at)) {
      this.dispatch({ type: "ping-sent", at });
      ws.send(JSON.stringify({ type: "ping", client_unix_ms: at }));
    }
    this.pingTimer = setTimeout(() => this.ping(), nextPingDelay(this.state.clock));
  }

  /** Send an intent; returns its id. A given id is for tests that resend one. */
  send(name: IntentName, args: Record<string, unknown> = {}, id: string = newId()): string {
    const intent = makeIntent(id, name, args);
    this.dispatch({ type: "intent-sent", intent, at: now() });
    if (this.ws && this.ws.readyState === WebSocket.OPEN) this.ws.send(JSON.stringify(intent));
    return id;
  }

  /**
   * A viewer's action: sent now, or held until the Turnstile check passes when
   * the coordinator asks for one. Returns false when it was held.
   */
  act(name: IntentName, args: Record<string, unknown> = {}): boolean {
    if (needsVerify(this.state)) {
      this.dispatch({ type: "queue", action: { name, args } });
      return false;
    }
    this.send(name, args);
    return true;
  }

  /** A Turnstile token for this connection. */
  verify(token: string): void {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) return;
    this.dispatch({ type: "verify-sent" });
    this.ws.send(JSON.stringify({ type: "verify", token }));
  }

  onZoomDrawn(fn: () => void): () => void {
    this.zoomDrawnListeners.add(fn);
    return () => this.zoomDrawnListeners.delete(fn);
  }

  onPainted(fn: () => void): () => void {
    if (this.painted) fn();
    this.paintedListeners.add(fn);
    return () => this.paintedListeners.delete(fn);
  }

  /** Send an intent message again, as a retry after a dropped socket would. */
  resend(id: string): void {
    const p = this.state.pending.find((x) => x.intent.id === id);
    const intent = p?.intent ?? null;
    if (intent && this.ws && this.ws.readyState === WebSocket.OPEN) this.ws.send(JSON.stringify(intent));
  }

  ui(patch: Partial<UiState>): void {
    this.dispatch({ type: "ui", patch });
  }

  // ---- frame worker -----------------------------------------------------------

  /** The frame worker draws into a canvas in memory (cpuCanvasAsked), not on the GPU. */
  cpuCanvas = false;

  attachCanvas(canvas: HTMLCanvasElement, width: number, height: number, dpr: number): void {
    if (this.worker) return;
    const worker = new Worker(new URL("./frames.worker.ts", import.meta.url), { type: "module" });
    this.worker = worker;
    worker.onmessage = (e: MessageEvent<FromWorker>) => {
      const m = e.data;
      if (m.type === "stats") {
        this.bench = m.bench;
        if (this.state.ui.shownMode === "direct" && m.bench.tilesDrawn > 0) {
          this.lateSamples.push(m.bench.tilesBehind / m.bench.tilesDrawn);
          if (this.lateSamples.length > 20) this.lateSamples.shift();
          if (this.lateSamples.length >= 10) this.lateShare = this.lateSamples.reduce((a, b) => a + b, 0) / this.lateSamples.length;
        }
        const tiles: LinkReport["tiles"] = {};
        for (const [id, t] of Object.entries(m.stats.tiles)) if (t.connected && t.lag) tiles[id] = { arriveMs: t.lag.arrive, fps: t.fps, restarts: t.restarts };
        this.linkBudgetBps = this.link.observe({
          at: m.stats.at,
          direct: this.state.ui.shownMode === "direct",
          tiles,
          behindShare: m.bench.tilesDrawn > 0 ? m.bench.tilesBehind / m.bench.tilesDrawn : null,
          bestBps: this.bestBps,
        });
        this.dispatch({ type: "frame-stats", stats: m.stats });
      } else if (m.type === "camera-drawn") {
        this.dispatch({ type: "camera-drawn", id: m.id, drawnAt: m.drawnAt });
      } else if (m.type === "need-ticks") {
        const tick = () => {
          if (this.worker !== worker) return;
          worker.postMessage({ type: "tick" } satisfies ToWorker);
          requestAnimationFrame(tick);
        };
        requestAnimationFrame(tick);
      } else if (m.type === "gen-shown") {
        this.dispatch({ type: "gen-shown", gen: m.gen });
      } else if (m.type === "zoom-drawn") {
        this.zoomDrawn = m.drawn === null ? null : { ...m.drawn, at: this.zoomDrawn?.key === m.drawn.key ? this.zoomDrawn.at : performance.now() };
        for (const fn of this.zoomDrawnListeners) fn();
      } else if (m.type === "painted") {
        this.painted = true;
        for (const fn of this.paintedListeners) fn();
      } else if (m.type === "mode-shown") {
        this.dispatch({ type: "ui", patch: { shownMode: m.mode } });
      } else if (m.type === "trace") {
        this.traceWaiters.get(m.req)?.(m.entries);
        this.traceWaiters.delete(m.req);
      } else if (m.type === "capture") {
        this.captureWaiters.get(m.result.req)?.(m.result);
        this.captureWaiters.delete(m.result.req);
      }
    };
    const offscreen = canvas.transferControlToOffscreen();
    this.cpuCanvas = cpuCanvasAsked();
    const msg: ToWorker = { type: "init", canvas: offscreen, width, height, dpr, mainTicks: false, cpuCanvas: this.cpuCanvas };
    worker.postMessage(msg, [offscreen]);
    this.lastPlan = "";
    this.postWatch();
  }

  resize(width: number, height: number, dpr: number): void {
    this.worker?.postMessage({ type: "resize", width, height, dpr } satisfies ToWorker);
  }

  /** Open the frame stream of draw source `id` now rather than after its backoff. */
  retryStream(id: string): void {
    this.worker?.postMessage({ type: "retry", id } satisfies ToWorker);
  }

  plan(plan: DrawPlan, settings: DrawSettings): void {
    if (!this.worker) return;
    this.bestBps = plan.bestBps;
    const key = JSON.stringify([plan, settings]);
    if (key === this.lastPlan) return;
    this.lastPlan = key;
    this.worker.postMessage({ type: "plan", plan, settings } satisfies ToWorker);
  }

  private postWatch(): void {
    if (!this.worker) return;
    const targets = cameraTargets(this.state);
    const key = JSON.stringify(targets);
    if (key === this.lastWatch) return;
    this.lastWatch = key;
    this.worker.postMessage({ type: "watch", targets } satisfies ToWorker);
  }

  /** Start recording draws (tests). */
  traceStart(): void {
    this.worker?.postMessage({ type: "trace", req: 0, on: true } satisfies ToWorker);
  }

  /** Stop recording draws and get them: t, mode and regions drawn without a frame (tests). */
  traceStop(): Promise<TraceEntry[]> {
    const req = ++this.captureReq;
    return new Promise((resolve) => {
      this.traceWaiters.set(req, resolve);
      this.worker?.postMessage({ type: "trace", req, on: false } satisfies ToWorker);
    });
  }

  /** Read back canvas pixels from the next draw (tests). Points are CSS pixels. */
  capture(points: { x: number; y: number }[]): Promise<CaptureResult> {
    const req = ++this.captureReq;
    return new Promise((resolve) => {
      this.captureWaiters.set(req, resolve);
      this.worker?.postMessage({ type: "capture", req, points } satisfies ToWorker);
    });
  }
}

/** Whether this browser can play the wall: WebCodecs H.264 and an offscreen canvas. */
export async function canDecodeH264(): Promise<boolean> {
  if (typeof VideoDecoder === "undefined" || typeof HTMLCanvasElement === "undefined") return false;
  if (!("transferControlToOffscreen" in HTMLCanvasElement.prototype)) return false;
  try {
    const s = await VideoDecoder.isConfigSupported({ codec: "avc1.42E01E", codedWidth: 640, codedHeight: 360 });
    return s.supported === true;
  } catch {
    return false;
  }
}
