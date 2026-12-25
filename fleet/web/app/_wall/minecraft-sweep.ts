// Platform glue for the field's pictures: open a server's view socket, take its map, close, and go
// on to the next (core/minecraft-sweep.ts says which and when). Each world is kept, and its
// picture, a small canvas, is cut to where it departs from the starting world
// (core/minecraft-picture.ts). The worlds of the 3D tiles, whose sockets are open anyway, are
// taken from there.

import {
  accent,
  focusOf,
  marksOf,
  nextRead,
  parseViewMsg,
  pictureIsCurrent,
  remapOf,
  shadeWorld,
  START_MAX_WORLDS,
  startingCells,
  SWEEP_READ_MS,
  SWEEP_SOCKETS,
  wholeWindow,
  worldFromMap,
  type FieldCell,
  type McWorld,
  type PictureState,
  type Window,
} from "../../core/index.ts";

interface Picture extends PictureState {
  world: McWorld | null;
  remap: Uint8Array | null;
  /** How long its server had been up when it was read, ms: the younger, the nearer to the starting world. */
  upMs: number;
  image: HTMLCanvasElement | null;
  /** Which starting world and shape of cell the image was made for (`look`). */
  look: number;
  /** Columns that are not the starting world's; null before that is known. */
  changed: number | null;
}

export interface SweepInput {
  cells: readonly FieldCell[];
  /** A cell's width over its height. */
  aspect: number;
  /** The view socket of a server, and what to send first; null for one without an address. Null itself while the page can open none. */
  socketOf: ((c: FieldCell) => { url: string; first: string } | null) | null;
  /** The servers in the 3D tiles, by number, with the world each tile holds. */
  held: ReadonlyMap<number, { world: McWorld; remap: Uint8Array | null } | null>;
}

const NOT_READ: Picture = { at: null, tried: 0, failed: 0, world: null, remap: null, upMs: 0, image: null, look: 0, changed: null };
const upMsOf = (c: FieldCell | undefined) => (c?.ageS == null ? Number.POSITIVE_INFINITY : c.ageS * 1000);
const same = (a: Uint8Array, b: Uint8Array) => a.length === b.length && a.every((v, i) => v === b[i]);

/** The starting world is worked out again at most this often. */
const START_EVERY_MS = 5000;
/** Pictures made again a frame after the starting world or the cells' shape changed. */
const REMADE_A_FRAME = 4;
/** A 3D tile's world is taken for its cell at most this often. */
const HELD_EVERY_MS = 2000;

export class McSweep {
  private pictures = new Map<number, Picture>();
  private reading = new Map<number, { ws: WebSocket; timer: ReturnType<typeof setTimeout> }>();
  /** When the last read that was not a retry began, when the last of any kind did, when a read last failed, and when one last brought its map. */
  private last = 0;
  private began = 0;
  private failedAt = 0;
  private mapAt = 0;
  private full = document.createElement("canvas");
  private pixels: Uint8ClampedArray | undefined;
  /** The world the servers start from, as the worlds read so far agree, and its picture whole. */
  private start: { world: McWorld; remap: Uint8Array | null; image: HTMLCanvasElement } | null = null;
  private startAt = 0;
  private startDue = false;
  private aspect = 1;
  /** Moves when every picture has to be made again. */
  private look = 1;
  /** Moves with every picture taken: the field is painted again. */
  rev = 0;
  /** For the test hook and for measuring: reads begun, maps taken and reads given up (and of which server the last was), the maps' text, and the time spent turning maps into pictures. */
  stats = { opened: 0, read: 0, failed: 0, lastFailed: 0, bytes: 0, workMs: 0, mostOpen: 0 };

  /** Start the read whose turn has come, if a socket is free. Called every frame the page is shown. */
  step(inp: SweepInput, now: number): void {
    for (const [n, held] of inp.held) {
      const p = this.pictures.get(n);
      if (held !== null && (p?.at == null || now - p.at >= HELD_EVERY_MS)) this.take(n, held.world, held.remap, now, upMsOf(inp.cells.find((c) => c.n === n)));
    }
    if (Math.abs(inp.aspect / this.aspect - 1) > 0.02) {
      this.aspect = inp.aspect;
      this.look++;
      if (this.start) this.start.image = this.whole(this.start.world, this.start.remap);
    }
    if (this.startDue && (this.start === null || now - this.startAt >= START_EVERY_MS)) this.vote(now);
    let left = REMADE_A_FRAME;
    for (const p of this.pictures.values()) {
      if (left === 0) break;
      if (p.world === null || p.look === this.look) continue;
      this.draw(p);
      left--;
    }
    if (inp.socketOf === null || this.reading.size >= SWEEP_SOCKETS) return;
    const turn = nextRead(inp.cells, this.pictures, { reading: new Set(this.reading.keys()), held: new Set(inp.held.keys()), last: this.last, began: this.began, failedAt: this.failedAt, readAt: this.mapAt }, now);
    if (turn === null || now < turn.at) return;
    const c = inp.cells.find((x) => x.n === turn.n)!;
    const socket = inp.socketOf(c);
    this.began = now;
    if (!turn.retry) this.last = now;
    const p = this.pictures.get(c.n) ?? NOT_READ;
    // what is not a retry starts the count over: the failures before it were of an earlier launch
    this.pictures.set(c.n, { ...p, tried: now, failed: turn.retry ? p.failed : 0 });
    if (socket !== null) this.read(c.n, socket.url, socket.first, upMsOf(c));
    else this.fail(c.n);
  }

  /** A read of `n` brought no map, or there was no socket to read it over. */
  private fail(n: number): void {
    this.stats.failed++;
    this.stats.lastFailed = n;
    this.failedAt = performance.timeOrigin + performance.now();
    const p = this.pictures.get(n) ?? NOT_READ;
    this.pictures.set(n, { ...p, failed: p.failed + 1 });
  }

  private read(n: number, url: string, first: string, upMs: number): void {
    let ws: WebSocket;
    try {
      ws = new WebSocket(url);
    } catch {
      this.fail(n);
      return;
    }
    this.stats.opened++;
    let remap: Uint8Array | null = null;
    const done = (read: boolean) => {
      const r = this.reading.get(n);
      if (r?.ws !== ws) return;
      this.end(n);
      if (read) this.stats.read++;
      else this.fail(n);
    };
    this.reading.set(n, { ws, timer: setTimeout(() => done(false), SWEEP_READ_MS) });
    this.stats.mostOpen = Math.max(this.stats.mostOpen, this.reading.size);
    ws.onopen = () => ws.send(first);
    ws.onclose = ws.onerror = () => done(false);
    ws.onmessage = (e) => {
      if (typeof e.data !== "string") return;
      this.stats.bytes += e.data.length;
      try {
        const from = performance.now();
        const m = parseViewMsg(e.data);
        this.stats.workMs += performance.now() - from;
        if (m?.type === "hello") remap = remapOf(m.materials);
        if (m?.type !== "map") return;
        this.mapAt = performance.timeOrigin + performance.now();
        this.take(n, worldFromMap(m), remap, this.mapAt, upMs);
        done(true);
      } catch {
        done(false);
      }
    };
  }

  /** Keep `world` as server `n`'s, and make its picture. */
  private take(n: number, world: McWorld, remap: Uint8Array | null, now: number, upMs: number): void {
    // a 3D tile's world goes on changing under its socket: what is kept is as it is now
    const p: Picture = { ...(this.pictures.get(n) ?? NOT_READ), world: { ...world, cells: world.cells.slice() }, remap, upMs, at: now, tried: now, failed: 0 };
    this.pictures.set(n, p);
    this.startDue = true;
    this.draw(p);
  }

  /** The starting world, from the worlds read soonest after their launch: those hold the fewest changes. */
  private vote(now: number): void {
    const from = performance.now();
    this.startDue = false;
    this.startAt = now;
    const read = [...this.pictures.values()].filter((p) => p.world !== null).sort((a, b) => a.upMs - b.upMs);
    const first = read[0];
    const alike = read.filter((p) => p.world!.cells.length === first!.world!.cells.length).slice(0, START_MAX_WORLDS);
    const cells = startingCells(alike.map((p) => p.world!.cells));
    if (first && cells !== null && !(this.start && same(this.start.world.cells, cells))) {
      const world = { ...first.world!, cells };
      this.start = { world, remap: first.remap, image: this.whole(world, first.remap) };
      this.look++;
    }
    this.stats.workMs += performance.now() - from;
  }

  /** Make `p`'s picture: its world shaded, what the server changed picked out, cut to where that is. */
  private draw(p: Picture): void {
    const from = performance.now();
    const world = p.world!;
    const { w, h } = world.region;
    const start = this.start?.world.cells.length === world.cells.length ? this.start.world.cells : null;
    const marks = start === null ? null : marksOf(world.cells, start, p.remap);
    this.pixels = shadeWorld(world, p.remap, this.pixels);
    if (marks) accent(this.pixels, marks, world.cells, p.remap);
    p.image = this.cut(w, h, marks === null ? wholeWindow(w, h, this.aspect) : focusOf(marks, w, h, this.aspect), p.image);
    p.changed = marks?.count ?? null;
    p.look = this.look;
    this.rev++;
    this.stats.workMs += performance.now() - from;
  }

  /** The whole of `world`, as the starting one is shown. */
  private whole(world: McWorld, remap: Uint8Array | null): HTMLCanvasElement {
    const { w, h } = world.region;
    this.pixels = shadeWorld(world, remap, this.pixels);
    this.rev++;
    return this.cut(w, h, wholeWindow(w, h, this.aspect), null);
  }

  /** The window `at` of the `w` x `h` pixels just made, a pixel a column. */
  private cut(w: number, h: number, at: Window, into: HTMLCanvasElement | null): HTMLCanvasElement {
    this.full.width = w;
    this.full.height = h;
    this.full.getContext("2d")!.putImageData(new ImageData(this.pixels as Uint8ClampedArray<ArrayBuffer>, w, h), 0, 0);
    const image = into ?? document.createElement("canvas");
    image.width = at.w;
    image.height = at.h;
    image.getContext("2d")!.drawImage(this.full, at.x, at.y, at.w, at.h, 0, 0, at.w, at.h);
    return image;
  }

  /**
   * The picture a cell shows: its own, or until that is read the starting world (or, before that
   * is known, the newest world read of any server), which is not its own and is drawn faint.
   */
  pictureOf(c: FieldCell, now: number): { image: HTMLCanvasElement; own: boolean } | null {
    const p = this.pictures.get(c.n);
    if (p?.image && pictureIsCurrent(c, p.at, now)) return { image: p.image, own: true };
    if (this.start) return { image: this.start.image, own: false };
    let any: Picture | null = null;
    for (const x of this.pictures.values()) if (x.image && (any === null || (x.at ?? 0) > (any.at ?? 0))) any = x;
    return any?.image ? { image: any.image, own: false } : null;
  }

  /** How old a server's own picture is and how much of its world has changed; null while it has none of its present launch. */
  about(c: FieldCell, now: number): { ageMs: number; changed: number | null } | null {
    const p = this.pictures.get(c.n);
    return p?.at != null && pictureIsCurrent(c, p.at, now) ? { ageMs: now - p.at, changed: p.changed } : null;
  }

  private end(n: number): void {
    const r = this.reading.get(n);
    if (!r) return;
    clearTimeout(r.timer);
    r.ws.onopen = r.ws.onclose = r.ws.onerror = r.ws.onmessage = null;
    try {
      r.ws.close();
    } catch {
      // A socket that is not connected yet may refuse a close; it is dropped either way.
    }
    this.reading.delete(n);
  }

  /** Close every socket the sweep has open: the tab is hidden, or the field is not on the page. The pictures stay. */
  stop(): void {
    for (const n of [...this.reading.keys()]) this.end(n);
  }

  /** When each server's map was last read, by number. */
  readAt(): Record<number, number> {
    return Object.fromEntries([...this.pictures].flatMap(([n, p]) => (p.at === null ? [] : [[n, p.at]])));
  }

  get open(): number {
    return this.reading.size;
  }
}
