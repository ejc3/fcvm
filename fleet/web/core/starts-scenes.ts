// Deterministic 40x25 Solari split-flap scenes and frame delta calculator.
// Pure TypeScript: shared by the UI preview/paint controls and the mock/live coordinator.

import { BOARD_COLS, BOARD_ROWS, BOARD_TILES, type StartsSubMode } from "./starts-proto.ts";

export interface SplitFlapSceneInfo {
  id: number;
  key: string;
  label: string;
  description: string;
  /** Target frame advance rate in Hz (each changed tile launches one real microVM). */
  fps: number;
  /** The scene's song, or null: what the audio engine plays and whether the page offers Music. */
  music: SceneMusic | null;
  /** Every flap differs from the step before, so the host never waits between steps. */
  everyFlap?: boolean;
}

export interface SceneMusic {
  url: string;
  /**
   * Seconds the song loops after, a whole number of the host's 500 ms beats. The file holds a
   * little of its own start again past this, so its duration is not the loop's length.
   */
  loopSec: number;
}

/**
 * The scenes a host holds for the beat when its `sync_reply` does not say (`beat_scenes`): what
 * hosts from before that field do.
 */
export const BEAT_SCENES_UNSAID: readonly number[] = [1, 3];

/**
 * The board a Starts host starts with and returns to for a viewer who arrives alone, and what the
 * page shows before its first keyframe: Show, on the New Year scene. `DEFAULT_BOARD` in
 * src/fleet/starts.rs is the same (core/test/starts-default.test.ts).
 */
export const DEFAULT_BOARD: { readonly mode: StartsSubMode; readonly sceneId: number } = { mode: "show", sceneId: 6 };

/**
 * The scenes (ids below this) a host draws when its `sync_reply` does not say how many it has
 * (fleet/PROTOCOL.md, "Starts mode").
 */
export const UNSTATED_SCENE_COUNT = 5;

/** The scene in which every flap changes at every step. */
export const FULL_BOARD_SCENE = 5;

/** The countdown to midnight. */
export const NEW_YEAR_SCENE = 6;


export const SHOW_SCENES: readonly SplitFlapSceneInfo[] = [
  {
    id: 0,
    key: "departures",
    label: "Departures",
    description: "Grand Central split-flap departure schedule with live status flips",
    fps: 4,
    music: null,
  },
  {
    id: 1,
    key: "christmas",
    label: "Christmas",
    description: "Twinkling Christmas tree and drifting snow. With Music on, the flaps flip on the beat",
    fps: 6,
    music: { url: "/audio/starts-holiday.mp3", loopSec: 16 },
  },
  {
    id: 2,
    key: "firecracker",
    label: "Firecracker",
    description: "Animated Firecracker flame emblem driven by microVM launches",
    fps: 6,
    music: { url: "/audio/starts-firecracker.mp3", loopSec: 32 },
  },
  {
    id: 3,
    key: "fireworks",
    label: "Fireworks",
    description: "Expanding radial starbursts erupting across 1,000 microVM flaps",
    fps: 6,
    music: { url: "/audio/starts-fireworks.mp3", loopSec: 32 },
  },
  {
    id: 4,
    key: "paint",
    label: "Paint",
    description: "Click or drag any tile to launch a VM that flips that pixel",
    fps: 0,
    music: null,
  },
  {
    id: 5,
    key: "full",
    label: "Full board",
    description: "Every flap changes, so every flap starts a microVM, as fast as the machine can",
    fps: 1,
    music: null,
    everyFlap: true,
  },
  {
    id: 6,
    key: "new-year",
    label: "New Year",
    description: "A countdown from ten to the new year, then fireworks. With Music on, it ticks with the numbers and plays Auld Lang Syne",
    fps: 5,
    music: { url: "/audio/starts-new-year.mp3", loopSec: 32 },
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

const DEPARTURE_ROWS: readonly {
  track: string;
  dest: string;
  dep: string;
  status: string;
  color: [number, number, number];
}[] = [
  { track: "01", dest: "MILANO CENTRALE   ", dep: "08:15", status: "ON TIME ", color: [46, 196, 134] },
  { track: "02", dest: "ZURICH HB         ", dep: "08:22", status: "BOARDING", color: [245, 166, 35] },
  { track: "03", dest: "PARIS GARE DE LYON", dep: "08:30", status: "VERIFIED", color: [124, 196, 255] },
  { track: "04", dest: "TOKYO SHINJUKU    ", dep: "08:45", status: "EXPRESS ", color: [250, 215, 68] },
  { track: "05", dest: "LONDON ST PANCRAS ", dep: "09:00", status: "ON TIME ", color: [46, 196, 134] },
  { track: "06", dest: "NEW YORK GRAND CTL", dep: "09:12", status: "BOARDING", color: [245, 166, 35] },
  { track: "07", dest: "VIENNA HBF        ", dep: "09:25", status: "PONG OK ", color: [124, 196, 255] },
  { track: "08", dest: "SEATTLE KING ST   ", dep: "09:40", status: "VERIFIED", color: [46, 196, 134] },
];

interface Burst {
  x: number;
  y: number;
  phase: number;
  color: readonly [number, number, number];
}

/** Steps from one launch of a burst to its next. It has burnt out by step 15. */
const BURST_STEPS = 18;

const FIREWORKS: readonly Burst[] = [
  { x: 10, y: 7, phase: 0, color: [245, 82, 86] },
  { x: 29, y: 6, phase: 4, color: [124, 196, 255] },
  { x: 20, y: 10, phase: 8, color: [250, 215, 68] },
  { x: 13, y: 13, phase: 12, color: [64, 214, 152] },
  { x: 28, y: 13, phase: 15, color: [224, 118, 242] },
];

/** Burst `b`, `age` steps after its launch: a streak up from the ground, then the ring. */
function drawBurst(buf: Uint8Array, b: Burst, age: number): void {
  if (age < 4) {
    const frac = (age + 1) / 4;
    const ry = Math.round(22 - (22 - b.y) * frac);
    setCell(buf, b.x, ry, 255, 236, 170, 124); // '|'
    setCell(buf, b.x, ry + 1, 148, 112, 64, 46); // '.'
  } else if (age < 15) {
    const bAge = age - 4;
    const rad = 1.2 + bAge * 0.85;
    const droop = bAge * bAge * 0.045;
    const fade = Math.max(0.22, 1 - bAge / 11.5);
    const rays = bAge < 6 ? 14 : 12;
    const [cr, cg, cb] = b.color;
    const glyph = bAge < 3 ? 42 : bAge < 7 ? 43 : 46;
    for (let k = 0; k < rays; k++) {
      const ang = (k / rays) * Math.PI * 2 + bAge * 0.04;
      const px = Math.round(b.x + Math.cos(ang) * rad * 1.28);
      const py = Math.round(b.y + Math.sin(ang) * rad * 0.82 + droop);
      setCell(buf, px, py, Math.round(cr * fade), Math.round(cg * fade), Math.round(cb * fade), glyph);
    }
    if (bAge < 2) {
      setCell(buf, b.x, b.y, 255, 252, 224, 42);
    }
  }
}

/** Render deterministic frame `step` of scene `sceneId` into a fresh `40 * 25 * 4` buffer. */
export function renderSceneFrame(sceneId: number, step: number): Uint8Array {
  const buf = new Uint8Array(BOARD_TILES * 4);
  if (sceneId === FULL_BOARD_SCENE) {
    renderFullBoard(buf, step);
    return buf;
  }

  if (sceneId === 0) {
    // Solari Train Departures board (dark physical split-flap cards, aligned columns)
    fillBoard(buf, 18, 20, 25, 32);
    for (let x = 0; x < BOARD_COLS; x++) {
      setCell(buf, x, 1, 28, 33, 42, 32);
      setCell(buf, x, 2, 24, 28, 36, 32);
      setCell(buf, x, 3, 38, 44, 56, 32);
    }
    writeText(buf, 1, 1, "FCVM GRAND CENTRAL    MICROVM BOARD   ", 36, 44, 58);
    writeText(buf, 1, 2, "TRK DESTINATION        DEP   STATUS   ", 245, 166, 35);

    const scroll = Math.floor(step / 6) % DEPARTURE_ROWS.length;
    for (let i = 0; i < 6; i++) {
      const y = 5 + i * 3;
      const row = DEPARTURE_ROWS[(i + scroll) % DEPARTURE_ROWS.length]!;
      const pulse = ((step + i) % 4) === 0 && row.status === "BOARDING";
      const [cr, cg, cb] = row.color;
      for (let x = 1; x < 39; x++) {
        setCell(buf, x, y, 26, 30, 38, 32);
      }
      writeText(buf, 1, y, row.track, 245, 166, 35);
      writeText(buf, 5, y, row.dest, 34, 39, 48);
      writeText(buf, 24, y, row.dep, 42, 48, 60);
      writeText(buf, 30, y, row.status, pulse ? 250 : cr, pulse ? 215 : cg, pulse ? 68 : cb);
    }
    const ticker = "   EVERY FLAP FLIP IS ONE FIRECRACKER MICROVM * PING VERIFIED BEFORE REVEAL * TAP ANY CARD TO INSPECT   ";
    const tOff = step % ticker.length;
    const doubled = ticker + ticker;
    writeText(buf, 0, 23, doubled.slice(tOff, tOff + BOARD_COLS), 34, 42, 56);
    return buf;
  }

  if (sceneId === 1) {
    // Christmas Tree: tiered evergreen + gold star + ornaments + twilight snowbank
    fillBoard(buf, 10, 16, 30, 32);
    for (let y = 22; y < BOARD_ROWS; y++) {
      const [sr, sg, sb] =
        y === 22 ? [182, 200, 224] : y === 23 ? [156, 176, 204] : [132, 152, 182];
      for (let x = 0; x < BOARD_COLS; x++) {
        setCell(buf, x, y, sr, sg, sb, 32);
      }
    }
    const starGlow = (step % 2) === 0 ? 255 : 232;
    setCell(buf, 19, 1, starGlow, 232, 118, 42); // '*'
    setCell(buf, 20, 1, starGlow, 232, 118, 42);
    setCell(buf, 19, 2, 250, 215, 68, 43); // '+'
    setCell(buf, 20, 2, 250, 215, 68, 43);
    // 3-tier sculpted evergreen silhouette (rows 3..18)
    for (let row = 0; row < 16; row++) {
      const y = 3 + row;
      const halfW =
        row < 5
          ? 1 + row
          : row < 10
            ? 3 + Math.floor(((row - 5) * 6) / 5)
            : 5 + Math.floor(((row - 10) * 6) / 5);
      for (let dx = -halfW; dx <= halfW; dx++) {
        const x = 19 + dx;
        const isEdge = Math.abs(dx) === halfW;
        const g = isEdge ? 136 : 94 + ((row * 5 + Math.abs(dx) * 7) % 34);
        setCell(buf, x, y, 18, g, 52, 32);
      }
    }
    // Tree trunk
    for (let y = 19; y < 22; y++) {
      setCell(buf, 18, y, 116, 68, 38, 32);
      setCell(buf, 19, y, 138, 82, 46, 32);
      setCell(buf, 20, y, 138, 82, 46, 32);
      setCell(buf, 21, y, 116, 68, 38, 32);
    }
    // Gift boxes under the tree
    for (let x = 12; x <= 15; x++) {
      setCell(buf, x, 20, 218, 62, 64, 32);
      setCell(buf, x, 21, 218, 62, 64, 32);
    }
    setCell(buf, 13, 20, 250, 215, 68, 32);
    setCell(buf, 13, 21, 250, 215, 68, 32);
    for (let x = 24; x <= 27; x++) {
      setCell(buf, x, 20, 56, 138, 212, 32);
      setCell(buf, x, 21, 56, 138, 212, 32);
    }
    setCell(buf, 25, 20, 250, 215, 68, 32);
    setCell(buf, 25, 21, 250, 215, 68, 32);
    // Twinkling ornaments across all three tiers
    const ornamentCols: readonly [number, number, number][] = [
      [235, 75, 65],
      [250, 215, 68],
      [124, 196, 255],
      [232, 112, 198],
    ];
    for (let i = 0; i < 22; i++) {
      const row = 2 + ((i * 5) % 13);
      const halfW =
        row < 5
          ? Math.max(1, row)
          : row < 10
            ? 2 + Math.floor(((row - 5) * 5) / 5)
            : 4 + Math.floor(((row - 10) * 5) / 5);
      const dx = (hash32(i * 31 + 7) % (halfW * 2 + 1)) - halfW;
      const x = 19 + dx;
      const y = 3 + row;
      const lit = ((step + i) % 3) !== 0;
      const [r, g, b] = ornamentCols[(i + Math.floor(step / 2)) % ornamentCols.length]!;
      if (lit) {
        setCell(buf, x, y, r, g, b, 79); // 'O'
      }
    }
    // Falling snowflakes outside the tree silhouette
    for (let f = 0; f < 34; f++) {
      const h = hash32(f * 97 + 13);
      const x = (h + Math.floor(step / 2) * ((f % 3) - 1) + BOARD_COLS * 4) % BOARD_COLS;
      const y = ((h >>> 8) + step) % 22;
      const off = (y * BOARD_COLS + x) * 4;
      if (buf[off + 1]! < 72) {
        setCell(buf, x, y, 206, 224, 248, 42);
      }
    }
    writeText(buf, 10, 23, "HOLIDAY MICROVM SHOW", 24, 34, 52);
    return buf;
  }

  if (sceneId === 2) {
    // Firecracker: sculpted tapering teardrop flame + rising embers
    fillBoard(buf, 14, 13, 18, 32);
    const cx = 19.5;
    const baseY = 19.5;
    const tipY = 2.0;
    for (let y = 2; y < 21; y++) {
      const t = Math.max(0, Math.min(1, (baseY - y) / (baseY - tipY)));
      const sway = Math.sin(step * 0.72 + t * 4.2) * (2.2 * t * t);
      const bulb = Math.sin(Math.pow(t, 0.7) * Math.PI);
      const envelope = Math.pow(1 - t, 0.95) * (0.28 + 1.12 * bulb);
      const halfW = 8.4 * envelope;
      for (let x = 0; x < BOARD_COLS; x++) {
        const dx = Math.abs(x - (cx + sway));
        if (dx <= halfW && halfW > 0.25) {
          const norm = dx / Math.max(0.25, halfW);
          const heat = (1 - norm * norm) * (1 - t * 0.52);
          if (heat > 0.56 && t < 0.58) {
            setCell(buf, x, y, 255, 244, 178, 32);
          } else if (heat > 0.28) {
            setCell(buf, x, y, 248, 152, 34, 32);
          } else {
            setCell(buf, x, y, 214, 54, 34, 32);
          }
        }
      }
    }
    for (let s = 0; s < 18; s++) {
      const h = hash32(s * 53 + 19);
      const sx = 7 + (h % 26);
      const sy = (19 - ((step + (h >>> 6)) % 18) + 19) % 19;
      const off = (sy * BOARD_COLS + sx) * 4;
      if (buf[off]! < 120) {
        const bright = ((step + s) % 2) === 0;
        setCell(buf, sx, sy, 255, bright ? 224 : 158, bright ? 112 : 44, bright ? 43 : 46);
      }
    }
    writeText(buf, 10, 23, "FIRECRACKER MICROVMS", 36, 26, 22);
    return buf;
  }

  if (sceneId === 3) {
    // Fireworks: choreographed launch trail -> burst ring -> drooping fading embers
    fillBoard(buf, 9, 11, 22, 32);
    for (let x = 0; x < BOARD_COLS; x++) {
      const h = hash32(x * 17 + 3) % 3;
      for (let y = 24 - h; y < 25; y++) {
        setCell(buf, x, y, 16, 19, 28, 32);
      }
    }
    for (const b of FIREWORKS) drawBurst(buf, b, (step + b.phase) % BURST_STEPS);
    return buf;
  }

  if (sceneId === NEW_YEAR_SCENE) {
    renderNewYear(buf, step);
    return buf;
  }

  // Scene 4: Paint (clean charcoal board; prompt lives outside canvas)
  fillBoard(buf, 22, 25, 31, 32);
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

// The Full board: fleet/starts/src/scenes.rs, in the same integers.

/** Its colours, one every 128 units of phase, all light enough for dark ink. */
const WAVE_STOPS: readonly (readonly [number, number, number])[] = [
  [60, 195, 190],
  [85, 178, 235],
  [140, 158, 245],
  [195, 145, 230],
  [232, 138, 182],
  [242, 148, 120],
  [228, 176, 82],
  [152, 192, 106],
];
/** Its glyphs, by band. Even and odd steps use two sets with nothing in common. */
const WAVE_GLYPHS = ["-=+*#*+=", "~:x%@%x:"] as const;

/** A sine in integers: 1024 units to a turn and to the amplitude. */
function wave(phase: number): number {
  const p = phase & 1023;
  const half = p & 511;
  const v = (half * (512 - half)) >> 6;
  return p < 512 ? v : -v;
}

/**
 * Diagonal bands of colour travelling right and down, bent by two crossing waves and lit by a
 * third. The bands move 72 units a step and the two waves shift them by less than 45, so a
 * flap's colour never stands still.
 */
function renderFullBoard(buf: Uint8Array, step: number): void {
  // 2^32 is a multiple of a turn, so wrapping does not jump.
  const t = step & 1023;
  for (let y = 0; y < BOARD_ROWS; y++) {
    for (let x = 0; x < BOARD_COLS; x++) {
      const p =
        (x * 32 +
          y * 16 -
          t * 72 +
          ((wave(x * 23 - y * 41 + t * 37) * 80) >> 10) +
          ((wave(x * 9 + y * 47 - t * 53) * 50) >> 10)) &
        1023;
      const from = WAVE_STOPS[p >> 7]!;
      const to = WAVE_STOPS[((p >> 7) + 1) & 7]!;
      const light = 230 + ((wave(x * 29 - y * 31 - t * 29) * 26) >> 10);
      const mix = (c: 0 | 1 | 2) => ((from[c] + (((to[c] - from[c]) * (p & 127)) >> 7)) * light) >> 8;
      setCell(buf, x, y, mix(0), mix(1), mix(2), WAVE_GLYPHS[step & 1]!.charCodeAt(p >> 7));
    }
  }
}

/** Every flap, in the order the Full board's wave crosses the board. */
export function waveOrder(): number[] {
  const along = (t: number) => 2 * (t % BOARD_COLS) + Math.floor(t / BOARD_COLS);
  return [...Array(BOARD_TILES).keys()].sort((a, b) => along(a) - along(b));
}

// New Year: fleet/starts/src/scenes.rs draws the same.

/** What the scene counts down to and says, the one place to change it next year. */
const NEW_YEAR = { year: "2027", greeting: "HAPPY NEW YEAR" } as const;

/** Steps each number of the countdown stays: a second at the host's fastest, 200 ms a step. */
const COUNT_STEPS = 5;
/** The step at which the countdown is over. */
const MIDNIGHT = 10 * COUNT_STEPS;
/** The steps at the loop's end in which the flaps of the 10 stay sky. */
const TEN_WAITS = 5;
/** The steps of the year and its fireworks after midnight. */
const PARTY_STEPS = 110;

/**
 * How soon a New Year flap is flipped: 0 a number (gold, with nothing written on it), 1 the greeting, 2 the sparkles,
 * which are all a host short of starts may leave out.
 */
export const newYearRank = (r: number, glyph: number): number => (glyph === 32 && r > 200 ? 0 : glyph >= 65 && glyph <= 90 ? 1 : 2);

/** The New Year step a host draws at a clock's time, so that its song, which every page plays by that clock, ticks with the numbers. */
export const newYearStep = (clockMs: number): number => Math.floor(clockMs / 200) % (MIDNIGHT + PARTY_STEPS);

/** Each digit as five rows of three cells, a bit a cell. */
const DIGITS: readonly (readonly number[])[] = [
  [7, 5, 5, 5, 7],
  [2, 6, 2, 2, 7],
  [7, 1, 7, 4, 7],
  [7, 1, 7, 1, 7],
  [5, 5, 7, 1, 1],
  [7, 4, 7, 1, 7],
  [7, 4, 7, 5, 7],
  [7, 1, 1, 1, 1],
  [7, 5, 7, 5, 7],
  [7, 5, 7, 1, 7],
];
/** The digits' gold, by row of the digit. */
const GOLD: readonly (readonly [number, number, number])[] = [
  [255, 240, 176],
  [253, 226, 124],
  [250, 210, 84],
  [245, 188, 60],
  [236, 164, 46],
];

const NIGHT = [9, 11, 26] as const;

/** Fired from four steps before midnight, so that the first ones open on it. */
const NEW_YEAR_BURSTS: readonly Burst[] = [
  { x: 7, y: 5, phase: 0, color: [245, 82, 86] },
  { x: 32, y: 5, phase: 0, color: [124, 196, 255] },
  { x: 20, y: 4, phase: 5, color: [224, 118, 242] },
  { x: 3, y: 14, phase: 7, color: [64, 214, 152] },
  { x: 12, y: 3, phase: 10, color: [250, 150, 70] },
  { x: 36, y: 14, phase: 12, color: [245, 82, 86] },
  { x: 28, y: 3, phase: 14, color: [64, 214, 152] },
];

/**
 * Mark `text` in digits of `scale` flaps a cell, its top left at `left` and `top`: a flap gets
 * 1 plus its row of the digit. `shown` picks the digits.
 */
function markDigits(marks: Uint8Array, text: string, scale: number, left: number, top: number, shown: (digit: number) => boolean): void {
  const pitch = 3 * scale + 2;
  for (let i = 0; i < text.length; i++) {
    const rows = DIGITS[text.charCodeAt(i) - 48]!;
    for (let y = 0; y < 5 * scale; y++) {
      const row = Math.floor(y / scale);
      for (let x = 0; x < 3 * scale; x++) {
        if (shown(i) && ((rows[row]! >> (2 - Math.floor(x / scale))) & 1) === 1) {
          marks[(top + y) * BOARD_COLS + left + i * pitch + x] = row + 1;
        }
      }
    }
  }
}

/** Draw the marked digits, and one flap of sky around them so that nothing changes their shape. */
function drawMarks(buf: Uint8Array, marks: Uint8Array): void {
  const at = (x: number, y: number) => (x < 0 || x >= BOARD_COLS || y < 0 || y >= BOARD_ROWS ? 0 : marks[y * BOARD_COLS + x]!);
  for (let y = 0; y < BOARD_ROWS; y++) {
    for (let x = 0; x < BOARD_COLS; x++) {
      const mark = at(x, y);
      if (mark > 0) {
        setCell(buf, x, y, ...GOLD[mark - 1]!);
      } else if ([-1, 0, 1].some((dy) => at(x - 1, y + dy) + at(x, y + dy) + at(x + 1, y + dy) > 0)) {
        setCell(buf, x, y, ...NIGHT);
      }
    }
  }
}

/**
 * A countdown from 10 under falling glitter, then the year, its greeting and fireworks. Every
 * changed flap is a microVM, and with music on those of a beat share the host's 128 slots. A
 * number replaces the last one in one step, so that it lands on one beat. The 1 of 10 comes a
 * beat ahead, at the loop's end, and its 0 stands where the 9 will. The year comes in two halves.
 * It goes a digit at a step, before that 1, and the greeting two letters at a step.
 * No star twinkles where the 10 will stand in the last second: such a flap would still be in the
 * air, waiting for its beat, when the number needs it. The year has left by then for the same
 * reason.
 */
function renderNewYear(buf: Uint8Array, step: number): void {
  const s = (step >>> 0) % (MIDNIGHT + PARTY_STEPS);
  fillBoard(buf, ...NIGHT);
  // Stars above the greeting.
  for (let i = 0; i < 30; i++) {
    const h = hash32(i * 71 + 5);
    const lit = (s + i) % 8 < 2;
    setCell(buf, h % BOARD_COLS, (h >>> 8) % 19, lit ? 190 : 52, lit ? 200 : 60, lit ? 235 : 96, 46); // '.'
  }
  if (s < MIDNIGHT) {
    for (let i = 0; i < 26; i++) {
      const h = hash32(i * 89 + 17);
      const [r, g, b] = GOLD[i % GOLD.length]!;
      setCell(buf, h % BOARD_COLS, ((h >>> 8) + s) % BOARD_ROWS, r, g, b, i % 2 === 0 ? 42 : 43); // '*' or '+'
    }
  }
  const party = s - MIDNIGHT;
  const fired = party + 4;
  for (const b of NEW_YEAR_BURSTS) {
    const since = fired - b.phase;
    const age = since % BURST_STEPS;
    // One that would still be burning when the countdown starts again is not fired.
    if (since >= 0 && fired - age + 15 <= PARTY_STEPS + 4) drawBurst(buf, b, age);
  }
  if (s >= MIDNIGHT + PARTY_STEPS - TEN_WAITS) {
    const ten = new Uint8Array(BOARD_TILES);
    markDigits(ten, "10", 3, 4, 5, () => true);
    ten.forEach((mark, tile) => {
      if (mark > 0) setCell(buf, tile % BOARD_COLS, Math.floor(tile / BOARD_COLS), ...NIGHT, 32);
    });
  }
  const marks = new Uint8Array(BOARD_TILES);
  const { year, greeting } = NEW_YEAR;
  markDigits(marks, year, 2, 5, 8, (digit) => digit >> 1 <= party && party < PARTY_STEPS - 5 - year.length + digit);
  const number = 10 - Math.floor(s / COUNT_STEPS);
  if (number === 10 || party >= PARTY_STEPS - 2) markDigits(marks, "10", 3, 4, 5, (digit) => digit === 0 || number === 10);
  else if (number > 0) markDigits(marks, String(number), 3, 15, 5, () => true);
  drawMarks(buf, marks);
  const from = (BOARD_COLS - greeting.length) >> 1;
  for (let i = 0; i < greeting.length; i++) {
    const at = i >> 1;
    if (at + 4 <= party && party < PARTY_STEPS - 8 + at && greeting[i] !== " ") {
      setCell(buf, from + i, 21, 250, 236, 196, greeting.charCodeAt(i));
    }
  }
}

/** The id of the scene a link names (`?mode=starts&scene=new-year`), or null for none or an unknown one. */
export function sceneNamed(key: unknown): number | null {
  return SHOW_SCENES.find((s) => s.key === key)?.id ?? null;
}
