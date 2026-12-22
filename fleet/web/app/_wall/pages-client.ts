// Pages mode: the renders host's frame socket and the tiles' images. Platform glue only: the
// socket's attempts and a tile's image fetch are two tables in core/pages-frames.ts ("The socket's
// attempts", "A tile's image fetch"); this file opens the sockets and the images, keeps the timers
// those tables name, and hands the state out.

import {
  admitMessage,
  framesInit,
  frameOpenDeadlineMs,
  imageDue,
  imageExpire,
  imageFetched,
  imageSettled,
  imageUngranted,
  linkClosed,
  linkFailed,
  linkInit,
  linkOpened,
  linkRetry,
  linkSilentAt,
  linkStart,
  NO_IMAGE,
  pagesStep,
  parseFrameMsg,
  ProtocolError,
  shotBase,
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

/**
 * An image, fetched with its grant and decoded off screen: an address of this page that draws it.
 * The grant goes in a header, which an image element cannot send.
 */
async function loadShot(url: string, grant: string, signal: AbortSignal): Promise<string> {
  const r = await fetch(url, { headers: { authorization: `Bearer ${grant}` }, cache: "no-store", credentials: "omit", signal });
  if (!r.ok) throw new Error(`the image was answered ${r.status}`);
  const src = URL.createObjectURL(await r.blob());
  try {
    const im = new Image();
    im.src = src;
    await im.decode();
    signal.throwIfAborted();
    return src;
  } catch (e) {
    URL.revokeObjectURL(src);
    throw e;
  }
}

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
  private silence: ReturnType<typeof setTimeout> | null = null;
  private notifyTimer: ReturnType<typeof setTimeout> | null = null;
  /** The coordinator's admission, the first message of every socket; null while it gives none. */
  private admission: string | null = null;
  /** Per tile: the timer for its next fetch or its fetch's deadline, and how to cancel the fetch out. */
  private imageTimers = new Map<string, ReturnType<typeof setTimeout>>();
  private loading = new Map<string, AbortController>();
  /** Per tile: the image it draws and the one before, which a page still drawing may show. */
  private drawn = new Map<string, string[]>();
  private nextToken = 0;
  /** The coordinator's tiles: a render for anything else is dropped. */
  private roster: ReadonlySet<string> = new Set();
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

  /**
   * The coordinator's `state.renders` (null with no host, or with the fleet asleep), and the
   * admission it gives this page (null without a seat: no socket opens, and an open one ends).
   */
  update(r: Renders | null, admission: string | null): void {
    if (this.stopped) return;
    this.admission = admission;
    if (r !== null && r !== this.state.lastRenders) {
      this.roster = new Set(tileKeys(r).map((t) => t.key));
      this.set({ lastRenders: r });
    }
    // The names the coordinator publishes for the host's socket (PROTOCOL.md, "Pages mode"), never the report's.
    const urls: LinkUrls = r === null || admission === null ? { v6: null, v4: null } : { v6: r.frame_url, v4: r.frame_url_v4 };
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

  /**
   * Stop: the socket and every timer go, every fetch out is cancelled, and the images and their
   * addresses are let go, so nothing begun before can act after, or after a start().
   */
  stop(): void {
    this.stopped = true;
    this.close();
    if (this.notifyTimer) clearTimeout(this.notifyTimer);
    this.notifyTimer = null;
    for (const t of this.imageTimers.values()) clearTimeout(t);
    this.imageTimers.clear();
    for (const out of this.loading.values()) out.abort();
    this.loading.clear();
    for (const srcs of this.drawn.values()) srcs.forEach((src) => URL.revokeObjectURL(src));
    this.drawn.clear();
    this.state = { ...this.state, images: {} };
  }

  private close(): void {
    for (const t of [this.deadline, this.retry, this.silence]) if (t) clearTimeout(t);
    this.deadline = this.retry = this.silence = null;
    const ws = this.ws;
    this.ws = null;
    if (ws) {
      ws.onopen = ws.onclose = ws.onerror = ws.onmessage = null;
      ws.close();
    }
    this.ungrant();
  }

  /** No socket is open: the grants held are worth nothing. */
  private ungrant(): void {
    const images: Record<string, TileImage> = {};
    for (const [k, img] of Object.entries(this.state.images)) images[k] = imageUngranted(img);
    this.state = { ...this.state, images };
  }

  // ---- the socket's attempts (the table in core/pages-frames.ts) -----------------------------

  private open(): void {
    const l = this.state.link;
    if (l.phase !== "connecting" || l.url === null) return;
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
    // A handshake not answered in time is a failure.
    this.deadline = setTimeout(() => {
      if (!opened) this.failed();
    }, frameOpenDeadlineMs(l.round));
    ws.onopen = () => {
      opened = true;
      if (this.deadline) clearTimeout(this.deadline);
      this.deadline = null;
      if (this.admission !== null) ws.send(admitMessage(this.admission));
      ws.send(wantMessage(this.wantMs));
      this.set({ link: linkOpened(this.state.link, now()) }, true);
      this.watchSilence(ws);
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
      const before = this.state.link;
      const step = pagesStep({ frames: this.state.frames, link: before }, m, now(), this.roster);
      this.set({ frames: step.frames, link: step.link });
      // news moves the silence close on
      if (step.link !== before) this.watchSilence(ws);
      if (m.type === "render" && m.ok && m.sha256 !== null && this.roster.has(tileKey(m.side, m.page))) this.wantImage(tileKey(m.side, m.page), m.sha256, m.grant);
    };
    ws.onclose = () => {
      if (this.ws !== ws) return;
      this.ws = null;
      if (opened) this.closedOpen();
      else this.failed();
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

  /** The page closes an open socket with no fresh message by linkSilentAt. */
  private watchSilence(ws: WebSocket): void {
    if (this.silence) clearTimeout(this.silence);
    const at = linkSilentAt(this.state.link);
    if (at === null) return;
    this.silence = setTimeout(() => {
      if (this.ws !== ws) return;
      this.ws = null;
      ws.onopen = ws.onclose = ws.onerror = ws.onmessage = null;
      ws.close();
      this.closedOpen();
    }, Math.max(0, at - now()));
  }

  private closedOpen(): void {
    for (const t of [this.deadline, this.silence]) if (t) clearTimeout(t);
    this.deadline = this.silence = null;
    this.ungrant();
    this.next(linkClosed(this.state.link, this.urls, now()));
  }

  private failed(): void {
    this.close();
    this.next(linkFailed(this.state.link, this.urls, now()));
  }

  /** Go where the table says: another attempt at once, or after the round's wait. */
  private next(l: LinkState): void {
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

  // ---- a tile's image fetch (the table in core/pages-frames.ts) -------------------------------

  private image(key: string): TileImage {
    return this.state.images[key] ?? NO_IMAGE;
  }

  private setImage(key: string, img: TileImage): void {
    this.set({ images: { ...this.state.images, [key]: img } });
  }

  private wantImage(key: string, sha: string, grant: string | null): void {
    this.setImage(key, { ...this.image(key), want: sha, grant });
    this.fetchDue(key);
  }

  /** Give up a fetch past its deadline, fetch what is due under the cap, else wake when something is. */
  private fetchDue(key: string): void {
    const timer = this.imageTimers.get(key);
    if (timer) clearTimeout(timer);
    this.imageTimers.delete(key);
    const t = now();
    const expired = imageExpire(this.image(key), t);
    if (expired !== this.image(key)) {
      this.loading.get(key)?.abort();
      this.loading.delete(key);
      this.setImage(key, expired);
    }
    const due = imageDue(this.image(key), t, this.capMs);
    if (due.sha === null) {
      if (due.at !== null) this.imageTimers.set(key, setTimeout(() => this.fetchDue(key), Math.max(0, due.at - t)));
      return;
    }
    // Only over an open socket that has said hello; otherwise nothing is out, and the tile's latest
    // render, which the host sends again on the next connection, starts it.
    const url = shotBase(this.state.frames, this.state.link);
    const grant = this.image(key).grant;
    if (url === null || grant === null) return;
    const token = ++this.nextToken;
    this.setImage(key, imageFetched(this.image(key), due.sha, token, t));
    const out = new AbortController();
    this.loading.set(key, out);
    // Loaded off screen, and drawn only once it has: the tile never shows an empty frame.
    const settle = (src: string | null) => {
      if (this.loading.get(key) !== out) {
        if (src !== null) URL.revokeObjectURL(src);
        return;
      }
      this.loading.delete(key);
      if (src !== null) {
        const srcs = [...(this.drawn.get(key) ?? []), src];
        for (const old of srcs.splice(0, srcs.length - 2)) URL.revokeObjectURL(old);
        this.drawn.set(key, srcs);
      }
      this.setImage(key, imageSettled(this.image(key), token, src === null ? "error" : "load", src));
      this.fetchDue(key);
    };
    void loadShot(url, grant, out.signal).then(settle, () => settle(null));
    // wake at its deadline
    this.imageTimers.set(key, setTimeout(() => this.fetchDue(key), Math.max(0, this.image(key).pending!.until - t)));
  }
}
