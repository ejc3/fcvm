// Minecraft mode's field: every server a cell on one canvas (no element per cell), painted from
// the view model's cells. A cell is a picture of its server's world from above
// (minecraft-sweep.ts), faint while it is not that server's own. What happens to a server
// happens to its cell: while it is restored, takes a copy or has failed the cell is covered in
// that state's colour, with a sign, and one on its way fills up; it flashes and sends out a ring
// when it is back, and glows for its first minute. A fork is a line from its source's cell to
// the copy's. The servers in the 3D tiles are ringed. Painted again only when something in it
// changed or is moving.

import { cellBox, cellColor, CELL_MARK, FLASH_MS, HOLD_TPS, FORK_LINE_MS, medianMs, youngLift, type Box, type FieldCell, type FieldLayout } from "../../core/index.ts";

export interface FieldPaint {
  layout: FieldLayout;
  cells: readonly FieldCell[];
  /** The servers (by number) in the 3D tiles, and those of them a viewer's pick holds there. */
  shown: readonly number[];
  pinned: readonly number[];
  /** The last fork, by its servers' numbers, and when it was done. */
  fork: { from: number; to: number; at: number } | null;
  /** What a cell shows of its server's world, and a number that moves when any of them changed; without, cells are plain. */
  pictureOf?: ((c: FieldCell) => { image: HTMLCanvasElement; own: boolean } | null) | undefined;
  picturesRev?: number | undefined;
  /** The cell under the pointer or the keyboard's cursor (its index), if any. */
  cursor: number | null;
  dpr: number;
  reducedMotion: boolean;
}

/** Cells this large carry their server's number; and this large, its tick rate in figures. */
const NUMBER_MIN_CELL = 24;
/** From this many servers on, the numbers would be most of what one sees: only the cell pointed at has its own. */
const NUMBERS_BELOW = 128;
/** More servers back at once than this send out no rings: side by side they would only rule lines over the field. */
const RINGS_MAX = 12;
/** New pictures alone paint the field again at most this often. */
const PICTURES_EVERY_MS = 250;
const TPS_MIN_CELL = 44;
const INK = "#06120a";
/** Words on a dark cell. */
const LIGHT_INK = "#c4ccd6";
const SIGN_WORDS = { waiting: "Waiting", restoring: "Restoring", forking: "Forking", failed: "Failed" } as const;
/** A cell this large has its state's sign, and one this large its word. */
const SIGN_MIN_CELL = 12;
const WORD_MIN_W = 68;
const WORD_MIN_H = 54;
/** How much of its colour a cell has while its server is on its way, above what it has filled. */
const COMING = 0.62;
/** Until a restore's own time is known, a cell fills over this long. */
const RESTORE_GUESS_MS = 2000;

const rgba = (c: readonly number[], a = 1) => `rgba(${c[0]},${c[1]},${c[2]},${a})`;
const wash = (ctx: CanvasRenderingContext2D, b: Box, c: readonly number[], a: number) => {
  ctx.fillStyle = rgba(c, a);
  ctx.fillRect(b.x, b.y, b.w, b.h);
};
const edge = (ctx: CanvasRenderingContext2D, b: Box, c: readonly number[], a: number, w: number) => {
  ctx.strokeStyle = rgba(c, a);
  ctx.lineWidth = w;
  ctx.strokeRect(b.x + w / 2, b.y + w / 2, b.w - w, b.h - w);
};

export class McField {
  /** When each server (by number) last came back: it flashes for FLASH_MS. */
  private flashes = new Map<number, number>();
  /** Since when each server is being restored or is taking a copy, as this page saw it. */
  private since = new Map<number, number>();
  private before = new Map<number, string>();
  /** The last fork seen, and when this page first saw it. */
  private fork: { at: number; seen: number } | null = null;
  private sig = "";
  private pictures = { rev: -1, at: Number.NEGATIVE_INFINITY };
  /** The canvas last painted: another one (the field came back to the page) is blank until painted. */
  private canvas: HTMLCanvasElement | null = null;
  /** Paints so far, and how many cells the last one drew, for the test hook. */
  paints = 0;
  lastCells = 0;

  /** Note which servers went into a restore or came back from one, and a new fork. */
  private track(p: FieldPaint, now: number): void {
    for (const c of p.cells) {
      const was = this.before.get(c.n);
      const away = c.phase === "restoring" || c.phase === "forking";
      if (c.phase === "running" && (was === "restoring" || was === "forking")) this.flashes.set(c.n, now);
      if (!away) this.since.delete(c.n);
      else if (!this.since.has(c.n)) this.since.set(c.n, now);
      this.before.set(c.n, c.phase);
    }
    for (const [n, at] of this.flashes) if (now - at > FLASH_MS) this.flashes.delete(n);
    // the fork a page finds when it opens is history: only one that comes after is drawn
    if (p.fork !== null && p.fork.at !== this.fork?.at) this.fork = { at: p.fork.at, seen: this.paints === 0 ? now - FORK_LINE_MS : now };
  }

  /** Paint when the field changed or something in it moves; returns whether it painted. */
  paint(canvas: HTMLCanvasElement, p: FieldPaint, now: number): boolean {
    this.track(p, now);
    const forking = this.fork !== null && now - this.fork.seen < FORK_LINE_MS;
    const moving = !p.reducedMotion && (this.flashes.size > 0 || this.since.size > 0 || forking);
    // a young server's lift changes with its age: every 3 s is fine enough to see it fade
    const rev = p.picturesRev ?? 0;
    if (rev !== this.pictures.rev && now - this.pictures.at >= PICTURES_EVERY_MS) this.pictures = { rev, at: now };
    const sig = `${p.layout.cellW},${p.layout.cellH},${p.layout.cols},${p.dpr},${p.cursor},${forking},${this.pictures.rev}|${p.shown.join()}|${p.pinned.join()}|${p.cells.map((c) => `${c.phase}${c.tps ?? ""}${c.players ?? ""}${youngLift(c) > 0 ? `y${Math.floor(c.ageS! / 3)}` : ""}`).join()}`;
    // A canvas this painter has not painted holds nothing: the same field is painted again on
    // it, with motion or without.
    const fresh = canvas !== this.canvas;
    if (sig === this.sig && !moving && !fresh) return false;
    this.sig = sig;
    this.canvas = canvas;
    const cell = Math.min(p.layout.cellW, p.layout.cellH);
    const W = Math.max(1, Math.round(p.layout.w * p.dpr));
    const H = Math.max(1, Math.round(p.layout.h * p.dpr));
    if (canvas.width !== W || canvas.height !== H) {
      canvas.width = W;
      canvas.height = H;
    }
    const ctx = canvas.getContext("2d");
    if (!ctx) return false;
    ctx.setTransform(p.dpr, 0, 0, p.dpr, 0, 0);
    ctx.clearRect(0, 0, p.layout.w, p.layout.h);
    const shown = new Set(p.shown);
    const pinned = new Set(p.pinned);
    const expected = this.since.size > 0 ? (medianMs(p.cells.filter((c) => c.launchMs !== null).map((c) => c.launchMs!)) ?? RESTORE_GUESS_MS) : RESTORE_GUESS_MS;
    const font = Math.min(14, Math.max(9, Math.round(cell * 0.28)));
    const bold = `600 ${font}px ui-monospace, SFMono-Regular, Menlo, monospace`;
    ctx.font = bold;
    ctx.textBaseline = "top";
    p.cells.forEach((c, i) => {
      const b = cellBox(p.layout, i);
      const [r, g, bl] = cellColor(c);
      const since = this.since.get(c.n);
      let quiet = false;
      // a running cell whose glow is mostly gone is dark enough for light words
      let dim = false;
      // A server that is away or failed shows no world: its cell is its state's colour from edge
      // to edge, with a sign, so it cannot pass for blocks of the bots' red or blue.
      const state = c.phase === "waiting" || c.phase === "restoring" || c.phase === "forking" || c.phase === "failed" ? c.phase : null;
      const picture = c.phase === "none" || state !== null ? null : (p.pictureOf?.(c) ?? null);
      if (picture !== null) this.picture(ctx, picture.image, b, picture.own ? 1 : 0.35);
      if (c.phase === "none") {
        // not reported: an outline, never a filled cell that could pass for a state
        ctx.strokeStyle = rgba([r, g, bl]);
        ctx.lineWidth = 1;
        ctx.strokeRect(b.x + 0.5, b.y + 0.5, b.w - 1, b.h - 1);
        // in words where they fit: an empty box looks broken
        if (b.w >= WORD_MIN_W && b.h >= WORD_MIN_H) {
          this.word(ctx, "No report", b.x + b.w / 2, b.y + b.h / 2 - 6, LIGHT_INK);
          ctx.font = bold;
        }
      } else if (state !== null) {
        const coming = since !== undefined && !p.reducedMotion;
        ctx.fillStyle = rgba([r, g, bl].map((v) => Math.round(v * (coming ? COMING : 1))));
        ctx.fillRect(b.x, b.y, b.w, b.h);
        if (coming) {
          // on its way: it lightens from the bottom over the time a restore takes, and is full only once the server is back
          const h = b.h * Math.min(0.9, (now - since) / Math.max(400, expected));
          ctx.fillStyle = rgba([r, g, bl]);
          ctx.fillRect(b.x, b.y + b.h - h, b.w, h);
        }
        this.sign(ctx, b, state, cell);
        ctx.font = bold;
      } else if (picture !== null && c.phase === "running") {
        // the picture is the healthy state; colour lies over it only for what is not: just up, or slow
        const at = p.reducedMotion ? undefined : this.flashes.get(c.n);
        const flash = at === undefined ? 0 : Math.max(0, 1 - (now - at) / FLASH_MS);
        const young = youngLift(c);
        const slow = c.tps !== null && c.tps < HOLD_TPS;
        if (slow) wash(ctx, b, cellColor(c), 0.55);
        else if (young > 0) edge(ctx, b, CELL_MARK, young, Math.max(2, Math.round(cell * 0.06)));
        if (flash > 0) wash(ctx, b, [255, 255, 255], 0.85 * flash);
        if (slow && cell >= TPS_MIN_CELL) {
          ctx.fillStyle = INK;
          ctx.textAlign = "right";
          ctx.fillText(c.tps!.toFixed(1), b.x + b.w - 6, b.y + b.h - 6 - font);
          ctx.textAlign = "left";
        }
      } else {
        // running: quiet, glowing for a minute after it came up, and white for a moment as it does
        const at = p.reducedMotion ? undefined : this.flashes.get(c.n);
        const young = youngLift(c);
        const flash = at === undefined ? 0 : Math.max(0, 1 - (now - at) / FLASH_MS);
        ctx.fillStyle = rgba([r, g, bl].map((v, k) => {
          const lit = v + (CELL_MARK[k]! - v) * young;
          return Math.round(lit + (255 - lit) * flash);
        }));
        ctx.fillRect(b.x, b.y, b.w, b.h);
        dim = c.tps !== null && c.tps >= HOLD_TPS && young < 0.55 && flash < 0.3;
        quiet = dim && young < 0.3;
        if (quiet) {
          const d = Math.max(3, Math.round(cell * 0.1));
          const at = Math.max(1, Math.round(cell * 0.1));
          ctx.fillStyle = rgba(CELL_MARK);
          ctx.fillRect(b.x + at, b.y + b.h - at - d, d, d);
        }
        if (cell >= TPS_MIN_CELL && c.tps !== null) {
          ctx.font = `500 ${Math.min(12, font)}px ui-monospace, SFMono-Regular, Menlo, monospace`;
          ctx.fillStyle = quiet ? "#8d99a6" : dim ? "#c4ccd6" : INK;
          ctx.textAlign = "right";
          ctx.fillText(c.tps.toFixed(1), b.x + b.w - Math.round(cell * 0.1), b.y + b.h - Math.round(cell * 0.1) - Math.min(12, font));
          ctx.textAlign = "left";
          ctx.font = bold;
        }
      }
      if (cell >= NUMBER_MIN_CELL && (p.cells.length < NUMBERS_BELOW || i === p.cursor)) {
        const pad = cell >= TPS_MIN_CELL ? 6 : 3;
        if (picture !== null) {
          // words over a world need their own ground
          ctx.fillStyle = "rgba(6, 8, 11, 0.62)";
          ctx.fillRect(b.x, b.y, ctx.measureText(String(c.n)).width + 2 * pad - 1, font + 2 * pad - 3);
        }
        ctx.fillStyle = picture !== null ? "#f2f4f7" : quiet || dim || c.phase === "none" || c.phase === "waiting" || (c.phase === "running" && c.tps === null) ? LIGHT_INK : INK;
        ctx.fillText(String(c.n), b.x + pad, b.y + pad);
      }
      if (shown.has(c.n) || i === p.cursor) {
        // in a 3D tile: ringed white, or amber when a viewer's pick holds it there; the cursor's cell blue
        ctx.strokeStyle = i === p.cursor ? "#7cc4ff" : pinned.has(c.n) ? "#ffd27c" : "#ffffff";
        ctx.lineWidth = 2;
        ctx.strokeRect(b.x + 1, b.y + 1, b.w - 2, b.h - 2);
      }
    });
    if (!p.reducedMotion) this.rings(ctx, p, now);
    if (forking && p.fork !== null) this.line(ctx, p, p.fork, p.reducedMotion ? 1 : (now - this.fork!.seen) / FORK_LINE_MS);
    this.paints++;
    this.lastCells = p.cells.length;
    return true;
  }

  /** A state's sign in the middle of its cell, with its word under it where that fits: a clock, a turning arrow, a branch, a cross. */
  private sign(ctx: CanvasRenderingContext2D, b: Box, state: "waiting" | "restoring" | "forking" | "failed", cell: number): void {
    if (cell < SIGN_MIN_CELL) return;
    const word = b.w >= WORD_MIN_W && b.h >= WORD_MIN_H;
    const s = Math.min(26, cell * 0.5) / 2;
    const [x, y] = [b.x + b.w / 2, b.y + b.h / 2 - (word ? 8 : 0)];
    const ink = state === "waiting" ? LIGHT_INK : INK;
    ctx.strokeStyle = ctx.fillStyle = ink;
    ctx.lineWidth = Math.max(1.5, s * (state === "waiting" ? 0.18 : 0.3));
    ctx.beginPath();
    if (state === "waiting") {
      ctx.arc(x, y, s * 0.8, 0, 2 * Math.PI);
      ctx.moveTo(x, y - s * 0.45);
      ctx.lineTo(x, y);
      ctx.lineTo(x + s * 0.35, y + s * 0.2);
    } else if (state === "failed") {
      ctx.moveTo(x - s * 0.7, y - s * 0.7);
      ctx.lineTo(x + s * 0.7, y + s * 0.7);
      ctx.moveTo(x + s * 0.7, y - s * 0.7);
      ctx.lineTo(x - s * 0.7, y + s * 0.7);
    } else if (state === "forking") {
      ctx.moveTo(x, y + s);
      ctx.lineTo(x, y);
      ctx.moveTo(x - s * 0.75, y - s);
      ctx.lineTo(x, y);
      ctx.lineTo(x + s * 0.75, y - s);
    } else ctx.arc(x, y, s * 0.8, -0.1 * Math.PI, 1.5 * Math.PI);
    ctx.stroke();
    if (state === "restoring") {
      // the arrow's head, where the arc ends at the top
      ctx.beginPath();
      ctx.moveTo(x + s * 0.65, y - s * 0.8);
      ctx.lineTo(x - s * 0.1, y - s * 1.3);
      ctx.lineTo(x - s * 0.1, y - s * 0.3);
      ctx.fill();
    }
    if (word) this.word(ctx, SIGN_WORDS[state], x, y + s + 5, ink);
  }

  private word(ctx: CanvasRenderingContext2D, text: string, x: number, y: number, ink: string): void {
    ctx.font = "600 12px system-ui, sans-serif";
    ctx.fillStyle = ink;
    ctx.textAlign = "center";
    ctx.fillText(text, x, y);
    ctx.textAlign = "left";
  }

  /** A picture filling its cell, cut about its middle where the shapes differ; its blocks stay sharp when they are larger than a pixel. */
  private picture(ctx: CanvasRenderingContext2D, image: HTMLCanvasElement, b: Box, alpha: number): void {
    const side = Math.min(image.width / b.w, image.height / b.h);
    const [w, h] = [b.w * side, b.h * side];
    ctx.globalAlpha = alpha;
    ctx.imageSmoothingEnabled = side > ctx.getTransform().a;
    ctx.drawImage(image, (image.width - w) / 2, (image.height - h) / 2, w, h, b.x, b.y, b.w, b.h);
    ctx.globalAlpha = 1;
  }

  /** A server that is back sends one ring out over its neighbours. */
  private rings(ctx: CanvasRenderingContext2D, p: FieldPaint, now: number): void {
    if (this.flashes.size === 0 || this.flashes.size > RINGS_MAX) return;
    p.cells.forEach((c, i) => {
      const at = this.flashes.get(c.n);
      if (at === undefined) return;
      const k = (now - at) / FLASH_MS;
      const b = cellBox(p.layout, i);
      const grow = Math.min(p.layout.cellW, p.layout.cellH) * 1.2 * (1 - (1 - k) ** 3);
      ctx.strokeStyle = `rgba(255,255,255,${(0.8 * (1 - k)).toFixed(3)})`;
      ctx.lineWidth = 2;
      ctx.strokeRect(b.x - grow, b.y - grow, b.w + 2 * grow, b.h + 2 * grow);
    });
  }

  /** The fork's line, `k` (0 to 1) of the way through its time: it runs to the copy, then fades. */
  private line(ctx: CanvasRenderingContext2D, p: FieldPaint, fork: { from: number; to: number }, k: number): void {
    const [a, b] = [fork.from, fork.to].map((n) => {
      const i = p.cells.findIndex((c) => c.n === n);
      return i < 0 ? null : cellBox(p.layout, i);
    });
    if (!a || !b) return;
    const cell = Math.min(p.layout.cellW, p.layout.cellH);
    const from = { x: a.x + a.w / 2, y: a.y + a.h / 2 };
    const to = { x: b.x + b.w / 2, y: b.y + b.h / 2 };
    const run = Math.min(1, k / 0.25);
    const end = { x: from.x + (to.x - from.x) * run, y: from.y + (to.y - from.y) * run };
    ctx.globalAlpha = p.reducedMotion ? 1 : Math.min(1, (1 - k) / 0.4);
    ctx.strokeStyle = ctx.fillStyle = "#ffed8c";
    ctx.lineWidth = Math.max(2, cell * 0.08);
    ctx.lineCap = "round";
    ctx.beginPath();
    ctx.moveTo(from.x, from.y);
    ctx.lineTo(end.x, end.y);
    ctx.stroke();
    ctx.beginPath();
    ctx.arc(end.x, end.y, Math.max(3, cell * 0.16), 0, Math.PI * 2);
    ctx.fill();
    ctx.strokeRect(a.x + 1, a.y + 1, a.w - 2, a.h - 2);
    ctx.globalAlpha = 1;
  }
}
