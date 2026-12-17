// Binary WebSocket client + RTT-filtered clock synchronizer for `?mode=starts` (`/starts/v1`).
// Keeps React out of the 20 Hz / 1,000 starts/s data path: binary frames update the mutable
// StartsEngineState directly, while HUD snapshots notify React at ~10 Hz (or on user click).

import {
  advancePlayout,
  afterLiveFailure,
  buildHudSnapshot,
  createStartsState,
  decodeStreamFrame,
  FIRST_LIVE_TRY,
  ingestStreamFrame,
  LIVE_OPEN_DEADLINE_MS,
  markStartsReconnect,
  pinSpecificReceipt,
  pinTileSelection,
  setFollowSelectedTile,
  type InspectedVmReceipt,
  type LiveTry,
  type StartsEngineState,
  type StartsHudSnapshot,
  type StartsSubMode,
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
export function startsAuditUrl(coordUrl: string, secUnix: number): string {
  const sec = Math.max(0, Math.floor(secUnix));
  try {
    const u = new URL(coordUrl);
    if (u.protocol === "wss:") u.protocol = "https:";
    else if (u.protocol === "ws:") u.protocol = "http:";
    if (/\/starts\/v1$/i.test(u.pathname) || /\/live$/i.test(u.pathname)) {
      u.pathname = u.pathname.replace(/\/(?:starts\/v1|live)$/i, "/starts/audit");
    }
    u.search = `?sec=${sec}`;
    u.hash = "";
    return u.toString();
  } catch {
    const pathOnly = (coordUrl.split(/[?#]/, 1)[0] ?? coordUrl)
      .replace(/^wss:/i, "https:")
      .replace(/^ws:/i, "http:");
    return `${pathOnly.replace(/\/(?:starts\/v1|live)$/i, "/starts/audit")}?sec=${sec}`;
  }
}

export class StartsClient {
  readonly state: StartsEngineState = createStartsState();
  private readonly candidates: readonly string[];
  private admitToken: string | null;
  private tryState: LiveTry = FIRST_LIVE_TRY;
  private readonly openDeadlineMs: number;
  url: string;
  auditBaseCoordUrl: string;

  private ws: WebSocket | null = null;
  private stopped = false;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private openTimer: ReturnType<typeof setTimeout> | null = null;
  private syncTimer: ReturnType<typeof setInterval> | null = null;
  private syncId = 1;

  /** Estimated `coordMs - performance.now()` offset from minimum-RTT sync probes. */
  private clockOffsetMs: number | null = null;
  private bestRttMs = Number.POSITIVE_INFINITY;
  rttMs: number | null = null;
  connected = false;
  framesReceived = 0;
  private hasConnectedOnce = false;

  private hudListeners = new Set<() => void>();
  private hudCache: StartsHudSnapshot;

  constructor(
    coordUrl: string | null,
    directUrl: string | null,
    openDeadlineMs = LIVE_OPEN_DEADLINE_MS,
    admitToken: string | null = null,
  ) {
    this.admitToken = admitToken;
    if (coordUrl === null && directUrl === null) {
      this.candidates = [];
      this.auditBaseCoordUrl = "";
      this.url = "";
    } else {
      const a = directUrl ?? coordUrl!;
      const b = coordUrl && coordUrl !== a ? coordUrl : null;
      this.candidates = b ? [a, b] : [a];
      this.auditBaseCoordUrl = a;
      this.url = startsSocketUrl(a);
    }
    this.openDeadlineMs = openDeadlineMs;
    this.hudCache = buildHudSnapshot(this.state);
  }

  /** Update the direct admission token used on subsequent connections without closing the live socket. */
  setAdmitToken(token: string | null): void {
    this.admitToken = token;
  }

  start(): void {
    this.stopped = false;
    this.connect();
  }

  stop(): void {
    this.stopped = true;
    if (this.reconnectTimer !== null) clearTimeout(this.reconnectTimer);
    if (this.openTimer !== null) clearTimeout(this.openTimer);
    if (this.syncTimer !== null) clearInterval(this.syncTimer);
    this.reconnectTimer = null;
    this.openTimer = null;
    this.syncTimer = null;
    if (this.ws) {
      try {
        this.ws.close();
      } catch {
        // ignore
      }
      this.ws = null;
    }
    this.connected = false;
    this.state.connected = false;
  }

  subscribeHud = (cb: () => void): (() => void) => {
    this.hudListeners.add(cb);
    return () => this.hudListeners.delete(cb);
  };

  getHud = (): StartsHudSnapshot => this.hudCache;

  emitHud(): void {
    this.hudCache = buildHudSnapshot(this.state);
    for (const cb of this.hudListeners) cb();
  }

  /** Current coordinator monotonic clock in ms using RTT-filtered sync offset. */
  playoutCoordNowMs(): number {
    if (this.clockOffsetMs !== null) {
      return performance.now() + this.clockOffsetMs;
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

  setFollowSelectedTile(follow: boolean): void {
    setFollowSelectedTile(this.state, follow);
    this.emitHud();
  }

  sendMode(mode: StartsSubMode): void {
    this.sendJson({ type: "mode", mode });
  }

  sendScene(sceneId: number): void {
    this.sendJson({ type: "scene", scene_id: sceneId });
  }

  sendRamDisk(enabled: boolean): void {
    this.sendJson({ type: "ram_disk", enabled });
  }

  sendAudioSync(enabled: boolean): void {
    this.sendJson({ type: "audio_sync", enabled });
  }

  sendInjectColor(r: number, g: number, b: number, tile?: number, glyph = 32): void {
    this.sendJson({ type: "inject_color", r, g, b, glyph, ...(tile !== undefined ? { tile } : {}) });
  }

  private sendJson(obj: Record<string, unknown>): void {
    if (this.ws && this.ws.readyState === WebSocket.OPEN) {
      this.ws.send(JSON.stringify(obj));
    }
  }

  private sendSync(): void {
    this.sendJson({ type: "sync", id: this.syncId++, t_client_ms: performance.now() });
  }

  private connect(): void {
    if (this.stopped || this.candidates.length === 0) return;
    const activeCoord = this.candidates[this.tryState.index] ?? this.candidates[0]!;
    this.auditBaseCoordUrl = activeCoord;
    this.url = startsSocketUrl(activeCoord);
    const ws = new WebSocket(this.url);
    ws.binaryType = "arraybuffer";
    this.ws = ws;
    let settled = false;

    const failAndAdvance = () => {
      if (settled || this.ws !== ws) return;
      settled = true;
      if (this.openTimer !== null) {
        clearTimeout(this.openTimer);
        this.openTimer = null;
      }
      if (this.syncTimer !== null) {
        clearInterval(this.syncTimer);
        this.syncTimer = null;
      }
      this.connected = false;
      this.state.connected = false;
      this.ws = null;
      this.emitHud();
      if (this.stopped) return;
      const step = afterLiveFailure(this.tryState, this.candidates.length);
      this.tryState = step.next;
      if (step.now) {
        this.connect();
      } else {
        this.reconnectTimer = setTimeout(() => this.connect(), 1000);
      }
    };

    if (this.candidates.length > 1) {
      this.openTimer = setTimeout(() => {
        if (this.ws !== ws || this.connected) return;
        try {
          ws.close();
        } catch {
          // ignore
        }
        failAndAdvance();
      }, this.openDeadlineMs);
    }

    ws.addEventListener("open", () => {
      if (this.ws !== ws) return;
      if (this.openTimer !== null) {
        clearTimeout(this.openTimer);
        this.openTimer = null;
      }
      this.connected = true;
      this.state.connected = true;
      if (this.hasConnectedOnce) {
        markStartsReconnect(this.state);
      }
      this.hasConnectedOnce = true;
      this.tryState = { index: this.tryState.index, failedInRow: 0 };
      this.bestRttMs = Number.POSITIVE_INFINITY;
      if (this.admitToken !== null) {
        this.sendJson({ admit: this.admitToken });
      }
      this.sendSync();
      this.syncTimer = setInterval(() => this.sendSync(), 2000);
      this.emitHud();
    });

    ws.addEventListener("message", (ev) => {
      if (this.ws !== ws) return;
      if (ev.data instanceof ArrayBuffer) {
        const frame = decodeStreamFrame(new Uint8Array(ev.data));
        if (!frame) return;
        this.framesReceived += 1;
        ingestStreamFrame(this.state, frame);
        if (frame.kind === "summary" || frame.kind === "keyframe" || frame.kind === "gap") {
          this.emitHud();
        }
        return;
      }
      if (typeof ev.data === "string") {
        try {
          const msg = JSON.parse(ev.data) as Record<string, unknown>;
          if (msg["type"] === "sync_reply") {
            const tSend = Number(msg["t_client_ms"]);
            const tCoord = Number(msg["t_coord_ms"]);
            const tRecv = performance.now();
            const rtt = Math.max(0, tRecv - tSend);
            const offset = tCoord - (tSend + rtt * 0.5);
            this.rttMs = rtt;
            if (this.clockOffsetMs === null || rtt <= this.bestRttMs * 1.15) {
              this.bestRttMs = Math.min(this.bestRttMs, rtt);
              this.clockOffsetMs =
                this.clockOffsetMs === null ? offset : this.clockOffsetMs * 0.7 + offset * 0.3;
            }
          }
        } catch {
          // ignore malformed text frame
        }
      }
    });

    ws.addEventListener("close", () => {
      failAndAdvance();
    });

    ws.addEventListener("error", () => {
      // close handler triggers fallback/reconnect; invoke failAndAdvance in case close does not fire
      if (!this.connected) failAndAdvance();
    });
  }
}
