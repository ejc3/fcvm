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
  parseFrameMsg,
  ProtocolError,
  shotUrl,
  tileKey,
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
  private wantMs = 500;
  private capMs = 1000;
  private stopped = false;
  /** Tests (with ?debug=1): socket opens by family. */
  readonly opens: { family: string | null; url: string | null }[] = [];

  getState = (): PagesFrameState => this.state;

  subscribe = (fn: () => void): (() => void) => {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  };

  private set(patch: Partial<PagesFrameState>, urgent = false): void {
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
    if (r !== null && r !== this.state.lastRenders) this.set({ lastRenders: r });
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

  stop(): void {
    this.stopped = true;
    this.close();
    if (this.retry) clearTimeout(this.retry);
    if (this.notifyTimer) clearTimeout(this.notifyTimer);
    for (const t of this.imageTimers.values()) clearTimeout(t);
    this.imageTimers.clear();
  }

  private close(): void {
    if (this.deadline) clearTimeout(this.deadline);
    this.deadline = null;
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
    ws.onopen = () => {
      opened = true;
      if (this.deadline) clearTimeout(this.deadline);
      this.deadline = null;
      ws.send(wantMessage(this.wantMs));
      this.set({ link: linkOpened(this.state.link, now()) }, true);
    };
    ws.onmessage = (e) => {
      if (typeof e.data !== "string") return;
      let m;
      try {
        m = parseFrameMsg(e.data);
      } catch (err) {
        if (err instanceof ProtocolError) return;
        throw err;
      }
      if (m === null) return;
      this.set({ frames: framesReduce(this.state.frames, m, now()) });
      if (m.type === "render" && m.ok && m.sha256 !== null) this.wantImage(tileKey(m.side, m.page), m.side, m.page, m.sha256);
    };
    ws.onclose = () => {
      if (this.ws !== ws) return;
      this.ws = null;
      if (opened) {
        this.set({ link: linkClosed(this.state.link, this.urls, now()) }, true);
        this.open();
      } else this.failed();
    };
    ws.onerror = () => {
      // A handshake that fails: a browser then fires close, other runtimes may not. Either is the
      // attempt's one failure; failed() takes this socket's handlers off, so the other is not heard.
      if (opened || this.ws !== ws) return;
      this.ws = null;
      this.failed();
    };
  }

  private failed(): void {
    this.close();
    const l = linkFailed(this.state.link, this.urls, now());
    this.set({ link: l }, true);
    if (l.phase === "connecting") this.open();
    else if (l.phase === "waiting" && l.until !== null) {
      this.retry = setTimeout(() => {
        this.retry = null;
        this.set({ link: linkRetry(this.state.link, this.urls, now()) }, true);
        this.open();
      }, Math.max(0, l.until - now()));
    }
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
    if (this.stopped || this.imageTimers.has(key)) return;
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
    this.setImage(key, { ...this.image(key), shown: sha, fetchedAt: t });
    // Loaded off screen, and drawn only once it has: the tile never shows an empty frame.
    const im = new Image();
    im.decoding = "async";
    im.onload = () => {
      const cur = this.image(key);
      this.setImage(key, { ...cur, loaded: sha, loadedSrc: url, failed: cur.failed === sha ? null : cur.failed, failures: 0 });
      this.fetchDue(key, side, page);
    };
    im.onerror = () => {
      const cur = this.image(key);
      this.setImage(key, { ...cur, failed: sha, failures: cur.failures + 1 });
      this.fetchDue(key, side, page);
    };
    im.src = url;
  }
}
