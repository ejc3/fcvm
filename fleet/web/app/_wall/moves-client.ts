// The moves page's two WebSockets, straight from the browser: the director's (state, commands)
// and the VM's (numbered lines). core/moves.ts counts and words what they carry. Silence never
// closes the VM's socket: a move can silence it for 15 s.

import { HIDDEN_CLOSE_MS, MovesModel, type MovesUrls, type MovesView, type StepKind } from "../../core/moves.ts";

const now = () => performance.now();
const FIRST_PAUSE_MS = 500;
const LONGEST_PAUSE_MS = 10_000;
/** A machine that is stopped answers nothing, and a browser waits minutes for it. */
const CONNECT_MS = 8_000;
/** Without the director for this long, the page asks whether the machines run, and then again. */
const WAKE_AFTER_MS = 3_000;
const WAKE_EVERY_MS = 10_000;
/** For one answer to come whole. */
const WAKE_PATIENCE_MS = 20_000;

interface LinkEvents {
  open: () => void;
  /** Whether the message was understood. */
  message: (data: string) => boolean;
  close: (code: number) => void;
}

/** One socket, opened again after a pause that doubles until a message arrives. */
class Link {
  private ws: WebSocket | null = null;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private pause = FIRST_PAUSE_MS;
  private done = false;
  /** Set while a reconnect waits for the tab to be shown. */
  private held = false;
  /** Closed by the page, until `shown`. */
  private parked = false;

  private readonly url: string;
  private readonly on: LinkEvents;
  private readonly hiddenToo: boolean;

  /** `hiddenToo`: whether to reconnect while the tab is hidden. */
  constructor(url: string, on: LinkEvents, hiddenToo: boolean) {
    this.url = url;
    this.on = on;
    this.hiddenToo = hiddenToo;
    this.connect();
  }

  private connect(): void {
    this.timer = null;
    let ws: WebSocket;
    try {
      ws = new WebSocket(this.url);
    } catch {
      this.on.close(0);
      this.later();
      return;
    }
    this.ws = ws;
    const late = setTimeout(() => ws.close(), CONNECT_MS);
    ws.onopen = () => {
      clearTimeout(late);
      this.on.open();
    };
    ws.onmessage = (e) => {
      if (typeof e.data === "string" && this.on.message(e.data)) this.pause = FIRST_PAUSE_MS;
    };
    ws.onclose = (e) => {
      clearTimeout(late);
      this.ws = null;
      if (this.done) return;
      this.on.close(e.code);
      this.later();
    };
  }

  private later(): void {
    if (!this.hiddenToo && document.visibilityState === "hidden") {
      this.held = true;
      return;
    }
    this.timer = setTimeout(() => this.connect(), this.pause);
    this.pause = Math.min(this.pause * 2, LONGEST_PAUSE_MS);
  }

  /** Closes the socket and leaves it closed until `shown`. */
  park(): void {
    if (this.done || this.parked) return;
    this.parked = true;
    this.held = false;
    if (this.timer) clearTimeout(this.timer);
    const ws = this.ws;
    this.ws = null;
    if (ws === null) return;
    ws.onopen = ws.onmessage = ws.onclose = null;
    ws.close();
  }

  shown(): void {
    if (this.done || !(this.held || this.parked)) return;
    this.held = this.parked = false;
    this.pause = FIRST_PAUSE_MS;
    this.connect();
  }

  send(data: string): void {
    if (this.ws?.readyState === WebSocket.OPEN) this.ws.send(data);
  }

  close(): void {
    this.done = true;
    if (this.timer) clearTimeout(this.timer);
    this.ws?.close();
  }
}

export class MovesClient {
  private readonly model = new MovesModel();
  private current: MovesView = this.model.view(0);
  private key = "";
  private readonly listeners = new Set<() => void>();
  /** What the server renders, and the first paint. */
  readonly initial = this.current;

  subscribe = (fn: () => void) => {
    this.listeners.add(fn);
    return () => void this.listeners.delete(fn);
  };
  snapshot = () => this.current;

  private director: Link | null = null;

  /** Connects; returns what closes it all. */
  start(urls: MovesUrls): () => void {
    const m = this.model;
    const director = new Link(
      urls.director,
      {
        open: () => (m.directorOpened(), this.changed()),
        message: (d) => {
          const ok = m.directorText(d, now());
          this.changed();
          return ok;
        },
        close: () => (m.directorClosed(), this.changed()),
      },
      false,
    );
    const vm = new Link(
      urls.vm,
      {
        open: () => (m.vmOpened(now()), this.changed()),
        message: (d) => {
          const ok = m.vmText(d, now());
          this.changed();
          return ok;
        },
        close: (code) => (m.vmClosed(code), this.changed()),
      },
      true,
    );
    this.director = director;
    const waker = this.waker(urls.wake);
    const ticker = new Worker(new URL("./moves-ticker.worker.ts", import.meta.url), { type: "module" });
    ticker.onmessage = () => {
      const line = m.tick(now());
      if (line !== null) vm.send(line);
      this.changed();
    };
    // The director counts a connected page as a viewer, and nothing moves without one: a tab that
    // stays hidden stops being counted. The VM's socket stays open.
    let parking: ReturnType<typeof setTimeout> | null = null;
    const visibility = () => {
      if (parking !== null) clearTimeout(parking);
      parking = null;
      if (document.visibilityState === "hidden") {
        parking = setTimeout(() => {
          director.park();
          m.directorClosed("hidden");
        }, HIDDEN_CLOSE_MS);
        return;
      }
      director.shown();
      this.changed();
    };
    visibility();
    document.addEventListener("visibilitychange", visibility);
    return () => {
      document.removeEventListener("visibilitychange", visibility);
      if (parking !== null) clearTimeout(parking);
      waker();
      ticker.terminate();
      director.close();
      vm.close();
    };
  }

  /** Has the machines started while the director does not answer; returns what ends it. */
  private waker(url: string | undefined): () => void {
    if (url === undefined) return () => {};
    let ended = false;
    let one = new AbortController();
    let timer = setTimeout(async function ask(this: MovesClient) {
      if (this.model.director !== "open" && document.visibilityState !== "hidden") {
        one = new AbortController();
        const patience = setTimeout(() => one.abort(), WAKE_PATIENCE_MS);
        try {
          const answer = await fetch(url, { method: "POST", signal: one.signal });
          if (answer.ok) this.model.woken(await answer.text());
          this.changed();
        } catch {
          // The page goes on trying the director.
        } finally {
          clearTimeout(patience);
        }
      }
      if (!ended) timer = setTimeout(ask.bind(this), WAKE_EVERY_MS);
    }.bind(this), WAKE_AFTER_MS);
    return () => {
      ended = true;
      one.abort();
      clearTimeout(timer);
    };
  }

  ask(kind: StepKind): void {
    this.model.asked();
    this.director?.send(JSON.stringify({ do: kind }));
    this.changed();
  }

  /** Draws again when what the page says changed, and never while the tab is hidden. */
  private changed(): void {
    if (document.visibilityState === "hidden") return;
    const view = this.model.view(now());
    const key = JSON.stringify(view);
    if (key === this.key) return;
    this.key = key;
    this.current = view;
    for (const fn of this.listeners) fn();
  }
}
