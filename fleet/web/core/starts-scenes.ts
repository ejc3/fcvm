// Deterministic 40x25 Solari split-flap scenes and frame delta calculator.
// Pure TypeScript: shared by the UI preview/paint controls and the mock/live coordinator.

import { BOARD_COLS, BOARD_ROWS, BOARD_TILES } from "./starts-proto.ts";

export interface SplitFlapSceneInfo {
  id: number;
  key: string;
  label: string;
  description: string;
  /** Target frame advance rate in Hz (each changed tile launches one real microVM). */
  fps: number;
  hasMusic: boolean;
}

export const SHOW_SCENES: readonly SplitFlapSceneInfo[] = [
  {
    id: 0,
    key: "departures",
    label: "Departures",
    description: "Grand Central split-flap departure schedule with live status flips",
    fps: 4,
    hasMusic: false,
  },
  {
    id: 1,
    key: "christmas",
    label: "Christmas",
    description: "Twinkling Christmas tree and drifting snow synced to holiday beats",
    fps: 6,
    hasMusic: true,
  },
  {
    id: 2,
    key: "firecracker",
    label: "Firecracker",
    description: "Animated Firecracker flame emblem driven by microVM launches",
    fps: 6,
    hasMusic: false,
  },
  {
    id: 3,
    key: "fireworks",
    label: "Fireworks",
    description: "Expanding radial starbursts erupting across 1,000 microVM flaps",
    fps: 6,
    hasMusic: true,
  },
  {
    id: 4,
    key: "paint",
    label: "Paint",
    description: "Click or drag any tile to launch a VM that flips that pixel",
    fps: 0,
    hasMusic: false,
  },
];

export interface RgbColor {
  r: number;
  g: number;
  b: number;
  name: string;
  hex: string;
}

/** Curated high-contrast Solari split-flap palette (used by Remember mode & Show Paint). */
export const FLAP_PALETTE: readonly RgbColor[] = [
  { r: 235, g: 75, b: 65, name: "Signal Red", hex: "#eb4b41" },
  { r: 245, g: 166, b: 35, name: "Departure Amber", hex: "#f5a623" },
  { r: 250, g: 215, b: 68, name: "Solari Gold", hex: "#fad744" },
  { r: 46, g: 196, b: 134, name: "Express Green", hex: "#2ec486" },
  { r: 42, g: 168, b: 224, name: "Track Cyan", hex: "#2aa8e0" },
  { r: 108, g: 118, b: 242, name: "Night Cobalt", hex: "#6c76f2" },
  { r: 218, g: 92, b: 196, name: "Neon Rose", hex: "#da5cc4" },
  { r: 242, g: 242, b: 238, name: "Chalk White", hex: "#f2f2ee" },
];

export interface TileDelta {
  tile: number;
  r: number;
  g: number;
  b: number;
  glyph: number;
}

/** Set one `(x, y)` cell of a `BOARD_TILES * 4` RGBA/RGB+glyph buffer. */
function setCell(buf: Uint8Array, x: number, y: number, r: number, g: number, b: number, glyph = 32): void {
  if (x < 0 || x >= BOARD_COLS || y < 0 || y >= BOARD_ROWS) return;
  const off = (y * BOARD_COLS + x) * 4;
  buf[off] = r;
  buf[off + 1] = g;
  buf[off + 2] = b;
  buf[off + 3] = glyph;
}

function writeText(buf: Uint8Array, x: number, y: number, text: string, r: number, g: number, b: number): void {
  for (let i = 0; i < text.length; i++) {
    const ch = text.charCodeAt(i);
    setCell(buf, x + i, y, r, g, b, ch >= 32 && ch <= 126 ? ch : 32);
  }
}

function fillBoard(buf: Uint8Array, r: number, g: number, b: number, glyph = 32): void {
  for (let i = 0; i < BOARD_TILES; i++) {
    const off = i * 4;
    buf[off] = r;
    buf[off + 1] = g;
    buf[off + 2] = b;
    buf[off + 3] = glyph;
  }
}

/** Deterministic integer hash for snow/twinkle/fireworks (no Math.random). */
function hash32(n: number): number {
  let x = (n | 0) ^ 0x9e3779b9;
  x = Math.imul(x ^ (x >>> 16), 0x85ebca6b);
  x = Math.imul(x ^ (x >>> 13), 0xc2b2ae35);
  return (x ^ (x >>> 16)) >>> 0;
}

const DEPARTURE_ROWS: readonly { track: string; dest: string; status: string; color: [number, number, number] }[] = [
  { track: "01", dest: "MILANO CENTRALE", status: "ON TIME ", color: [46, 196, 134] },
  { track: "02", dest: "ZURICH HB      ", status: "BOARDING", color: [245, 166, 35] },
  { track: "03", dest: "PARIS GARE LYON", status: "37MS P50", color: [42, 168, 224] },
  { track: "04", dest: "TOKYO SHINJUKU ", status: "1000 VM/S", color: [250, 215, 68] },
  { track: "05", dest: "LONDON ST PANCR", status: "VERIFIED", color: [46, 196, 134] },
  { track: "06", dest: "NEW YORK GRAND ", status: "EXPRESS ", color: [235, 75, 65] },
  { track: "07", dest: "VIENNA HAUPTBHF", status: "PONG OK ", color: [42, 168, 224] },
  { track: "08", dest: "SEATTLE KING ST", status: "NONCE OK", color: [218, 92, 196] },
];

/** Render deterministic frame `step` of scene `sceneId` into a fresh `40 * 25 * 4` buffer. */
export function renderSceneFrame(sceneId: number, step: number): Uint8Array {
  const buf = new Uint8Array(BOARD_TILES * 4);
  if (sceneId === 0) {
    // Solari Train Departures board
    fillBoard(buf, 22, 24, 28, 32);
    // Header banner
    for (let x = 0; x < BOARD_COLS; x++) {
      setCell(buf, x, 1, 34, 38, 46, 32);
      setCell(buf, x, 2, 245, 166, 35, 32);
    }
    writeText(buf, 2, 1, "FCVM GRAND CENTRAL  MICROVM DEPARTURES", 248, 232, 185);
    writeText(buf, 2, 2, "TRK  DESTINATION       STATUS   VM/SEC", 20, 22, 26);

    const scroll = Math.floor(step / 6) % DEPARTURE_ROWS.length;
    for (let i = 0; i < 6; i++) {
      const y = 5 + i * 3;
      const row = DEPARTURE_ROWS[(i + scroll) % DEPARTURE_ROWS.length]!;
      const blink = ((step + i) % 4) === 0;
      const [cr, cg, cb] = row.color;
      writeText(buf, 2, y, row.track, 250, 215, 68);
      writeText(buf, 7, y, row.dest, 238, 238, 232);
      writeText(buf, 25, y, row.status, blink ? 255 : cr, blink ? 255 : cg, blink ? 255 : cb);
      const rate = String(996 + ((step * 7 + i * 3) % 9)).padStart(4, " ");
      writeText(buf, 34, y, rate, 46, 196, 134);
    }
    // Animated bottom ticker
    const ticker = "   1000 MICROVMS PER SECOND * EACH FLAP IS A REAL PING-VERIFIED FIRECRACKER VM * ZERO COMMITS/S   ";
    const tOff = step % ticker.length;
    const doubled = ticker + ticker;
    writeText(buf, 0, 23, doubled.slice(tOff, tOff + BOARD_COLS), 245, 166, 35);
    return buf;
  }

  if (sceneId === 1) {
    // Christmas Tree + Twinkling Ornaments + Falling Snow (delta ~100-140 tiles/frame)
    fillBoard(buf, 11, 18, 34, 32);
    // Snowy ground
    for (let y = 22; y < BOARD_ROWS; y++) {
      for (let x = 0; x < BOARD_COLS; x++) {
        const shade = y === 22 ? 225 : 196;
        setCell(buf, x, y, shade, shade + 6, 245, 32);
      }
    }
    // Star topper
    const starGlow = (step % 2) === 0 ? 255 : 235;
    setCell(buf, 19, 2, starGlow, 224, 70, 42); // '*'
    setCell(buf, 20, 2, starGlow, 224, 70, 42);
    setCell(buf, 19, 1, 255, 245, 160, 43);
    setCell(buf, 20, 1, 255, 245, 160, 43);
    // Tree foliage
    for (let row = 0; row < 16; row++) {
      const y = 3 + row;
      const halfW = 1 + Math.floor((row * 10) / 15);
      for (let dx = -halfW; dx <= halfW; dx++) {
        const x = 19 + dx;
        const isEdge = Math.abs(dx) === halfW;
        const g = isEdge ? 148 : 112 + ((row * 3 + Math.abs(dx) * 7) % 36);
        setCell(buf, x, y, 22, g, 58, 32);
      }
    }
    // Tree trunk
    for (let y = 19; y < 22; y++) {
      setCell(buf, 18, y, 128, 76, 42, 32);
      setCell(buf, 19, y, 148, 88, 48, 32);
      setCell(buf, 20, y, 148, 88, 48, 32);
      setCell(buf, 21, y, 128, 76, 42, 32);
    }
    // Gift boxes under the tree
    for (let x = 13; x <= 16; x++) {
      setCell(buf, x, 20, 224, 58, 62, 32);
      setCell(buf, x, 21, 224, 58, 62, 32);
    }
    setCell(buf, 14, 20, 250, 215, 68, 32);
    setCell(buf, 14, 21, 250, 215, 68, 32);
    for (let x = 23; x <= 26; x++) {
      setCell(buf, x, 20, 46, 150, 224, 32);
      setCell(buf, x, 21, 46, 150, 224, 32);
    }
    setCell(buf, 25, 20, 250, 215, 68, 32);
    setCell(buf, 25, 21, 250, 215, 68, 32);
    // Twinkling ornaments across the tree
    const ornamentCols: readonly [number, number, number][] = [
      [245, 62, 62],
      [255, 216, 70],
      [64, 214, 255],
      [240, 96, 214],
    ];
    for (let i = 0; i < 24; i++) {
      const row = 2 + ((i * 5) % 13);
      const halfW = Math.max(1, Math.floor((row * 9) / 15));
      const dx = (hash32(i * 31 + 7) % (halfW * 2 + 1)) - halfW;
      const x = 19 + dx;
      const y = 3 + row;
      const lit = ((step + i) % 3) !== 0;
      const [r, g, b] = ornamentCols[(i + Math.floor(step / 2)) % ornamentCols.length]!;
      if (lit) {
        setCell(buf, x, y, r, g, b, 79); // 'O'
      }
    }
    // Falling snowflakes (strictly outside tree silhouette)
    for (let f = 0; f < 38; f++) {
      const h = hash32(f * 97 + 13);
      const x = (h + Math.floor(step / 2) * ((f % 3) - 1) + BOARD_COLS * 4) % BOARD_COLS;
      const y = ((h >>> 8) + step) % 22;
      const off = (y * BOARD_COLS + x) * 4;
      if (buf[off + 1]! < 80) {
        setCell(buf, x, y, 226, 238, 255, 42);
      }
    }
    writeText(buf, 2, 23, "HOLIDAY VM SHOW", 235, 75, 65);
    writeText(buf, 24, 23, "FCVM 1000 VM/S", 30, 128, 72);
    return buf;
  }

  if (sceneId === 2) {
    // Firecracker flame & sparks
    fillBoard(buf, 16, 14, 18, 32);
    const cx = 19.5;
    const cy = 13.0;
    for (let y = 0; y < BOARD_ROWS; y++) {
      for (let x = 0; x < BOARD_COLS; x++) {
        const dx = (x - cx) * 0.72;
        const dy = y - cy;
        const r = Math.hypot(dx, dy);
        const wave = Math.sin(step * 0.65 + y * 0.45 - Math.abs(dx) * 0.4) * 1.1;
        // Flame teardrop shape
        const flameR = 8.2 - (cy - y) * 0.35 + wave;
        if (y < 21 && y > 2 && r < flameR && dy < 7.2) {
          const core = r / Math.max(1, flameR);
          if (core < 0.36) {
            setCell(buf, x, y, 255, 246, 175, 32);
          } else if (core < 0.68) {
            setCell(buf, x, y, 255, 152, 36, 32);
          } else {
            setCell(buf, x, y, 224, 56, 34, 32);
          }
        }
      }
    }
    // Flying sparks
    for (let s = 0; s < 22; s++) {
      const h = hash32(s * 53 + 19);
      const sx = 8 + (h % 24);
      const sy = (20 - ((step + (h >>> 6)) % 19) + 20) % 20;
      const bright = ((step + s) % 2) === 0;
      setCell(buf, sx, sy, 255, bright ? 228 : 164, bright ? 120 : 48, 43);
    }
    writeText(buf, 11, 22, "FIRECRACKER + FCVM", 255, 214, 102);
    return buf;
  }

  if (sceneId === 3) {
    // Fireworks bursts across night sky
    fillBoard(buf, 10, 12, 24, 32);
    const bursts: readonly { x: number; y: number; phase: number; color: [number, number, number] }[] = [
      { x: 10, y: 8, phase: 0, color: [245, 76, 86] },
      { x: 29, y: 7, phase: 4, color: [62, 198, 255] },
      { x: 20, y: 12, phase: 8, color: [255, 214, 64] },
      { x: 14, y: 16, phase: 11, color: [68, 224, 148] },
      { x: 28, y: 15, phase: 14, color: [228, 108, 245] },
    ];
    for (const b of bursts) {
      const age = (step + b.phase) % 16;
      if (age < 11) {
        const rad = 1 + age * 0.9;
        const fade = Math.max(0.25, 1 - age / 12);
        const [cr, cg, cb] = b.color;
        for (let k = 0; k < 16; k++) {
          const ang = (k / 16) * Math.PI * 2 + (age * 0.05);
          const px = Math.round(b.x + Math.cos(ang) * rad * 1.25);
          const py = Math.round(b.y + Math.sin(ang) * rad * 0.85);
          setCell(
            buf,
            px,
            py,
            Math.round(cr * fade),
            Math.round(cg * fade),
            Math.round(cb * fade),
            age < 4 ? 42 : 46,
          );
        }
        if (age < 3) {
          setCell(buf, b.x, b.y, 255, 255, 230, 42);
        }
      }
    }
    return buf;
  }

  // Scene 4: Paint (clean dark charcoal board)
  fillBoard(buf, 24, 26, 31, 32);
  writeText(buf, 7, 11, "CLICK OR DRAG TO FLIP VMs", 110, 118, 134);
  return buf;
}

/** Return only the tiles whose `(r, g, b, glyph)` changed between `prev` and `next`. */
export function diffBoardFrames(prev: Uint8Array, next: Uint8Array): TileDelta[] {
  const deltas: TileDelta[] = [];
  for (let tile = 0; tile < BOARD_TILES; tile++) {
    const o = tile * 4;
    if (
      prev[o] !== next[o] ||
      prev[o + 1] !== next[o + 1] ||
      prev[o + 2] !== next[o + 2] ||
      prev[o + 3] !== next[o + 3]
    ) {
      deltas.push({
        tile,
        r: next[o]!,
        g: next[o + 1]!,
        b: next[o + 2]!,
        glyph: next[o + 3]!,
      });
    }
  }
  return deltas;
}

/** Tile indices for the 6x6 (36-tile) centered stateful sub-board in Mode 2 (`Remember`). */
export const REMEMBER_COLS = 6;
export const REMEMBER_ROWS = 6;
export const REMEMBER_COUNT = REMEMBER_COLS * REMEMBER_ROWS;

export function rememberTileIndex(lineageIdx: number): number {
  const row = Math.floor(lineageIdx / REMEMBER_COLS);
  const col = lineageIdx % REMEMBER_COLS;
  // Center 6x6 within 40x25, spaced by 2 columns x 2 rows so each stateful flap is prominent.
  const bx = 14 + col * 2;
  const by = 6 + row * 2;
  return by * BOARD_COLS + bx;
}
