// Binary WebSocket client + RTT-filtered clock synchronizer for `?mode=starts` (`/starts/v1`).
// Keeps React out of the 20 Hz / 1,000 starts/s data path: binary frames update the mutable
// StartsEngineState directly, while HUD snapshots notify React at ~10 Hz (or on user click).

import {
  BEAT_SCENES_UNSAID,
  advancePlayout,
  afterLiveFailure,
  buildHudSnapshot,
  chosenBoard,
  createStartsState,
  decodeStreamFrame,
  FIRST_LIVE_TRY,
  ingestStreamFrame,
  LIVE_OPEN_DEADLINE_MS,
  markStartsReconnect,
  pinSpecificReceipt,
  pinTileSelection,
  rebaseStartsClock,
  type InspectedVmReceipt,
  type LiveTry,
  STREAM_FLAG_RAM_DISK,
  STREAM_FLAG_RESET,
  type StartsEngineState,
  type StreamFrame,
  type StartsHudSnapshot,
  type StartsSubMode,
  UNSTATED_SCENE_COUNT,
} from "../../core/index.ts";

/** Derive the `/starts/v1` WebSocket URL from either a `/starts/v1` or `/live` URL pathname. */
export function startsSocketUrl(coordUrl: string): string {
  try {
    const u = new URL(coordUrl);
    if (/\/starts\/v1$/i.test(u.pathname) || /\/live$/i.test(u.pathname)) {
      u.pathname = u.pathname.replace(/\/(?:starts\/v1|live)$/i, "/starts/v1");
    }
    u.search = "";
    u.hash = "";
    return u.toString();
  } catch {
    const pathOnly = coordUrl.split(/[?#]/, 1)[0] ?? coordUrl;
    return pathOnly.replace(/\/(?:starts\/v1|live)$/i, "/starts/v1");
  }
}

/** Derive the `/starts/audit` HTTP URL from either a `/starts/v1` or `/live` URL pathname. */
export function startsAuditUrl(coordUrl: string): string {
  return startsSocketUrl(coordUrl)
    .replace(/^wss:/i, "https:")
    .replace(/^ws:/i, "http:")
    .replace(/\/starts\/v1$/i, "/starts/audit");
}

/** One host that serves the board, and the stream URLs it answers on, in the order to try them. */
export interface StartsHostUrls {
  host: string;
  urls: readonly string[];
}

/** One URL to try, and the host it belongs to. */
interface Entry {
  host: string;
  coordUrl: string;
}

/** The estimate of the host's clock behind one socket. */
interface Clock {
  /** Estimated `coordMs - performance.now()` offset from minimum-RTT sync probes. */
  offsetMs: number | null;
  bestRttMs: number;
}

interface Conn {
  ws: WebSocket;
  entry: Entry;
  url: string;
  clock: Clock;
  /** How many scenes this socket's host has said it draws. */
  scenes: number;
  /** Whether it has answered a sync, so `scenes` is its own word. */
  answered: boolean;
  /** A scene the viewer had, to ask this host for once it says it draws it. */
  askScene: number | null;
  /** The latest keyframe the hold kept off the board while `askScene` waited, to take after all. */
  heldKeyframe: Extract<StreamFrame, { kind: "keyframe" }> | null;
  opened: boolean;
  ended: boolean;
  openTimer: ReturnType<typeof setTimeout> | null;
  keyTimer: ReturnType<typeof setTimeout> | null;
  syncTimer: ReturnType<typeof setInterval> | null;
  syncId: number;
  /** Opened on another host than the page's last: it serves once its first keyframe is adopted. */
  pendingAdopt?: boolean;
  /** Opened on the page's host: its first keyframe says whether the host reset the board for this socket. */
  pendingReturn?: boolean;
  /** The scenes its host holds for the beat, from its `sync_reply`. */
  beatScenes?: readonly number[];
  /** Takes the socket's `audit` answers, by second, while one is asked for. */
  auditAsked: Map<number, (grant: string | null) => void>;
}

/** A try at the hosts the list puts ahead of the one serving, one URL after another. */
interface Attempt {
  queue: readonly Entry[];
  next: number;
  conn: Conn | null;
}

/** How long a new socket has, once open, to send its first keyframe before the try is given up. */
export const STARTS_KEYFRAME_DEADLINE_MS = 5000;
/** How long after a failed try at a host ahead of the serving one the next try waits. */
export const STARTS_SWITCH_RETRY_MS = 5000;
/** How long a new host has to answer the mode and scene the page asked it for. */
export const STARTS_ADOPT_DEADLINE_MS = 5000;

/** How long a host has to answer for a second's receipts, its socket's opening included. */
export const STARTS_AUDIT_DEADLINE_MS = 10_000;

export interface StartsTimings {
  keyframeDeadlineMs: number;
  switchRetryMs: number;
  adoptDeadlineMs: number;
}

/** How long a press shows as chosen without the host's answer; past it the buttons say what the board shows. */
const ASKED_DEADLINE_MS = 8_000;

/**
 * The page's one Starts stream. It keeps one state for the page's life and one socket serving it.
 * When the ordered list of hosts puts another host first, it opens that host's socket beside the
 * serving one and moves over at the new socket's first keyframe, so the board is never cleared
 * and the session count never falls. A try that fails leaves the serving socket in place; each
 * host is tried in list order, each of its URLs in the order given, before the next host.
 */
export class StartsClient {
  readonly state: StartsEngineState = createStartsState();
  private order: Entry[];
  private hostsKey: string;
  private admitToken: string | null;
  private tryState: LiveTry = FIRST_LIVE_TRY;
  private readonly openDeadlineMs: number;
  private readonly timings: StartsTimings;
  url: string;
  auditBaseCoordUrl: string;

  /** The socket the board comes from, once it has opened. */
  private serving: Conn | null = null;
  /** The socket being opened to take the place of a lost one (nothing is serving yet). */
  private connecting: Conn | null = null;
  /** The try at a host ahead of the serving one, and the wait before the next. */
  private attempt: Attempt | null = null;
  private switchRetryTimer: ReturnType<typeof setTimeout> | null = null;
  private switchRounds = 0;
  private askedTimer: ReturnType<typeof setTimeout> | null = null;
  /** What of `asked` the viewer pressed: the rest is the board's as it was then. */
  private pressed: { mode?: StartsSubMode; sceneId?: number } = {};
  /** What this viewer last pressed: a board can also show what others chose, and what the page put
   *  back on a host by itself is not a press, so only `choose` and the public senders write this. */
  private own: { mode?: StartsSubMode; sceneId?: number; ram?: boolean } = {};
  private adoptTimer: ReturnType<typeof setTimeout> | null = null;
  private stopped = true;
  /** The seat is lost (another tab holds it): nothing connects, whatever the list names. */
  private locked = false;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private beatWish = false;
  /** The serving socket's clock estimate. */
  private clock: Clock = { offsetMs: null, bestRttMs: Number.POSITIVE_INFINITY };
  /** The host the last serving socket was on, to tell a reconnect from a move. */
  private lastHost: string | null = null;
  private boardHost: string | null = null;

  rttMs: number | null = null;
  connected = false;
  /** How many times the list of hosts changed, and how many tries at a host ahead of the serving one failed. */
  hostListChanges = 0;
  switchFailures = 0;
  framesReceived = 0;
  private hasConnectedOnce = false;

  private hudListeners = new Set<() => void>();
  private hudCache: StartsHudSnapshot;

  /** `coordUrl` and `directUrl` are two URLs of one host, `directUrl` tried first; `setHosts` replaces them. */
  constructor(
    coordUrl: string | null,
    directUrl: string | null,
    openDeadlineMs = LIVE_OPEN_DEADLINE_MS,
    admitToken: string | null = null,
    timings: Partial<StartsTimings> = {},
  ) {
    this.admitToken = admitToken;
    const first: StartsHostUrls[] = [];
    if (coordUrl !== null || directUrl !== null) {
      const a = directUrl ?? coordUrl!;
      const b = coordUrl && coordUrl !== a ? coordUrl : null;
      first.push({ host: "", urls: b ? [a, b] : [a] });
    }
    this.order = flatten(first);
    this.hostsKey = JSON.stringify(first);
    this.auditBaseCoordUrl = this.order[0]?.coordUrl ?? "";
    this.url = this.order[0] ? startsSocketUrl(this.order[0].coordUrl) : "";
    this.openDeadlineMs = openDeadlineMs;
    this.timings = {
      keyframeDeadlineMs: timings.keyframeDeadlineMs ?? STARTS_KEYFRAME_DEADLINE_MS,
      switchRetryMs: timings.switchRetryMs ?? STARTS_SWITCH_RETRY_MS,
      adoptDeadlineMs: timings.adoptDeadlineMs ?? STARTS_ADOPT_DEADLINE_MS,
    };
    this.hudCache = buildHudSnapshot(this.state);
  }

  /** The hosts that said they give a second's receipts (`audit` in their `sync_reply`). */
  private auditHosts = new Set<string>();

  /** Whether a receipt's host gives receipts and is one the page still lists or serves from. */
  hasAuditOrigin(origin: string): boolean {
    return this.auditHosts.has(origin) && (this.serving?.entry.coordUrl === origin || this.order.some((e) => e.coordUrl === origin));
  }

  /** The fetches of receipts that run now, by host and second: asked for twice, one is one fetch. */
  private audits = new Map<string, Promise<string | null>>();

  /**
   * The receipts of one second from the host at `origin`, as NDJSON: empty when the host keeps
   * none of that second, null when it could not be fetched. The host gives a grant over a socket it admitted, for one fetch while that socket is
   * open (fleet/PROTOCOL.md, "Content of an admitted socket"): the serving socket when it is that
   * host's, else one opened for this.
   */
  fetchAudit(origin: string, sec: number): Promise<string | null> {
    const key = `${sec} ${origin}`;
    let running = this.audits.get(key);
    if (running === undefined) {
      running = this.getAudit(origin, sec).finally(() => this.audits.delete(key));
      this.audits.set(key, running);
    }
    return running;
  }

  private async getAudit(origin: string, sec: number): Promise<string | null> {
    const until = AbortSignal.timeout(STARTS_AUDIT_DEADLINE_MS);
    const serving = this.serving;
    const own = serving !== null && serving.opened && serving.entry.coordUrl === origin ? null : this.newConn({ host: "", coordUrl: origin }, false, () => {});
    const conn = own ?? serving!;
    // Takes this fetch's listeners off the socket, which may be the serving one.
    const done = new AbortController();
    const { signal } = done;
    try {
      const grant = await new Promise<string | null>((resolve) => {
        const ask = () => this.sendOn(conn, { type: "audit", sec });
        until.addEventListener("abort", () => resolve(null), { signal });
        conn.ws.addEventListener("close", () => resolve(null), { signal });
        conn.auditAsked.set(sec, resolve);
        if (own === null) {
          ask();
          return;
        }
        own.ws.addEventListener("message", (ev) => {
          if (typeof ev.data === "string") this.onText(own, ev.data);
        });
        own.ws.addEventListener("error", () => resolve(null), { signal });
        own.ws.addEventListener("open", () => {
          if (this.admitToken !== null) this.sendOn(own, { admit: this.admitToken });
          ask();
        });
      });
      if (grant === null) return null;
      const r = await fetch(startsAuditUrl(origin), { headers: { authorization: `Bearer ${grant}` }, cache: "no-store", signal: until });
      return r.ok ? await r.text() : null;
    } catch {
      return null;
    } finally {
      done.abort();
      conn.auditAsked.delete(sec);
      if (own !== null) this.close(own);
    }
  }

  /** Update the direct admission token used on subsequent connections without closing the live socket. */
  setAdmitToken(token: string | null): void {
    this.admitToken = token;
  }

  /**
   * Whether this page may stream. Losing admission closes every socket and holds the page off the
   * hosts until it is back; a coordinator that lists no hosts (`setHosts([])`) does neither.
   */
  setAdmitted(admitted: boolean): void {
    if (admitted === !this.locked) return;
    this.locked = !admitted;
    if (!this.locked) {
      if (!this.stopped && this.serving === null && this.connecting === null && this.order.length > 0) {
        this.tryState = FIRST_LIVE_TRY;
        this.connect();
      }
      return;
    }
    this.releaseSockets();
    this.emitHud();
  }

  /**
   * The hosts that serve the board, in the order to try them. A list that puts the serving host
   * first changes nothing. Otherwise the hosts ahead of it are tried beside it, and the stream
   * moves to the first that sends a keyframe; the serving socket stays until then.
   */
  setHosts(hosts: readonly StartsHostUrls[]): void {
    const key = JSON.stringify(hosts);
    if (key === this.hostsKey) return;
    this.hostsKey = key;
    this.hostListChanges += 1;
    this.switchRounds = 0;
    this.order = flatten(hosts);
    this.emitHud();
    if (this.stopped || this.locked) return;
    if (this.serving !== null) {
      this.reconsider();
      return;
    }
    this.cancelAttempt();
    this.dropConnecting();
    if (this.reconnectTimer !== null) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.tryState = FIRST_LIVE_TRY;
    this.connect();
  }

  start(): void {
    this.stopped = false;
    if (this.serving === null && this.connecting === null) this.connect();
  }

  stop(): void {
    this.stopped = true;
    if (this.askedTimer !== null) clearTimeout(this.askedTimer);
    this.askedTimer = null;
    this.releaseSockets();
  }

  /** Stop holding the board for an answer: the socket that was asked is gone. */
  private dropHold(): void {
    if (this.adoptTimer !== null) clearTimeout(this.adoptTimer);
    this.adoptTimer = null;
    this.state.holdIdentity = null;
  }

  /** Close every socket and timer; the board and the counts stay. */
  private releaseSockets(): void {
    if (this.reconnectTimer !== null) clearTimeout(this.reconnectTimer);
    this.reconnectTimer = null;
    this.cancelAttempt();
    this.dropConnecting();
    this.dropHold();
    if (this.serving) {
      this.close(this.serving);
      this.serving = null;
    }
    this.connected = false;
    this.state.connected = false;
  }

  /** The name of the host the board comes from: on a move, the old one until the new one's board is drawn. */
  servingHost = (): string | null => this.boardHost;

  subscribeHud = (cb: () => void): (() => void) => {
    this.hudListeners.add(cb);
    return () => this.hudListeners.delete(cb);
  };

  getHud = (): StartsHudSnapshot => this.hudCache;

  emitHud(): void {
    // A socket yet to send a keyframe, or whose board is held for its answer, has drawn nothing.
    if (this.serving && !this.serving.pendingAdopt && this.state.holdIdentity === null) this.boardHost = this.serving.entry.host;
    this.hudCache = buildHudSnapshot(this.state);
    for (const cb of this.hudListeners) cb();
  }

  /** Current coordinator monotonic clock in ms using RTT-filtered sync offset. */
  playoutCoordNowMs(): number {
    if (this.clock.offsetMs !== null) {
      return performance.now() + this.clock.offsetMs;
    }
    return this.state.latestCoordMs + this.state.playoutDelayMs;
  }

  /** Advance exact-timestamp playout buffer for the current animation frame. */
  stepFrame(): number {
    return advancePlayout(this.state, this.playoutCoordNowMs());
  }

  selectTile(tile: number | null): void {
    pinTileSelection(this.state, tile);
    this.emitHud();
  }

  selectReceipt(receipt: InspectedVmReceipt): void {
    pinSpecificReceipt(this.state, receipt);
    this.emitHud();
  }

  sendMode(mode: StartsSubMode): void {
    this.own.mode = mode;
    this.sendJson({ type: "mode", mode });
  }

  sendScene(sceneId: number): void {
    this.own.sceneId = sceneId;
    this.sendJson({ type: "scene", scene_id: sceneId });
  }

  /** The page's link names a scene: it counts as this viewer's press, sent when a host's first keyframe is in. */
  openOn(sceneId: number): void {
    const pick = { mode: "show" as const, sceneId };
    Object.assign(this.own, pick);
    this.pressed = pick;
    this.state.asked = pick;
    this.emitHud();
  }

  /** What was pressed shows on its button until the host answers, or this long. */
  private awaitAnswer(): void {
    if (this.askedTimer !== null) clearTimeout(this.askedTimer);
    this.askedTimer = setTimeout(() => {
      this.askedTimer = null;
      this.state.asked = null;
      this.emitHud();
    }, ASKED_DEADLINE_MS);
  }

  /** This viewer pressed a mode or a scene: its button shows it now, the board when the host answers. */
  choose(pick: { mode?: StartsSubMode; sceneId?: number }): void {
    Object.assign(this.own, pick);
    const now = chosenBoard(this.state);
    const mode = pick.mode ?? now.mode;
    const sceneId = pick.sceneId ?? now.sceneId;
    if (mode === now.mode && sceneId === now.sceneId) return;
    this.awaitAnswer();
    this.pressed = { ...(this.state.asked === null ? {} : this.pressed), ...pick };
    this.state.asked = { mode, sceneId };
    // A board held for the host's answer waits for this one now.
    if (this.state.holdIdentity !== null) this.state.holdIdentity = { mode, sceneId };
    if (mode !== now.mode) this.sendMode(mode);
    if (sceneId !== now.sceneId) this.sendScene(sceneId);
    this.emitHud();
  }

  sendRamDisk(enabled: boolean): void {
    this.own.ram = enabled;
    this.sendJson({ type: "ram_disk", enabled });
  }

  /** This viewer's own wish for the beat. The host holds it for as long as any socket wants it,
   *  and forgets a socket's wish with the socket. */
  sendAudioSync(enabled: boolean): void {
    this.beatWish = enabled;
    this.sendJson({ type: "audio_sync", enabled });
  }

  sendInjectColor(r: number, g: number, b: number, tile?: number, glyph = 32): void {
    this.sendJson({ type: "inject_color", r, g, b, glyph, ...(tile !== undefined ? { tile } : {}) });
  }

  private sendJson(obj: Record<string, unknown>): void {
    this.sendOn(this.serving, obj);
  }

  private sendOn(conn: Conn | null, obj: Record<string, unknown>): void {
    if (conn && conn.ws.readyState === WebSocket.OPEN) {
      conn.ws.send(JSON.stringify(obj));
    }
  }

  private sendSync(conn: Conn): void {
    this.sendOn(conn, { type: "sync", id: conn.syncId++, t_client_ms: performance.now() });
  }

  // ---- sockets ---------------------------------------------------------------

  private newConn(entry: Entry, withDeadline: boolean, onEnd: (conn: Conn) => void): Conn {
    const url = startsSocketUrl(entry.coordUrl);
    const ws = new WebSocket(url);
    ws.binaryType = "arraybuffer";
    const conn: Conn = {
      ws,
      entry,
      url,
      clock: { offsetMs: null, bestRttMs: Number.POSITIVE_INFINITY },
      scenes: UNSTATED_SCENE_COUNT,
      answered: false,
      askScene: null,
      heldKeyframe: null,
      opened: false,
      ended: false,
      openTimer: null,
      keyTimer: null,
      syncTimer: null,
      syncId: 1,
      auditAsked: new Map(),
    };
    if (withDeadline) {
      conn.openTimer = setTimeout(() => {
        if (conn.opened || conn.ended) return;
        try {
          ws.close();
        } catch {
          // ignore
        }
        onEnd(conn);
      }, this.openDeadlineMs);
    }
    ws.addEventListener("close", () => onEnd(conn));
    // The close handler ends a socket that opened; one that never opened may not fire it.
    ws.addEventListener("error", () => {
      if (!conn.opened) onEnd(conn);
    });
    return conn;
  }

  /** Stop a socket's timers and close it; its handlers see `ended` and do nothing. */
  private close(conn: Conn): void {
    conn.ended = true;
    if (conn.openTimer !== null) clearTimeout(conn.openTimer);
    if (conn.keyTimer !== null) clearTimeout(conn.keyTimer);
    if (conn.syncTimer !== null) clearInterval(conn.syncTimer);
    conn.openTimer = null;
    conn.keyTimer = null;
    conn.syncTimer = null;
    try {
      conn.ws.close();
    } catch {
      // ignore
    }
  }

  private dropConnecting(): void {
    if (this.connecting) {
      this.close(this.connecting);
      this.connecting = null;
    }
  }

  private cancelAttempt(): void {
    if (this.attempt?.conn) this.close(this.attempt.conn);
    this.attempt = null;
    if (this.switchRetryTimer !== null) clearTimeout(this.switchRetryTimer);
    this.switchRetryTimer = null;
  }

  private beginSync(conn: Conn): void {
    this.sendSync(conn);
    conn.syncTimer = setInterval(() => this.sendSync(conn), 2000);
  }

  private takeBeatScenes(scenes: readonly number[]): void {
    if (scenes.join() === this.state.beatScenes.join()) return;
    this.state.beatScenes = scenes;
    this.emitHud();
  }

  private onSyncReply(conn: Conn, clock: Clock, msg: Record<string, unknown>): void {
    const tSend = Number(msg["t_client_ms"]);
    const tCoord = Number(msg["t_coord_ms"]);
    const tRecv = performance.now();
    const rtt = Math.max(0, tRecv - tSend);
    const offset = tCoord - (tSend + rtt * 0.5);
    if (conn === this.serving) this.rttMs = rtt;
    if (clock.offsetMs === null || rtt <= clock.bestRttMs * 1.15) {
      clock.bestRttMs = Math.min(clock.bestRttMs, rtt);
      clock.offsetMs = clock.offsetMs === null ? offset : clock.offsetMs * 0.7 + offset * 0.3;
    }
  }

  private onText(conn: Conn, data: string): void {
    try {
      const msg = JSON.parse(data) as Record<string, unknown>;
      if (msg["type"] === "sync_reply") {
        if (msg["audit"] === true) this.auditHosts.add(conn.entry.coordUrl);
        conn.answered = true;
        if (typeof msg["scenes"] === "number") conn.scenes = msg["scenes"];
        conn.beatScenes = Array.isArray(msg["beat_scenes"]) ? msg["beat_scenes"].map(Number) : BEAT_SCENES_UNSAID;
        if (conn === this.serving) {
          this.takeBeatScenes(conn.beatScenes);
          this.offerScenes(conn);
        }
        this.onSyncReply(conn, conn === this.serving ? this.clock : conn.clock, msg);
      } else if (msg["type"] === "audit") {
        conn.auditAsked.get(Number(msg["sec"]))?.(typeof msg["grant"] === "string" ? msg["grant"] : null);
      }
    } catch {
      // ignore malformed text frame
    }
  }

  /** Offer the serving host's scenes, and ask it for the one held back until it said. */
  private offerScenes(conn: Conn): void {
    const wanted = conn.askScene;
    const kept = conn.heldKeyframe;
    conn.askScene = null;
    conn.heldKeyframe = null;
    if (wanted !== null) {
      if (wanted < conn.scenes) this.sendJson({ type: "scene", scene_id: wanted });
      else if (kept !== null) this.takeHostsScene(kept);
    }
    if (this.state.sceneCount === conn.scenes) return;
    this.state.sceneCount = conn.scenes;
    this.emitHud();
  }

  /**
   * The host has said it does not draw the viewer's scene: the page takes the host's. A host sends
   * a keyframe at subscribe, before it answers anything, and may send no other, so `kept` is drawn
   * now, unless the viewer's mode is still on its way, which the hold then waits for.
   */
  private takeHostsScene(kept: Extract<StreamFrame, { kind: "keyframe" }>): void {
    const held = this.state.holdIdentity;
    if (held !== null && kept.mode !== held.mode) {
      this.state.holdIdentity = { mode: held.mode, sceneId: kept.sceneId };
      return;
    }
    this.state.holdIdentity = null;
    ingestStreamFrame(this.state, kept);
    this.emitHud();
  }

  // ---- the socket that serves, opened when none does ---------------------------

  private connect(): void {
    if (this.stopped || this.locked || this.order.length === 0 || this.connecting !== null) return;
    const entry = this.order[this.tryState.index] ?? this.order[0]!;
    this.auditBaseCoordUrl = entry.coordUrl;
    this.url = startsSocketUrl(entry.coordUrl);
    const conn = this.newConn(entry, this.order.length > 1, (c) => this.onServeEnd(c));
    this.connecting = conn;
    const ws = conn.ws;

    ws.addEventListener("open", () => {
      if (conn.ended || this.connecting !== conn) return;
      if (conn.openTimer !== null) clearTimeout(conn.openTimer);
      conn.openTimer = null;
      conn.opened = true;
      this.connecting = null;
      this.serving = conn;
      this.cancelAttempt();
      this.connected = true;
      this.state.connected = true;
      this.state.sceneCount = conn.scenes;
      const moved = this.lastHost !== null && this.lastHost !== entry.host;
      if (this.hasConnectedOnce) markStartsReconnect(this.state);
      this.hasConnectedOnce = true;
      if (moved) {
        // A host change goes the one way every host change goes: `moveTo`, at this socket's
        // first keyframe, which rebases the clock and gives the new host the viewer's choices.
        conn.pendingAdopt = true;
        conn.keyTimer = setTimeout(() => {
          conn.keyTimer = null;
          try {
            conn.ws.close();
          } catch {
            // ignore
          }
          this.onServeEnd(conn);
        }, this.timings.keyframeDeadlineMs);
      } else {
        this.lastHost = entry.host;
        this.state.auditOrigin = entry.coordUrl;
        conn.pendingReturn = true;
      }
      this.tryState = { index: this.tryState.index, failedInRow: 0 };
      this.clock = moved ? conn.clock : { offsetMs: this.clock.offsetMs, bestRttMs: Number.POSITIVE_INFINITY };
      conn.clock = this.clock;
      if (this.admitToken !== null) {
        this.sendJson({ admit: this.admitToken });
      }
      this.beginSync(conn);
      this.emitHud();
      this.reconsider(false);
    });

    ws.addEventListener("message", (ev) => {
      if (conn.ended) return;
      if (ev.data instanceof ArrayBuffer) {
        const frame = decodeStreamFrame(new Uint8Array(ev.data));
        if (!frame) return;
        if (conn.pendingAdopt) {
          // Nothing of the new host reaches the page before its first keyframe.
          if (frame.kind === "keyframe") {
            conn.pendingAdopt = false;
            this.moveTo(conn, frame);
          }
          return;
        }
        if (conn.pendingReturn && frame.kind === "keyframe") {
          conn.pendingReturn = false;
          this.dropHold();
          this.askForBeat();
          // Only the host knows that nobody else was watching and it put the board back. Any
          // other board is one somebody chose, the default included, and the page takes it.
          if ((frame.flags & STREAM_FLAG_RESET) !== 0 && this.choices().shown) this.carryChoices(conn, this.choices(), frame);
          else this.askAgain(frame);
        }
        if (conn.askScene !== null && frame.kind === "keyframe") conn.heldKeyframe = frame;
        this.framesReceived += 1;
        ingestStreamFrame(this.state, frame);
        if (frame.kind === "summary" || frame.kind === "keyframe" || frame.kind === "gap") {
          this.emitHud();
        }
        return;
      }
      if (typeof ev.data === "string") this.onText(conn, ev.data);
    });
  }

  private onServeEnd(conn: Conn): void {
    if (conn.ended) return;
    const wasServing = this.serving === conn;
    let advance = true;
    let wait = false;
    if (!wasServing && this.connecting !== conn) return;
    this.close(conn);
    if (wasServing) {
      this.serving = null;
      this.cancelAttempt();
      // The list is tried again from the top; only a socket that never delivered a board moves on.
      const at = this.order.findIndex((e) => e.coordUrl === conn.entry.coordUrl);
      advance = conn.pendingAdopt === true;
      this.tryState = advance && at >= 0 ? { index: at, failedInRow: 0 } : FIRST_LIVE_TRY;
      if (!advance && this.order[0]?.coordUrl === conn.entry.coordUrl) wait = true;
    } else {
      this.connecting = null;
    }
    this.connected = false;
    this.state.connected = false;
    this.emitHud();
    if (this.stopped || this.locked) return;
    if (this.order.length === 0) return;
    let now = !wait;
    if (advance) {
      const step = afterLiveFailure(this.tryState, this.order.length);
      this.tryState = step.next;
      now = step.now;
    }
    if (now) {
      this.connect();
    } else {
      this.reconnectTimer = setTimeout(() => {
        this.reconnectTimer = null;
        this.connect();
      }, 1000);
    }
  }

  // ---- moving to a host ahead of the serving one -------------------------------

  /** Whether the list puts a host ahead of the serving one; if so, try those hosts, once. */
  private reconsider(now = true): void {
    if (this.stopped || this.serving === null) return;
    const hosts = [...new Set(this.order.map((e) => e.host))];
    const at = hosts.indexOf(this.serving.entry.host);
    const ahead = at < 0 ? hosts : hosts.slice(0, at);
    const queue = this.order.filter((e) => ahead.includes(e.host));
    const key = JSON.stringify(queue);
    if (queue.length === 0) {
      this.cancelAttempt();
      return;
    }
    if (this.attempt !== null && JSON.stringify(this.attempt.queue) === key) return;
    this.cancelAttempt();
    if (!now) {
      this.armSwitchRetry();
      return;
    }
    this.attempt = { queue, next: 0, conn: null };
    this.tryNext();
  }

  /** Try the hosts ahead again after a wait that doubles with each round that failed, up to 16 times the base. */
  private armSwitchRetry(): void {
    if (this.switchRetryTimer !== null) return;
    const delay = this.timings.switchRetryMs * 2 ** Math.min(this.switchRounds, 4);
    this.switchRounds += 1;
    this.switchRetryTimer = setTimeout(() => {
      this.switchRetryTimer = null;
      this.reconsider();
    }, delay);
  }

  private tryNext(): void {
    const a = this.attempt;
    if (a === null || this.stopped) return;
    const entry = a.queue[a.next++];
    if (entry === undefined) {
      // Every URL of every host ahead failed; the serving socket stays, and the list is tried again later.
      this.attempt = null;
      this.armSwitchRetry();
      return;
    }
    const conn = this.newConn(entry, true, (c) => this.onTryEnd(c));
    a.conn = conn;
    const ws = conn.ws;
    ws.addEventListener("open", () => {
      if (conn.ended || this.attempt?.conn !== conn) return;
      if (conn.openTimer !== null) clearTimeout(conn.openTimer);
      conn.openTimer = null;
      conn.opened = true;
      conn.keyTimer = setTimeout(() => {
        try {
          ws.close();
        } catch {
          // ignore
        }
        this.onTryEnd(conn);
      }, this.timings.keyframeDeadlineMs);
      if (this.admitToken !== null) this.sendOn(conn, { admit: this.admitToken });
      this.beginSync(conn);
    });
    ws.addEventListener("message", (ev) => {
      if (conn.ended) return;
      if (typeof ev.data === "string") {
        this.onText(conn, ev.data);
        return;
      }
      if (!(ev.data instanceof ArrayBuffer)) return;
      if (this.serving === conn) {
        const frame = decodeStreamFrame(new Uint8Array(ev.data));
        if (!frame) return;
        this.framesReceived += 1;
        ingestStreamFrame(this.state, frame);
        if (frame.kind === "summary" || frame.kind === "keyframe" || frame.kind === "gap") this.emitHud();
        return;
      }
      if (this.attempt?.conn !== conn) return;
      const frame = decodeStreamFrame(new Uint8Array(ev.data));
      if (frame && frame.kind === "keyframe") this.moveTo(conn, frame);
    });
  }

  private onTryEnd(conn: Conn): void {
    if (conn.ended) return;
    if (this.serving === conn) {
      this.onServeEnd(conn);
      return;
    }
    this.close(conn);
    if (this.attempt?.conn !== conn) return;
    this.switchFailures += 1;
    this.attempt.conn = null;
    this.emitHud();
    this.tryNext();
  }

  /** What the page shows of the viewer's choices; `shown` once a board has been drawn. */
  /** A new socket knows nothing of this viewer's wish for the beat. */
  private askForBeat(): void {
    if (this.beatWish) this.sendJson({ type: "audio_sync", enabled: true });
  }

  private choices() {
    return {
      ...chosenBoard(this.state),
      ram: this.state.ramDiskMode,
      shown: this.state.appliedBoardMode !== null,
    };
  }

  /** A press the host has not answered may have been lost with the old socket: ask the new one. */
  private askAgain(first: Extract<StreamFrame, { kind: "keyframe" }>): void {
    if (this.state.asked === null) return;
    const { mode = first.mode, sceneId = first.sceneId } = this.pressed;
    this.state.asked = { mode, sceneId };
    // A link's scene has waited for this host without a deadline: its machine may have been starting.
    if (this.askedTimer === null) this.awaitAnswer();
    if (mode !== first.mode) this.sendJson({ type: "mode", mode });
    if (sceneId !== first.sceneId) this.sendJson({ type: "scene", scene_id: sceneId });
  }

  /**
   * What a move takes to the new host. With nobody else watching there, all the page showed. A board
   * others watch keeps what they chose, except where this viewer pressed what the page showed: a
   * page that had only shown the default would switch theirs back to it (#3186).
   */
  private toCarry(prev: ReturnType<StartsClient["choices"]>, first: Extract<StreamFrame, { kind: "keyframe" }>) {
    if ((first.flags & STREAM_FLAG_RESET) !== 0) return prev;
    return {
      ...prev,
      mode: this.own.mode === prev.mode ? prev.mode : first.mode,
      sceneId: this.own.sceneId === prev.sceneId ? prev.sceneId : first.sceneId,
      ram: this.own.ram === prev.ram ? prev.ram : (first.flags & STREAM_FLAG_RAM_DISK) !== 0,
    };
  }

  /**
   * What the viewer chose is the page's, not the host's: tell the serving socket's host where its
   * first keyframe differs, and hold the board until it answers in that mode and scene.
   */
  private carryChoices(conn: Conn, prev: ReturnType<StartsClient["choices"]>, first: Extract<StreamFrame, { kind: "keyframe" }>): void {
    if (!prev.shown) return;
    // The switches go first: the hold below ends at the keyframe in the chosen mode and scene, and
    // by then the host has taken them.
    if (((first.flags & STREAM_FLAG_RAM_DISK) !== 0) !== prev.ram) this.sendJson({ type: "ram_disk", enabled: prev.ram });
    if (first.mode !== prev.mode) this.sendJson({ type: "mode", mode: prev.mode });
    // A host that has said it does not draw the viewer's scene keeps its own.
    const undrawn = conn.answered && prev.sceneId >= conn.scenes;
    const sceneId = undrawn ? first.sceneId : prev.sceneId;
    // The buttons show what this host is asked for, or a press of what it is not would send nothing.
    if (this.state.asked !== null) this.state.asked = { mode: prev.mode, sceneId };
    if (first.sceneId !== sceneId) {
      // A scene not every host draws waits for this one to say it does.
      if (sceneId < conn.scenes) this.sendJson({ type: "scene", scene_id: sceneId });
      else {
        conn.askScene = sceneId;
        conn.heldKeyframe = first;
      }
    }
    if (first.mode !== prev.mode || first.sceneId !== sceneId) {
      this.state.holdIdentity = { mode: prev.mode, sceneId };
      this.adoptTimer = setTimeout(() => {
        this.adoptTimer = null;
        this.state.holdIdentity = null;
        this.emitHud();
      }, this.timings.adoptDeadlineMs);
    }
  }

  /** The new socket's first keyframe is in: it serves from here, and the old one is let go. */
  private moveTo(conn: Conn, first: Extract<StreamFrame, { kind: "keyframe" }>): void {
    const old = this.serving;
    const prev = this.choices();
    this.dropHold();
    this.attempt = null;
    this.switchRounds = 0;
    if (conn.keyTimer !== null) clearTimeout(conn.keyTimer);
    conn.keyTimer = null;
    if (this.switchRetryTimer !== null) clearTimeout(this.switchRetryTimer);
    this.switchRetryTimer = null;
    if (old && old !== conn) this.close(old);
    this.serving = conn;
    this.connecting = null;
    this.url = conn.url;
    this.auditBaseCoordUrl = conn.entry.coordUrl;
    this.state.auditOrigin = conn.entry.coordUrl;
    this.lastHost = conn.entry.host;
    this.clock = conn.clock;
    this.connected = true;
    this.state.connected = true;
    markStartsReconnect(this.state);
    rebaseStartsClock(this.state);
    this.state.sceneCount = conn.scenes;
    this.tryState = { index: this.order.findIndex((e) => e.coordUrl === conn.entry.coordUrl), failedInRow: 0 };
    if (this.tryState.index < 0) this.tryState = FIRST_LIVE_TRY;
    // No HUD update here: the board is not held yet, and one would name the new host over the old
    // board. The update after the keyframe is in carries these.
    this.state.beatScenes = conn.beatScenes ?? BEAT_SCENES_UNSAID;
    this.askForBeat();
    // With no board shown yet there is only a press to take along.
    if (prev.shown) this.carryChoices(conn, this.toCarry(prev, first), first);
    else this.askAgain(first);
    this.framesReceived += 1;
    ingestStreamFrame(this.state, first);
    this.emitHud();
    this.reconsider(false);
  }
}

function flatten(hosts: readonly StartsHostUrls[]): Entry[] {
  const out: Entry[] = [];
  for (const h of hosts) for (const coordUrl of h.urls) out.push({ host: h.host, coordUrl });
  return out;
}
