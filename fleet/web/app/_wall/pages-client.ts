// Pages mode: the renders host's frame socket and the tiles' images. Platform glue only: the
// socket's order of names, the tile model and the image cap are core/pages-frames.ts; this file
// opens the sockets, keeps the timers and loads the images, and hands the state out.

import {
  framesInit,
  framesReduce,
  frameOpenDeadlineMs,
  imageDue,
  linkClosed,
  linkFailed,
  linkInit,
  linkOpened,
  linkRetry,
  linkStart,
  NO_IMAGE,
  PAGES_STATS_STALE_MS,
  parseFrameMsg,
  ProtocolError,
  shotUrl,
  tileKey,
  tileKeys,
  wantMessage,
  type FramesState,
  type LinkState,
  type LinkUrls,
  type Renders,
  type TileImage,
} from "../../core/index.ts";

const now = () => performance.timeOrigin + performance.now();
/** Listeners hear of changes at most this often: renders arrive tens of times a second. */
const NOTIFY_MS = 100;

export interface PagesFrameState {
  frames: FramesState;
  link: LinkState;
  images: Record<string, TileImage>;
  lastRenders: Renders | null;
}

export class PagesClient {
  private state: PagesFrameState = { frames: framesInit(), link: linkInit(), images: {}, lastRenders: null };
  private listeners = new Set<() => void>();
  private ws: WebSocket | null = null;
  private urls: LinkUrls = { v6: null, v4: null };
  private deadline: ReturnType<typeof setTimeout> | null = null;
  private retry: ReturnType<typeof setTimeout> | null = null;
  private notifyTimer: ReturnType<typeof setTimeout> | null = null;
  private imageTimers = new Map<string, ReturnType<typeof setTimeout>>();
  /** Tiles whose image is being fetched: one at a time, so an older image never lands over a newer one. */
  private fetching = new Set<string>();
  /** The coordinator's tiles: a render for anything else is dropped. */
  private roster: ReadonlySet<string> = new Set();
  private silence: ReturnType<typeof setTimeout> | null = null;
  /** An open socket with no message for this long is closed and opened again. */
  private readonly silentMs: number;
  private wantMs = 500;
  private capMs = 1000;
  private stopped = false;
  /** Tests (with ?debug=1): socket opens by family. */
  readonly opens: { family: string | null; url: string | null }[] = [];

  constructor(opts: { silentMs?: number } = {}) {
    this.silentMs = opts.silentMs ?? PAGES_STATS_STALE_MS;
  }

  getState = (): PagesFrameState => this.state;

  subscribe = (fn: () => void): (() => void) => {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  };

  private set(patch: Partial<PagesFrameState>, urgent = false): void {
    // After stop() nothing it started (a socket, a late image) may reach a listener or arm a timer.
    if (this.stopped) return;
    this.state = { ...this.state, ...patch };
    if (urgent) {
      if (this.notifyTimer) clearTimeout(this.notifyTimer);
      this.notifyTimer = null;
      for (const l of this.listeners) l();
      return;
    }
    if (this.notifyTimer) return;
    this.notifyTimer = setTimeout(() => {
      this.notifyTimer = null;
      for (const l of this.listeners) l();
    }, NOTIFY_MS);
  }

  /** The coordinator's `state.renders` (null with no host, or with the fleet asleep). */
  update(r: Renders | null): void {
    if (this.stopped) return;
    if (r !== null && r !== this.state.lastRenders) {
      this.roster = new Set(tileKeys(r).map((t) => t.key));
      this.set({ lastRenders: r });
    }
    // The names the coordinator publishes for the host's socket (PROTOCOL.md, "Pages mode"), never the report's.
    const urls: LinkUrls = r === null ? { v6: null, v4: null } : { v6: r.frame_url, v4: r.frame_url_v4 };
    const same = urls.v6 === this.urls.v6 && urls.v4 === this.urls.v4;
    this.urls = urls;
    if (urls.v6 === null && urls.v4 === null) {
      if (this.state.link.phase !== "none") {
        this.close();
        this.set({ link: linkInit() }, true);
      }
      return;
    }
    if (!same || this.state.link.phase === "none") {
      this.close();
      this.set({ link: linkStart(this.state.link, urls, now()) }, true);
      this.open();
    }
  }

  /** What this screen asks of the host, and how often it fetches a tile's image. */
  setWant(perTileMs: number, capMs: number): void {
    this.capMs = capMs;
    if (perTileMs === this.wantMs) return;
    this.wantMs = perTileMs;
    if (this.ws && this.ws.readyState === WebSocket.OPEN) this.ws.send(wantMessage(perTileMs));
  }

  /**
   * Begin, or begin again after stop(): React runs an effect, its cleanup and the effect again in
   * Strict Mode, and the page keeps this client across them. The next update() connects.
   */
  start(): void {
    this.stopped = false;
    this.urls = { v6: null, v4: null };
    this.state = { ...this.state, link: linkInit() };
  }

  stop(): void {
    this.stopped = true;
    this.close();
    if (this.retry) clearTimeout(this.retry);
    this.retry = null;
    if (this.notifyTimer) clearTimeout(this.notifyTimer);
    this.notifyTimer = null;
    for (const t of this.imageTimers.values()) clearTimeout(t);
    this.imageTimers.clear();
    this.fetching.clear();
  }

  private close(): void {
    if (this.deadline) clearTimeout(this.deadline);
    this.deadline = null;
    if (this.silence) clearTimeout(this.silence);
    this.silence = null;
    if (this.retry) clearTimeout(this.retry);
    this.retry = null;
    const ws = this.ws;
    this.ws = null;
    if (ws) {
      ws.onopen = ws.onclose = ws.onerror = ws.onmessage = null;
      ws.close();
    }
  }

  private open(): void {
    const l = this.state.link;
    if (this.stopped || l.phase !== "connecting" || l.url === null) return;
    this.opens.push({ family: l.family, url: l.url });
    let ws: WebSocket;
    try {
      ws = new WebSocket(l.url);
    } catch {
      this.failed();
      return;
    }
    this.ws = ws;
    let opened = false;
    // A connect whose packets are dropped is never refused: give up on it after its deadline.
    this.deadline = setTimeout(() => {
      if (!opened) this.failed();
    }, frameOpenDeadlineMs(l.round));
    // The host sends stats about once a second: a socket silent for silentMs is dead, closed and opened again.
    const heard = () => {
      if (this.silence) clearTimeout(this.silence);
      this.silence = setTimeout(() => {
        if (this.ws !== ws) return;
        this.ws = null;
        ws.onopen = ws.onclose = ws.onerror = ws.onmessage = null;
        ws.close();
        this.set({ link: linkClosed(this.state.link, this.urls, now()) }, true);
        this.afterClose();
      }, this.silentMs);
    };
    ws.onopen = () => {
      opened = true;
      if (this.deadline) clearTimeout(this.deadline);
      this.deadline = null;
      ws.send(wantMessage(this.wantMs));
      this.set({ link: linkOpened(this.state.link, now()) }, true);
      heard();
    };
    ws.onmessage = (e) => {
      heard();
      if (typeof e.data !== "string") return;
      let m;
      try {
        m = parseFrameMsg(e.data);
      } catch (err) {
        if (err instanceof ProtocolError) return;
        throw err;
      }
      if (m === null) return;
      // A render for a side or page outside the coordinator's roster is dropped before it is kept or fetched.
      if (m.type === "render" && !this.roster.has(tileKey(m.side, m.page))) return;
      this.set({ frames: framesReduce(this.state.frames, m, now(), this.roster) });
      if (m.type === "render" && m.ok && m.sha256 !== null) this.wantImage(tileKey(m.side, m.page), m.side, m.page, m.sha256);
    };
    ws.onclose = () => {
      if (this.ws !== ws) return;
      this.ws = null;
      if (opened) {
        if (this.silence) clearTimeout(this.silence);
        this.silence = null;
        this.set({ link: linkClosed(this.state.link, this.urls, now()) }, true);
        this.afterClose();
      } else this.failed();
    };
    ws.onerror = () => {
      // A handshake that fails: a browser fires error then close, Node's WebSocket only error.
      // Whichever comes first sets this.ws to null and counts the failure; the other finds
      // this.ws !== ws and returns, so the attempt is counted once.
      if (opened || this.ws !== ws) return;
      this.ws = null;
      this.failed();
    };
  }

  /** After an open socket closed: connect at once, or wait out the round's delay (linkClosed decides). */
  private afterClose(): void {
    const l = this.state.link;
    if (l.phase === "connecting") this.open();
    else this.scheduleRetry(l);
  }

  private scheduleRetry(l: LinkState): void {
    if (l.phase !== "waiting" || l.until === null) return;
    this.retry = setTimeout(() => {
      this.retry = null;
      this.set({ link: linkRetry(this.state.link, this.urls, now()) }, true);
      this.open();
    }, Math.max(0, l.until - now()));
  }

  private failed(): void {
    this.close();
    const l = linkFailed(this.state.link, this.urls, now());
    this.set({ link: l }, true);
    if (l.phase === "connecting") this.open();
    else this.scheduleRetry(l);
  }

  // ---- images -------------------------------------------------------------------------------

  private image(key: string): TileImage {
    return this.state.images[key] ?? NO_IMAGE;
  }

  private setImage(key: string, img: TileImage): void {
    this.set({ images: { ...this.state.images, [key]: img } });
  }

  private wantImage(key: string, side: string, page: string, sha: string): void {
    this.setImage(key, { ...this.image(key), want: sha });
    this.fetchDue(key, side, page);
  }

  /** Fetch the tile's image if one is due under the cap, else wake when it is. */
  private fetchDue(key: string, side: string, page: string): void {
    if (this.stopped || this.imageTimers.has(key) || this.fetching.has(key)) return;
    const t = now();
    const due = imageDue(this.image(key), t, this.capMs);
    if (due.sha === null) {
      if (due.at !== null) {
        this.imageTimers.set(
          key,
          setTimeout(() => {
            this.imageTimers.delete(key);
            this.fetchDue(key, side, page);
          }, Math.max(0, due.at - t)),
        );
      }
      return;
    }
    const hello = this.state.frames.hello;
    const base = this.state.link.url;
    const url = hello && base ? shotUrl(base, hello.shot, side, page, due.sha) : null;
    if (url === null) return;
    const sha = due.sha;
    this.fetching.add(key);
    this.setImage(key, { ...this.image(key), shown: sha, fetchedAt: t });
    // Loaded off screen, and drawn only once it has: the tile never shows an empty frame.
    const im = new Image();
    im.decoding = "async";
    im.onload = () => {
      if (this.stopped) return;
      this.fetching.delete(key);
      const cur = this.image(key);
      this.setImage(key, { ...cur, loaded: sha, loadedSrc: url, failed: cur.failed === sha ? null : cur.failed, failures: 0 });
      this.fetchDue(key, side, page);
    };
    im.onerror = () => {
      if (this.stopped) return;
      this.fetching.delete(key);
      const cur = this.image(key);
      this.setImage(key, { ...cur, failed: sha, failures: cur.failures + 1 });
      this.fetchDue(key, side, page);
    };
    im.src = url;
  }
}
