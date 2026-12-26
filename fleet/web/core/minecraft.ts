// Minecraft mode (`?mode=minecraft`): Pumpkin servers, each a tile the page draws itself from the
// tile's view socket (PROTOCOL.md, "Minecraft tile"), and the take-over panel of the one server
// this viewer holds. Pure: the page measures the stage, passes the time in, feeds the view
// sockets' messages through the parsers below and draws what comes back: in 3D where the browser
// has WebGL2 (minecraft3d.ts), else as a flat map. The colours and the textures
// (minecraft-textures.ts) are ours: no texture, sound or other asset of the game.

import { decodeBlocks, decodeColumn, recode, sameBlocks, type BlockTable, type Runs } from "./minecraft-blocks.ts";
import { landingView, type LandingView } from "./landing.ts";
import type { Box } from "./layout.ts";
import * as fmt from "./format.ts";
import { serverNow } from "./clock.ts";
import { ProtocolError, sameViewer, type Minecraft, type MinecraftTile } from "./protocol.ts";
import type { ClientState, Notice } from "./store.ts";
import { CHECK_TILE, darkTile, noVideo, type NoVideo } from "./novideo.ts";
import { streamUrl } from "./net.ts";
import { openedArea, tenths } from "./phones.ts";
import { noneListedText, sleepView, verifyView, type SleepView } from "./view.ts";
import { hundredthsText, layoutCaptioned, medianMs, WINDOWS_TILE_GAP, type CaptionSizes } from "./windows.ts";
import {
  FIELD_TILES,
  fieldCells,
  fieldKeyOfSlot,
  fieldHeadline,
  fieldLayout,
  PIN_MS,
  resetWave,
  stepSample,
  unreported,
  type FieldCell,
  type FieldHeadline,
  type FieldLayout,
  type FieldStatus,
  type ResetWave,
  type SampleSlot,
  type WaveFrozen,
} from "./minecraft-field.ts";

export const MINECRAFT_TITLE = "Minecraft";
export const NO_MINECRAFT = "This fleet runs no Minecraft servers.";

/** The port Java Edition players connect to. */
export const MINECRAFT_JOIN_PORT = 25565;

/** Room under a tile for its slot, ticks per second and time to first chunk; a compact caption takes two lines. Its buttons are over the picture. */
export const MINECRAFT_CAPTIONS: CaptionSizes = { full: 30, narrow: 30, compact: 42, fullMinW: 230 };
/** The narrowest tile Reset, Fork and Take over fit whole in, in a small tile's style (42, 36 and 65 px, two gaps of 3, 8 of padding). A narrower tile draws none: its picture opens the server, which has them. */
export const MC_ACTIONS_MIN_W = 160;
/**
 * A compact caption has two lines: the slot and ticks per second on the first, Up in on the
 * second. The slot is 12 px IBM Plex Mono (7.2 px a character), the ticks 48 px ("20.0 TPS"),
 * 8 px between. A wall tile whose caption is narrower than that first line leaves Up in out: it
 * would be a third line, cut off. The server opened from the tile says it.
 */
export function upInFits(slot: string, captionW: number): boolean {
  return captionW >= Math.ceil(slot.length * 7.2 + 8 + 48);
}

// ---- materials and colours ----------------------------------------------------------------

/** The tile's materials, by index (fleet/minecraft/src/palette.rs, `MATERIALS`). */
export const MATERIALS = [
  "unknown", "water", "grass", "dirt", "sand", "stone", "gravel", "snow", "ice", "wood",
  "leaves", "lava", "clay", "plant", "planks", "brick", "glass", "path", "mud", "deepslate",
  "netherrack", "red_sand", "flower", "crop", "metal", "glow", "obsidian", "terracotta",
  "moss", "mushroom", "farmland", "cobblestone",
  "white", "orange", "magenta", "light_blue", "yellow", "lime", "pink", "gray",
  "light_gray", "cyan", "purple", "blue", "brown", "green", "red", "black",
] as const;

/** One colour per material for the flat maps, in the order of `MATERIALS`: our own choice, read from no game file. */
export const MATERIAL_COLORS: readonly string[] = [
  "#1b2027", // unknown
  "#3a6fd0", // water
  "#5f9e3b", // grass
  "#8a5d3b", // dirt
  "#dccb8f", // sand
  "#8b8e92", // stone
  "#9c958b", // gravel
  "#f2f5f7", // snow
  "#a9d1f1", // ice
  "#6b4a2b", // wood
  "#2f6e2a", // leaves
  "#e2561c", // lava
  "#a2a7b5", // clay
  "#78b24c", // plant
  "#b58b52", // planks
  "#9c4a3c", // brick
  "#c8e6ee", // glass
  "#b39a5c", // path
  "#4e3f36", // mud
  "#4b4b53", // deepslate
  "#7a2e2e", // netherrack
  "#c4682d", // red_sand
  "#e3b23c", // flower
  "#c9b545", // crop
  "#c0c4c9", // metal
  "#f7e08a", // glow
  "#241b33", // obsidian
  "#a05a3e", // terracotta
  "#5a7a2e", // moss
  "#7a5a6e", // mushroom
  "#5b3d24", // farmland
  "#77797c", // cobblestone
  "#f4f4f4", // white
  "#f08a1d", // orange
  "#c34fc0", // magenta
  "#46b6e6", // light_blue
  "#f7d23a", // yellow
  "#7fcc2a", // lime
  "#f39bb8", // pink
  "#4a4f56", // gray
  "#9fa2a7", // light_gray
  "#179aa0", // cyan
  "#7c35b1", // purple
  "#3b44a8", // blue
  "#7a4f2c", // brown
  "#556e1f", // green
  "#b8302a", // red
  "#1c1c21", // black
];

/**
 * The blocks the 3D view draws apart from the materials, named as a tile names them (`EXTRA` in
 * fleet/minecraft/src/blocks.rs): a fence is not a cube, and two kinds of tree stand side by side.
 */
export const EXTRA_BLOCKS = ["birch_log", "spruce_log", "birch_leaves", "spruce_leaves", "birch_planks", "spruce_planks", "stone_bricks", "bookshelf", "workbench", "furnace", "chest", "fence", "door", "pane", "torch"] as const;
/** Every block the 3D view draws. A block's code is its place here plus one; code 0 is air. */
export const BLOCKS = [...MATERIALS, ...EXTRA_BLOCKS] as const;

/** The page behind the tiles, and a column the tile has not read yet. */
export const MC_BACKGROUND = "#06080b";
export const MC_UNKNOWN = "#11151a";

/** The wool each bot builds with, by bot number (fleet/minecraft/src/bots.rs, `COLORS`). */
export const BOT_DYES = ["red", "blue", "yellow", "lime", "magenta", "orange", "cyan", "purple"] as const;

const WATER = 1;

function rgbOf(hex: string): [number, number, number] {
  const v = Number.parseInt(hex.slice(1), 16);
  return [(v >> 16) & 255, (v >> 8) & 255, v & 255];
}

const MATERIAL_RGB = MATERIAL_COLORS.map(rgbOf);
const UNKNOWN_RGB = rgbOf(MC_UNKNOWN);

/** The colour of the bot named `name` by its number in the hello's `bot_names`, or white for a person. */
export function playerColor(p: { name: string; bot: boolean }, botNames: readonly string[]): string {
  if (!p.bot) return "#ffffff";
  const i = botNames.indexOf(p.name);
  const dye = BOT_DYES[(i < 0 ? 0 : i) % BOT_DYES.length]!;
  return MATERIAL_COLORS[MATERIALS.indexOf(dye)]!;
}

/**
 * Our material index for each of the tile's (by name): the tile's list is in our order today,
 * and a name we do not know is drawn as unknown rather than as whatever sits at its index.
 */
export function remapOf(materials: readonly string[]): Uint8Array {
  const out = new Uint8Array(256);
  materials.forEach((m, i) => {
    if (i < 256) out[i] = Math.max(0, MATERIALS.indexOf(m as (typeof MATERIALS)[number]));
  });
  return out;
}

/** Our block code for each of the tile's, by the names in its hello's `blocks`; a block we do not know is drawn as unknown, and air is air. */
export function blockCodes(names: readonly string[]): Uint8Array {
  const out = new Uint8Array(256).fill(1 + BLOCKS.indexOf("unknown"));
  out[0] = 0;
  names.slice(0, 255).forEach((name, i) => {
    const k = BLOCKS.indexOf(name as (typeof BLOCKS)[number]);
    if (k >= 0) out[i + 1] = k + 1;
  });
  return out;
}

// ---- the view socket ------------------------------------------------------------------------

/**
 * The largest grid the page takes: a column's place is packed into 16 bits each way, and the
 * whole is the largest region a tile server serves (512 x 512: `--region` in
 * fleet/minecraft/src/main.rs, which a test here reads), so no map a server sends is refused
 * for its size. A rebuild of the 3D geometry is a pass over every column, at most every 200 ms.
 * Measured with node on a shared development host: 4 ms for the tile's 128 x 128, 16 ms for
 * 256 x 256, 66 ms for 512 x 512.
 */
export const MC_MAX_SIDE = 1024;
export const MC_MAX_COLUMNS = 512 * 512;

export interface McRegion {
  x0: number;
  z0: number;
  w: number;
  h: number;
}

export interface McPlayer {
  name: string;
  x: number;
  y: number;
  z: number;
  yaw: number;
  bot: boolean;
  driven: boolean;
}

export type ViewMsg =
  | { type: "hello"; tile: string; generation: number; viewer: string | null; materials: string[]; bots: number; bot_names: string[]; driver: string | null; actions: boolean; blocks: string[] | null }
  | { type: "map"; seq: number; region: McRegion; cells: Uint8Array; ground?: Uint8Array | null; blocks?: BlockTable | null; blocksError?: string }
  | { type: "delta"; seq: number; cells: [number, number, number][]; ground?: [number, number, number][]; blocks?: [number, Runs][] }
  | { type: "status"; t: number; tps: number | null; players: McPlayer[]; drive: { seq: number; moved_at: number } | null; day_time: number | null }
  | { type: "drive_ack"; seq: number; ok: boolean; at: number | null; reason: string | null }
  | { type: "action"; seq: number; action: DriveAction; result: string };

type Obj = Record<string, unknown>;
const isObj = (v: unknown): v is Obj => typeof v === "object" && v !== null && !Array.isArray(v);
const n = (o: Obj, k: string, where: string): number => {
  const v = o[k];
  if (typeof v !== "number" || !Number.isFinite(v)) throw new ProtocolError(`${where}.${k} is not a number`);
  return v;
};
const nOrNull = (o: Obj, k: string, where: string): number | null => (o[k] === null || o[k] === undefined ? null : n(o, k, where));
const s = (o: Obj, k: string, where: string): string => {
  const v = o[k];
  if (typeof v !== "string") throw new ProtocolError(`${where}.${k} is not a string`);
  return v;
};
const sOrNull = (o: Obj, k: string, where: string): string | null => (o[k] === null || o[k] === undefined ? null : s(o, k, where));
const list = (o: Obj, k: string, where: string): unknown[] => {
  const v = o[k];
  if (!Array.isArray(v)) throw new ProtocolError(`${where}.${k} is not an array`);
  return v;
};

const B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_INDEX = (() => {
  const t = new Int16Array(128).fill(-1);
  for (let i = 0; i < B64.length; i++) t[B64.charCodeAt(i)] = i;
  return t;
})();

/** Standard base64 (padding optional) to bytes; anything else is a protocol error. */
export function decodeBase64(text: string, what = "map.cells"): Uint8Array {
  const clean = text.replace(/=+$/, "");
  if (clean.length % 4 === 1) throw new ProtocolError(`${what} is not base64`);
  const out = new Uint8Array(Math.floor((clean.length * 3) / 4));
  let acc = 0;
  let bits = 0;
  let o = 0;
  for (let i = 0; i < clean.length; i++) {
    const c = clean.charCodeAt(i);
    const v = c < 128 ? B64_INDEX[c]! : -1;
    if (v < 0) throw new ProtocolError(`${what} is not base64`);
    acc = (acc << 6) | v;
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      out[o++] = (acc >> bits) & 255;
    }
  }
  return out;
}

function parsePlayer(v: unknown, where: string): McPlayer {
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  return {
    name: s(v, "name", where),
    x: n(v, "x", where),
    y: n(v, "y", where),
    z: n(v, "z", where),
    yaw: n(v, "yaw", where),
    bot: v["bot"] === true,
    driven: v["driven"] === true,
  };
}

/** One text message from a tile's view socket; null for a type this page does not know. */
export function parseViewMsg(text: string): ViewMsg | null {
  let v: unknown;
  try {
    v = JSON.parse(text);
  } catch {
    throw new ProtocolError("view message is not JSON");
  }
  if (!isObj(v)) throw new ProtocolError("view message is not an object");
  switch (v["type"]) {
    case "hello": {
      const w = "hello";
      const names = list(v, "bot_names", w).filter((x): x is string => typeof x === "string");
      return {
        type: "hello",
        tile: s(v, "tile", w),
        generation: n(v, "generation", w),
        viewer: sOrNull(v, "viewer", w),
        materials: list(v, "materials", w).filter((x): x is string => typeof x === "string"),
        bots: n(v, "bots", w),
        bot_names: names,
        driver: sOrNull(v, "driver", w),
        actions: v["actions"] === true,
        // Optional: the names its blocks' codes stand for, on a socket that asked for blocks.
        blocks: Array.isArray(v["blocks"]) ? v["blocks"].map(String) : null,
      };
    }
    case "map": {
      const w = "map";
      const r = v["region"];
      if (!isObj(r)) throw new ProtocolError("map.region is not an object");
      const region = { x0: n(r, "x0", "map.region"), z0: n(r, "z0", "map.region"), w: n(r, "w", "map.region"), h: n(r, "h", "map.region") };
      if (!Number.isInteger(region.w) || !Number.isInteger(region.h) || region.w <= 0 || region.h <= 0 || region.w > MC_MAX_SIDE || region.h > MC_MAX_SIDE || region.w * region.h > MC_MAX_COLUMNS) {
        throw new ProtocolError("map.region is not a grid this page draws");
      }
      const cells = decodeBase64(s(v, "cells", w));
      if (cells.length !== region.w * region.h * 2) throw new ProtocolError(`map.cells holds ${cells.length} bytes, not ${region.w * region.h * 2}`);
      // Optional: the block under each column's leaves, plant or water, in the cells' layout.
      const ground = typeof v["ground"] === "string" ? decodeBase64(v["ground"]) : null;
      if (ground !== null && ground.length !== cells.length) throw new ProtocolError(`map.ground holds ${ground.length} bytes, not ${cells.length}`);
      const map = { type: "map" as const, seq: n(v, "seq", w), region, cells, ground };
      if (typeof v["blocks"] !== "string") return map;
      // Blocks this page cannot read leave it what the cells say: a world, drawn from its top blocks.
      try {
        return { ...map, blocks: decodeBlocks(decodeBase64(v["blocks"], "map.blocks"), region.w * region.h) };
      } catch (e) {
        return { ...map, blocksError: (e as Error).message };
      }
    }
    case "delta": {
      const w = "delta";
      const triples = (k: string) =>
        list(v, k, w).map((c, i) => {
          if (!Array.isArray(c) || c.length !== 3 || c.some((x) => typeof x !== "number" || !Number.isInteger(x) || x < 0) || c[0] >= MC_MAX_COLUMNS) {
            throw new ProtocolError(`delta.${k}[${i}] is not [index, material, height]`);
          }
          return c as [number, number, number];
        });
      const has = (k: string) => v[k] !== undefined && v[k] !== null;
      const blocks = () =>
        list(v, "blocks", w).map((c, i) => {
          try {
            return decodeColumn(c, MC_MAX_COLUMNS);
          } catch (e) {
            throw new ProtocolError(`delta.blocks[${i}] ${(e as Error).message}`);
          }
        });
      return { type: "delta", seq: n(v, "seq", w), cells: triples("cells"), ...(has("ground") ? { ground: triples("ground") } : {}), ...(has("blocks") ? { blocks: blocks() } : {}) };
    }
    case "status": {
      const w = "status";
      const d = v["drive"];
      return {
        type: "status",
        t: n(v, "t", w),
        tps: nOrNull(v, "tps", w),
        players: list(v, "players", w).map((p, i) => parsePlayer(p, `status.players[${i}]`)),
        drive: isObj(d) ? { seq: n(d, "seq", "status.drive"), moved_at: n(d, "moved_at", "status.drive") } : null,
        // Optional: the game's ticks of the day, for the world's sky.
        day_time: nOrNull(v, "day_time", w),
      };
    }
    case "drive_ack": {
      const w = "drive_ack";
      return { type: "drive_ack", seq: n(v, "seq", w), ok: v["ok"] === true, at: nOrNull(v, "at", w), reason: sOrNull(v, "reason", w) };
    }
    case "action": {
      const w = "action";
      return { type: "action", seq: n(v, "seq", w), action: s(v, "action", w) === "dig" ? "dig" : "place", result: s(v, "result", w) };
    }
    default:
      return null;
  }
}

/**
 * The first message a view socket sends: the direct token the coordinator's admission gave this
 * page, as the wall's frame sockets send it; with no admission at all (a local run, where the
 * tile has no admission keys) the viewer the coordinator's hello named. Null: nothing to send,
 * so no socket is opened (a late viewer, or before the hello).
 */
export function viewFirstMessage(s: ClientState): string | null {
  const token = s.admission?.direct?.value ?? null;
  if (token !== null) return JSON.stringify({ admit: token });
  if (s.admission === null && s.you !== null) return JSON.stringify({ viewer: s.you });
  return null;
}

/** A view socket's first message that also asks for the columns' blocks: for the 3D view, whose maps are the larger for it. */
export function askForBlocks(first: string): string {
  return JSON.stringify({ ...(JSON.parse(first) as object), blocks: true });
}

// ---- the world a tile draws ---------------------------------------------------------------

/** A tile's columns as its view socket last described them: two bytes each, material and height. */
export interface McWorld {
  region: McRegion;
  cells: Uint8Array;
  seq: number;
  /** The ground under each column, in the cells' layout, when the tile sends it. */
  ground?: Uint8Array | null;
  /** Each column's blocks from its top block down, in this page's codes, when the tile sends them; `codes` turns the tile's into them. */
  blocks?: { runs: Runs[]; codes: Uint8Array } | null;
}

/**
 * Whether two worlds are the same grid of the same materials (each with its tile's material
 * table as `remapOf` made it): only then do their cells compare column by column.
 */
export function sameGrid(a: McWorld, remapA: Uint8Array | null, b: McWorld, remapB: Uint8Array | null): boolean {
  const r = a.region;
  const q = b.region;
  if (r.x0 !== q.x0 || r.z0 !== q.z0 || r.w !== q.w || r.h !== q.h || a.cells.length !== b.cells.length) return false;
  if (remapA === null || remapB === null) return remapA === remapB;
  return remapA.length === remapB.length && remapA.every((v, i) => v === remapB[i]);
}

/** The world after a `map`: the whole grid, replaced. Its blocks are kept when `codes` (blockCodes) says what the tile's codes stand for. */
export function worldFromMap(m: Extract<ViewMsg, { type: "map" }>, codes: Uint8Array | null = null): McWorld {
  const table = codes === null || !m.blocks ? null : m.blocks.table.map((runs) => recode(runs, codes));
  return {
    region: { ...m.region },
    cells: m.cells.slice(),
    seq: m.seq,
    ground: m.ground?.slice() ?? null,
    blocks: table === null ? null : { runs: Array.from(m.blocks!.of, (k) => table[k]!), codes: codes! },
  };
}

/**
 * Apply a `delta` in place; returns how many changes it made (a column's top block, or the ground or
 * the blocks of a world that holds them), and puts in `columns` those that look different. A delta before any map, or older than what the world holds, changes
 * nothing; an index outside the grid is skipped.
 */
export function applyDelta(world: McWorld | null, d: Extract<ViewMsg, { type: "delta" }>, columns?: Set<number>): number {
  if (world === null || d.seq <= world.seq) return 0;
  world.seq = d.seq;
  const len = world.region.w * world.region.h;
  let changed = 0;
  const b = world.blocks ?? null;
  // a column sent with its blocks is compared before its top block is replaced
  if (b !== null) {
    const tops = new Map(d.cells.map(([i, , h]) => [i, h & 255]));
    for (const [i, sent] of d.blocks ?? []) {
      if (i >= len) continue;
      const runs = recode(sent, b.codes);
      const h = world.cells[i * 2 + 1]!;
      if (!sameBlocks(b.runs[i]!, h, runs, tops.get(i) ?? h)) columns?.add(i);
      b.runs[i] = runs;
      changed++;
    }
  }
  for (const [i, m, h] of d.cells) {
    if (i >= len) continue;
    if (world.cells[i * 2] !== (m & 255) || world.cells[i * 2 + 1] !== (h & 255)) {
      changed++;
      columns?.add(i);
    }
    world.cells[i * 2] = m & 255;
    world.cells[i * 2 + 1] = h & 255;
  }
  const g = world.ground ?? null;
  if (g !== null) {
    for (const [i, m, h] of d.ground ?? []) {
      if (i >= len) continue;
      if (g[i * 2] !== (m & 255) || g[i * 2 + 1] !== (h & 255)) {
        changed++;
        columns?.add(i);
      }
      g[i * 2] = m & 255;
      g[i * 2 + 1] = h & 255;
    }
  }
  return changed;
}

/** Whether what a tile remembers by column index (the columns that just changed) still means the same columns after `next` replaces `old`: only on the same grid. */
export function sameColumns(old: McWorld | null, next: McWorld): boolean {
  return old !== null && sameGrid(old, null, next, null);
}

/** The bots among a status's players: a person who joined is a player and not one of the tile's bots. */
export function botCount(players: readonly { bot: boolean }[]): number {
  return players.filter((p) => p.bot).length;
}

/**
 * The world as pixels, one per column (RGBA, row by row: z then x): its material's colour,
 * lighter the higher it stands, with a little relief from the column to its north (lit from the
 * north-west, as a map is). Water is shaded by height alone. A column the tile has not read yet
 * (material 0, height 0) is `MC_UNKNOWN`.
 */
export function shadeWorld(world: McWorld, remap: Uint8Array | null, out?: Uint8ClampedArray): Uint8ClampedArray {
  const { w, h } = world.region;
  const px = out && out.length === w * h * 4 ? out : new Uint8ClampedArray(w * h * 4);
  const cells = world.cells;
  for (let z = 0; z < h; z++) {
    for (let x = 0; x < w; x++) {
      const i = z * w + x;
      const raw = cells[i * 2]!;
      const height = cells[i * 2 + 1]!;
      const o = i * 4;
      if (raw === 0 && height === 0) {
        px[o] = UNKNOWN_RGB[0];
        px[o + 1] = UNKNOWN_RGB[1];
        px[o + 2] = UNKNOWN_RGB[2];
        px[o + 3] = 255;
        continue;
      }
      const m = remap ? remap[raw]! : raw < MATERIAL_RGB.length ? raw : 0;
      const [r, g, b] = MATERIAL_RGB[m] ?? UNKNOWN_RGB;
      let f = shadeOf(height);
      if (m !== WATER) {
        const north = z > 0 ? cells[(i - w) * 2 + 1]! : height;
        const west = x > 0 ? cells[(i - 1) * 2 + 1]! : height;
        const d = height - (north + west) / 2;
        f += Math.max(-3, Math.min(3, d)) * 0.05;
      }
      px[o] = tone(r, f);
      px[o + 1] = tone(g, f);
      px[o + 2] = tone(b, f);
      px[o + 3] = 255;
    }
  }
  return px;
}

/** The brightness of a column at `height` (`y + 64`): 0.8 at sea level (y = 62), lighter above. */
export function shadeOf(height: number): number {
  return Math.max(0.55, Math.min(1.3, 0.8 + (height - 126) * 0.006));
}

function tone(c: number, f: number): number {
  return f <= 1 ? c * f : c + (255 - c) * (f - 1);
}

export interface McMarker {
  name: string;
  /** Centre, in CSS pixels inside the tile's box. */
  x: number;
  y: number;
  r: number;
  color: string;
  /** The end of the facing tick. */
  tx: number;
  ty: number;
  driven: boolean;
  bot: boolean;
  /** Draw the name: there is room for it. */
  label: boolean;
}

/**
 * Where each player stands on a tile `boxW` x `boxH` CSS pixels drawing `region`: x right, z down
 * (north up). Yaw is the game's (0 faces +z, 90 faces -x), so the facing tick points along
 * (-sin yaw, cos yaw). A player outside the region is not drawn.
 */
export function markersOf(region: McRegion, players: readonly McPlayer[], botNames: readonly string[], boxW: number, boxH: number): McMarker[] {
  const r = Math.max(3, Math.min(9, boxW / 48));
  const label = boxW >= 120;
  const out: McMarker[] = [];
  for (const p of players) {
    const fx = (p.x - region.x0) / region.w;
    const fz = (p.z - region.z0) / region.h;
    if (fx < 0 || fx > 1 || fz < 0 || fz > 1) continue;
    const x = fx * boxW;
    const y = fz * boxH;
    const rad = (p.yaw * Math.PI) / 180;
    const len = r * 2.4;
    out.push({ name: p.name, x, y, r, color: playerColor(p, botNames), tx: x - Math.sin(rad) * len, ty: y + Math.cos(rad) * len, driven: p.driven, bot: p.bot, label });
  }
  return out;
}

/** The bot a take-over drives: the one the status marks driven, else the first bot. */
export function drivenPlayer(players: readonly McPlayer[]): McPlayer | null {
  return players.find((p) => p.driven) ?? players.find((p) => p.bot) ?? null;
}

// ---- driving --------------------------------------------------------------------------------

export const DRIVE_KEYS = ["forward", "back", "left", "right", "jump", "sprint"] as const;
export type DriveKey = (typeof DRIVE_KEYS)[number];
export type DriveAction = "place" | "dig";
/** What a key or an on-screen button does. */
export type DriveInput = DriveKey | "turn_left" | "turn_right" | DriveAction;

export interface DriveMsg {
  type: "drive";
  seq: number;
  keys: DriveKey[];
  yaw: number;
  pitch: number;
  action: DriveAction | null;
}

/** How far from the driven bot a changed column counts as its place or dig (a bot reaches 4.5 blocks). */
export const ACTION_REACH_BLOCKS = 6;
/** The held server's view is drawn at the driving pace until this long after the last key. */
export const ANSWER_MS = 1500;
/** While a key is held the page repeats its message this often; the tile drops keys 1 s after the last. */
export const DRIVE_HEARTBEAT_MS = 250;
/** Never two messages closer than this: 25 a second, under the tile's 30. */
export const DRIVE_MIN_GAP_MS = 40;
/** An arrow key turns the bot this fast. */
export const TURN_DEG_PER_S = 135;
/** A mouse or finger drag turns it this much per CSS pixel. */
export const DRAG_DEG_PER_PX = 0.4;
/** Where the bot looks: down ahead, so place and dig reach the block in front of it. */
export const DRIVE_PITCH = 45;
/** A key with no visible change within this long is not measured. */
export const FIRST_CHANGE_GIVE_UP_MS = 5000;

const CODES: Record<string, DriveInput> = {
  KeyW: "forward",
  KeyS: "back",
  KeyA: "left",
  KeyD: "right",
  Space: "jump",
  ShiftLeft: "sprint",
  ShiftRight: "sprint",
  ArrowLeft: "turn_left",
  ArrowRight: "turn_right",
  KeyE: "place",
  KeyQ: "dig",
};

/** The input a key (`KeyboardEvent.code`) drives, or null. */
export function driveInputOf(code: string): DriveInput | null {
  return CODES[code] ?? null;
}

/** The on-screen buttons of a touch layout, in the order they are drawn (a 3-wide grid). */
export const DRIVE_PAD: readonly { input: DriveInput; label: string }[] = [
  { input: "turn_left", label: "Turn left" },
  { input: "forward", label: "Forward" },
  { input: "turn_right", label: "Turn right" },
  { input: "left", label: "Left" },
  { input: "back", label: "Back" },
  { input: "right", label: "Right" },
  { input: "jump", label: "Jump" },
  { input: "sprint", label: "Sprint" },
  { input: "place", label: "Place" },
  { input: "dig", label: "Dig" },
];

const isKey = (i: DriveInput): i is DriveKey => (DRIVE_KEYS as readonly string[]).includes(i);

/** An angle in (-180, 180]. */
export function wrapYaw(deg: number): number {
  let y = deg % 360;
  if (y > 180) y -= 360;
  if (y <= -180) y += 360;
  return y;
}

/**
 * The keys a take-over holds, turned into drive messages, and the time from each key to the
 * first change it made. The page calls `tick` when `nextAt` says (and right after any input);
 * every time comes in as an argument. A message goes on every change, and every
 * `DRIVE_HEARTBEAT_MS` while anything is held, never closer than `DRIVE_MIN_GAP_MS`; an action
 * goes in a message of its own, in order.
 */
export class Driver {
  private held = new Set<DriveKey>();
  private turn = { left: false, right: false, at: 0 };
  private seq = 0;
  private lastSentAt = Number.NEGATIVE_INFINITY;
  private dirty = false;
  /** How many times a key or button went down. */
  private presses = 0;
  /** Places and digs not yet sent, with when each was pressed and which press it was. */
  private actions: { action: DriveAction; at: number; press: number }[] = [];
  yaw = 0;
  private yawKnown = false;
  /** The driven bot as the last status showed it. */
  private last: McPlayer | null = null;
  private pending: { at: number; kind: "move"; base: McPlayer | null } | { at: number; kind: "action"; seq: number } | null = null;
  private pressedAt = Number.NEGATIVE_INFINITY;
  /** The message that carried the action of the latest press; null when that press was no action, or its action is not sent yet. */
  private answers: number | null = null;
  /** What the latest press's action missed (`missedText`); null once another key goes down. */
  missed: string | null = null;
  /** Key to first visible change, ms, oldest first. */
  readonly samples: number[] = [];

  /** What is held, in the message's order. */
  keys(): DriveKey[] {
    return DRIVE_KEYS.filter((k) => this.held.has(k));
  }

  private active(): boolean {
    return this.held.size > 0 || this.turn.left || this.turn.right;
  }

  /** A key is being timed: another does not restart the clock. */
  private timing(now: number): boolean {
    return this.pending !== null && now - this.pending.at < FIRST_CHANGE_GIVE_UP_MS;
  }

  private measure(input: DriveInput, now: number): void {
    if (this.timing(now) || input === "sprint") return;
    this.pending = { at: now, kind: "move", base: this.last };
  }

  /** A key or button went down. Returns whether it is one the take-over uses. */
  press(input: DriveInput, now: number): boolean {
    this.pressedAt = now;
    this.presses++;
    this.answers = null;
    this.missed = null;
    if (input === "place" || input === "dig") {
      this.actions.push({ action: input, at: now, press: this.presses });
      return true;
    }
    if (input === "turn_left" || input === "turn_right") {
      const side = input === "turn_left" ? "left" : "right";
      if (this.turn[side]) return true;
      this.integrate(now);
      this.turn[side] = true;
      this.turn.at = now;
      this.measure(input, now);
      this.dirty = true;
      return true;
    }
    if (this.held.has(input)) return true;
    this.held.add(input);
    this.measure(input, now);
    this.dirty = true;
    return true;
  }

  /** A key or button came up. A held jump lands, and a turn ends, a moment after: `answering`. */
  release(input: DriveInput, now: number): void {
    if (input === "turn_left" ? this.turn.left : input === "turn_right" ? this.turn.right : isKey(input) && this.held.has(input)) this.pressedAt = now;
    if (input === "turn_left" || input === "turn_right") {
      this.integrate(now);
      this.turn[input === "turn_left" ? "left" : "right"] = false;
      this.dirty = true;
      return;
    }
    if (isKey(input) && this.held.delete(input)) this.dirty = true;
  }

  /** Let go of everything (the window lost focus, the panel closed). */
  releaseAll(now: number): void {
    this.integrate(now);
    if (this.active()) this.dirty = true;
    this.held.clear();
    this.turn.left = false;
    this.turn.right = false;
  }

  /** A drag across the tile: turn by `dx` CSS pixels. */
  drag(dx: number, now: number): void {
    if (dx === 0) return;
    this.pressedAt = now;
    if (this.pending === null) this.measure("turn_right", now);
    this.yaw = wrapYaw(this.yaw + dx * DRAG_DEG_PER_PX);
    this.yawKnown = true;
    this.dirty = true;
  }

  private integrate(now: number): void {
    const dir = (this.turn.right ? 1 : 0) - (this.turn.left ? 1 : 0);
    if (dir !== 0 && now > this.turn.at) {
      this.yaw = wrapYaw(this.yaw + (dir * TURN_DEG_PER_S * (now - this.turn.at)) / 1000);
      this.yawKnown = true;
      this.dirty = true;
    }
    this.turn.at = now;
  }

  /** The message due at `now`, if any. */
  tick(now: number): DriveMsg | null {
    this.integrate(now);
    if (now - this.lastSentAt < DRIVE_MIN_GAP_MS) return null;
    const heartbeat = this.active() && now - this.lastSentAt >= DRIVE_HEARTBEAT_MS;
    if (!this.dirty && this.actions.length === 0 && !heartbeat) return null;
    this.lastSentAt = now;
    this.dirty = false;
    const next = this.actions.shift() ?? null;
    const seq = ++this.seq;
    if (next?.press === this.presses) this.answers = seq;
    // Timed from its press, by the message that carries it.
    if (next !== null && !this.timing(now)) this.pending = { at: next.at, kind: "action", seq };
    return { type: "drive", seq, keys: this.keys(), yaw: Math.round(this.yaw * 10) / 10, pitch: DRIVE_PITCH, action: next?.action ?? null };
  }

  /** Whether the view owes the viewer an answer: a key is held, or one was pressed or let go a moment ago. */
  answering(now: number): boolean {
    return this.active() || now - this.pressedAt < ANSWER_MS;
  }

  /** When `tick` should run next, or null while nothing is held or waiting. */
  nextAt(now: number): number | null {
    const soonest = this.lastSentAt + DRIVE_MIN_GAP_MS;
    if (this.dirty || this.actions.length > 0 || this.turn.left || this.turn.right) return Math.max(now, soonest);
    if (this.held.size > 0) return Math.max(now, this.lastSentAt + DRIVE_HEARTBEAT_MS);
    return null;
  }

  /**
   * A status message arrived at `now`: learn the bot's facing once, and finish a measurement
   * when the bot moved or turned since the key.
   */
  observeStatus(players: readonly McPlayer[], now: number): number | null {
    const p = drivenPlayer(players);
    if (p === null) return null;
    if (!this.yawKnown) {
      this.yaw = wrapYaw(p.yaw);
      this.yawKnown = true;
    }
    this.last = p;
    const m = this.pending;
    if (m === null) return null;
    if (now - m.at > FIRST_CHANGE_GIVE_UP_MS) {
      this.pending = null;
      return null;
    }
    if (m.kind !== "move") return null;
    if (m.base === null) {
      m.base = p;
      return null;
    }
    const b = m.base;
    const moved = Math.hypot(p.x - b.x, p.z - b.z) > 0.05 || Math.abs(p.y - b.y) > 0.05 || Math.abs(wrapYaw(p.yaw - b.yaw)) > 0.5;
    if (!moved) return null;
    return this.finish(now);
  }

  /**
   * A delta arrived at `now`: the first change of a place or a dig when one of its columns is
   * within reach of the driven bot. Another bot's tower elsewhere on the map is not it. Not for a
   * tile that `tells` what each action did (its hello says so): `observeAction` is its word.
   */
  observeDelta(now: number, columns: readonly { x: number; z: number }[], tells: boolean): number | null {
    const m = this.pending;
    if (tells || m === null || m.kind !== "action") return null;
    if (now - m.at > FIRST_CHANGE_GIVE_UP_MS) {
      this.pending = null;
      return null;
    }
    const p = this.last;
    if (p === null) return null;
    const near = columns.some((c) => Math.hypot(c.x + 0.5 - p.x, c.z + 0.5 - p.z) <= ACTION_REACH_BLOCKS);
    return near ? this.finish(now) : null;
  }

  /**
   * What the tile says an action did, at `now`. It follows the delta that shows the change, so a
   * change on the map ends the measurement; anything else ends it with no sample. A refusal can
   * take a second: `missed` is only of the latest press's action.
   */
  observeAction(m: { seq: number; action: DriveAction; result: string }, now: number): number | null {
    if (m.seq === this.answers) this.missed = missedText(m);
    if (this.pending?.kind !== "action" || this.pending.seq !== m.seq) return null;
    if (m.result === "changed") return this.finish(now);
    this.pending = null;
    return null;
  }

  /** The tile's answer to a drive message: a refusal ends the measurement, with no sample. */
  observeAck(ok: boolean): void {
    if (!ok) this.pending = null;
  }

  private finish(now: number): number {
    const ms = Math.max(0, now - this.pending!.at);
    this.pending = null;
    this.samples.push(ms);
    if (this.samples.length > 200) this.samples.shift();
    return ms;
  }
}

/** What the panel says of an action that changed nothing the map shows; null when it did. */
export function missedText(m: { action: DriveAction; result: string }): string | null {
  const dig = m.action === "dig";
  switch (m.result) {
    case "out_of_reach":
      return dig ? "Nothing in reach to break." : "Nothing in reach to place a block on.";
    case "unchanged":
      return dig ? "The block did not break." : "The block was not placed.";
    case "hidden":
      return dig ? "Broke a block the map does not show." : "Placed a block the map does not show.";
    default:
      return null;
  }
}

// ---- refusals -------------------------------------------------------------------------------

const MINECRAFT_INTENTS = new Set(["minecraft_reset", "minecraft_fork", "claim_minecraft", "release_minecraft"]);

/** The newest refusal of a Minecraft intent still on screen, as the reason the coordinator gave. */
export function minecraftNotice(notices: readonly Notice[]): string | null {
  for (let i = notices.length - 1; i >= 0; i--) {
    const x = notices[i]!;
    if (x.kind === "refused" && MINECRAFT_INTENTS.has(x.intent)) return x.reason ?? "The coordinator refused it.";
  }
  return null;
}

// ---- words ----------------------------------------------------------------------------------

/** "mc-3" for the server on slot `mc-3`. */
export function serverName(t: { id: string; slot: string | null }): string {
  return t.slot ?? t.id;
}

const TRANSIENT = new Set(["restoring", "forking", "relaunching", "pending", "requested", "starting", "stopping", "not_reported", "waiting"]);

export function isMcRestoring(t: { phase: string }): boolean {
  return TRANSIENT.has(t.phase);
}

/** "20.0 TPS", from the tile's own status; "-- TPS" before one. */
export function tpsText(tps: number | null): string {
  return tps === null ? "-- TPS" : `${tps.toFixed(1)} TPS`;
}

/** The click to the first chunk of the server's last launch, ms, or null before one. */
export function upMs(t: MinecraftTile): number | null {
  const lr = t.last_relaunch;
  return lr !== null && lr.first_frame_at !== null ? Math.max(0, lr.first_frame_at - lr.clicked_at) : null;
}

/** "Up in 1.90 s". */
export function upInText(t: MinecraftTile): string | null {
  const ms = upMs(t);
  return ms === null ? null : `Up in ${hundredthsText(ms)}`;
}

/** "Forked from mc-1 in 2.30 s" for a launch that is a copy of another server's running world. */
export function forkedFromText(t: MinecraftTile): string | null {
  if (t.forked_from === null) return null;
  const ms = upMs(t);
  return ms === null ? `Forked from ${t.forked_from}` : `Forked from ${t.forked_from} in ${hundredthsText(ms)}`;
}

/** "snapshot 0.64 s, restore 1.10 s": a fork's split, from the agent's timings. */
export function forkSplitText(snapshotMs: number | null | undefined, restoreMs: number | null | undefined): string | null {
  if (snapshotMs === null || snapshotMs === undefined || restoreMs === null || restoreMs === undefined) return null;
  return `snapshot ${hundredthsText(snapshotMs)}, restore ${hundredthsText(restoreMs)}`;
}

/** The dark tile's running timer from the click: "Restoring 1.4 s", "Forking 0.6 s". */
export function mcTimerText(t: MinecraftTile, srvNow: number): string {
  if (t.phase === MC_NOT_REPORTED) return "Not reported";
  if (t.phase === MC_WAITING) return "Waiting";
  const word = t.phase === "forking" ? "Forking" : "Restoring";
  const lr = t.last_relaunch;
  return lr === null ? word : `${word} ${tenths(srvNow - lr.clicked_at)}`;
}

export function mcFailedText(t: MinecraftTile): string {
  return `Failed: ${t.error ?? t.failure?.message ?? "the server did not come back"}`;
}

/** Each server's last time to first chunk, ms. */
export function upTimes(tiles: readonly MinecraftTile[]): number[] {
  const out: number[] = [];
  for (const t of tiles) {
    const ms = upMs(t);
    if (ms !== null) out.push(ms);
  }
  return out;
}

/** The version Java Edition players need, from the server's name (`... (Java Edition 26.3)`). */
export function javaVersion(server: string | null): string | null {
  return server === null ? null : (/Java Edition ([0-9][0-9.]*)/.exec(server)?.[1] ?? null);
}

/** The server a fork of `src` would copy into: the next on its host, in index order and wrapping, running and not lent. */
export function forkTarget(tiles: readonly MinecraftTile[], src: MinecraftTile): MinecraftTile | null {
  const idx = (t: MinecraftTile) => Number(/(\d+)$/.exec(t.slot ?? t.id)?.[1] ?? 0);
  const peers = tiles.filter((t) => t.host === src.host).sort((a, b) => idx(a) - idx(b));
  const at = peers.indexOf(src);
  for (let k = 1; k < peers.length; k++) {
    const t = peers[(at + k) % peers.length]!;
    if (t !== src && t.phase === "running" && t.borrowed === null) return t;
  }
  return null;
}

// ---- the view -------------------------------------------------------------------------------

/** What the page knows of a tile from its own view socket. */
export interface McTileLive {
  open: boolean;
  /** The viewer the tile's hello says this socket acts as. */
  viewer: string | null;
  tps: number | null;
  hasMap: boolean;
  /** Connection attempts that ended without opening since the socket last opened. */
  failures: number;
  /** When it began trying to connect without being open (local ms); null while open. */
  connectingSince: number | null;
  /** Players in its last status. */
  bots?: number;
  /** For a fork's copy while the page holds both worlds: the columns that differ from its source's. */
  diff?: number | null;
}

/** The take-over's own figures: the time from each key to its first change, and the tile's last refusal. */
export interface McDriveLive {
  samples: readonly number[];
  refused: string | null;
  /** What the last place or break did, when the map shows no change for it. */
  missed?: string | null;
}

export interface MinecraftCard {
  id: string;
  slot: string;
  tps: string;
  upIn: string | null;
  forkedFrom: string | null;
  forkSplit: string | null;
  /** "mc-3.<zone>:25565", for Java Edition players: said under the server while it is the one on the stage. */
  join: string | null;
  timer: string | null;
  /** A viewer's pick holds it on its tile (a field's server). */
  pinned: boolean;
  error: string | null;
  box: Box | null;
  caption: Box | null;
  dark: boolean;
  compact: boolean;
  /** Whether the tile offers its buttons (a phone's leaves them out while the panel is open, and a tile too narrow for them leaves them out). */
  showActions: boolean;
  /** Whether a click or tap on the tile's picture opens its server: a running tile, and any tile that leaves its buttons out, so a dark one's Reset stays in reach. */
  opens: boolean;
  /** The tile's view socket and its first message; null: no socket now. `key` changes when a new socket is needed. */
  socket: { url: string; first: string; key: string } | null;
  /** What the tile shows over its canvas while its world is not coming in; null once it is. */
  stream: string | null;
  /** `stream` in at most 8 letters, for a tile too small to hold it (a phone's can be 47 px); the caption under the tile names the server. */
  streamShort: string | null;
  /** The stream failed: the tile offers to try again now. */
  streamFailed: boolean;
  reset: { label: string; disabled: boolean; title: string | null };
  fork: { label: string; disabled: boolean; title: string | null };
  take: { label: string; disabled: boolean; title: string | null };
  lentText: string | null;
  mine: boolean;
  lent: boolean;
  ariaLabel: string;
  /** The tile (by id) this server's world is a copy of. */
  forkOf: string | null;
  /** How a copy differs from its source now, said on its picture: "4 columns differ". */
  diff: string | null;
  /** While the copy is being taken and the page can draw it: its picture flies here from that tile, and has since the fork's click. The tile's own overlay and timer give way to it. */
  flight: { from: string; elapsedMs: number } | null;
  /** The one server on the stage, opened from the wall. */
  opened: boolean;
}

/** A fleet too large to draw whole: every server a cell of the field, a few of them 3D tiles. */
export interface MinecraftFieldView {
  /** Across the top of the stage: how many servers there are, the largest words on the page, and a line under it. Null while one server has the stage. */
  head: Box | null;
  /** The field's share of the stage under that, in the viewport: its cells, the line that says what one cell is and what the marks mean. Null while one server has the stage. */
  box: Box | null;
  /** Where the cells go inside it, and how they are laid out there (they scroll when they do not fit). */
  grid: Box | null;
  layout: FieldLayout | null;
  cells: FieldCell[];
  /** The servers (by number) in the 3D tiles now. */
  shown: number[];
  /** The 3D tiles' servers with since when: the page hands this back as `sample` the next time. */
  slots: SampleSlot[];
  /** The servers (by number) a viewer's pick holds on a tile now. */
  pinned: number[];
  headline: FieldHeadline;
  /** The last reset of every server, while it runs and for a minute after. */
  wave: ResetWave | null;
  /** How a server's picture is read: the first message its view socket takes and the address family to use; null while the page has neither. */
  read: { first: string; family: "v4" | "v6" } | null;
  /** The last fork, for the field to draw from its source's cell to the copy's. */
  fork: { from: number; to: number; at: number } | null;
  ariaLabel: string;
}

/** The share of the stage's width the 3D tiles take beside the field; on a phone, where they are under it, the field takes FIELD_SHARE_NARROW of the height. */
export const FIELD_TILES_SHARE = 0.4;
export const FIELD_SHARE_NARROW = 0.44;
/** Room for the count and the line under it, above the field and the tiles. */
export const FIELD_HEAD_H = 92;
export const FIELD_HEAD_H_NARROW = 78;
/**
 * Room under the cells for the row that says what one cell is and steps to the next (a finger's
 * height on a phone) and the two lines that say what the marks mean.
 */
export const FIELD_READOUT_H = 30;
export const FIELD_READOUT_H_NARROW = 44;
export const FIELD_LEGEND_H = 34;
const FIELD_GAP = 12;

/** How the page draws the worlds: "flat" is the map from above, for a browser with no WebGL2. */
export type McRenderer = "3d" | "flat";
export const MC_FLAT_NOTE = "Flat map: no WebGL2 in this browser.";
/** The browser had a WebGL2 context and lost it; the 3D view comes back if the browser restores it. */
export const MC_LOST_NOTE = "3D view lost; showing the flat map.";
function diffText(k: number): string {
  return k === 0 ? "same so far" : `${k} column${k === 1 ? " differs" : "s differ"}`;
}

export interface MinecraftHeader {
  /** The page's line of facts: "8 of 8 up", "median restore 1.24 s", "slowest 1.91 s". */
  up: string;
  median: string;
  slowest: string;
  /** What just happened, a fork or a reset of every server, for EVENT_MS; then it goes. */
  event: string | null;
  /** The tiles are not the 3D view: why. */
  note: string | null;
  /** For Java Edition players, in the row's Join panel: the version to use, one tile's address and port to copy, and the server software. Null when no tile has an address. */
  join: { version: string; address: string; server: string | null } | null;
}

/**
 * How long a tile's view socket may try to connect before the tile says it cannot reach the
 * server. A healthy open takes well under a second (PROTOCOL.md, "Minecraft tile"); the address
 * family probe that may come first gives up on IPv6 after at most FAMILY_PROBE_ATTEMPTS tries of
 * FAMILY_PROBE_MS (core/net.ts), and a refused or reset connect fails at once, which also ends the wait.
 */
export const MC_CONNECT_DEADLINE_MS = 5000;

/** How long the page says that a fork or a reset of every server happened: past this it is history, not news. */
export const EVENT_MS = 15_000;

export interface MinecraftPanel {
  id: string;
  slot: string;
  session: string;
  countdown: string;
  /** What each key does. */
  keys: string;
  /** "Key to first change: last 85 ms, median 92 ms (6 keys)". */
  firstChange: string;
  /** Whether keys reach the bot now: the tile's socket is open and acts as the borrow's viewer. */
  driving: boolean;
  /** Why keys do not reach the bot, while they do not. */
  waiting: string | null;
  /** The held server's view did not connect within MC_CONNECT_DEADLINE_MS: the panel offers Retry. */
  failed: boolean;
  /** The tile's last refusal of a drive message. */
  refused: string | null;
  /** The last place or break changed nothing the map shows: what happened instead. */
  missed: string | null;
  /** On-screen buttons, on a touch layout. */
  pad: { input: DriveInput; label: string }[] | null;
  giveBack: string;
}

export interface MinecraftInput {
  state: ClientState;
  /** Local Unix ms. */
  now: number;
  dpr: number;
  stage: Box | null;
  narrow: boolean;
  /** A touch layout: the panel gets on-screen buttons. */
  touch: boolean;
  /** Per tile id. */
  live: Readonly<Record<string, McTileLive>>;
  drive: McDriveLive | null;
  /** The session this page just gave back: its panel closes at once, before the coordinator says so. */
  released?: string | null;
  /** What the page draws with; unsaid until it has looked. */
  renderer?: McRenderer | null;
  /** The flat map is shown because a 3D view was lost, not because the browser has none. */
  lost?: boolean;
  /** The 3D view is drawn with less detail to keep up. */
  reduced?: boolean;
  /** The viewer asked for reduced motion: nothing flies. */
  reducedMotion?: boolean;
  /** Each host's last status rows (the store's `minecraftStatus`): the field's state. */
  statuses?: Readonly<Record<string, FieldStatus>>;
  /** Servers the viewer picked from the field, with when (local ms): each keeps a 3D tile for a while. */
  pins?: readonly { n: number; at: number }[];
  /** The view's last `field.slots`: which server each 3D tile showed, and since when. */
  sample?: readonly SampleSlot[];
  /** The last reset of all as the page showed it once it was over (`field.wave.frozen`): it stands, and is not read from later rows. */
  waveFrozen?: WaveFrozen | null;
  /** The tile (by id) opened to the whole stage. */
  opened?: string | null;
}

export interface MinecraftView {
  title: string;
  landing: LandingView;
  online: boolean;
  empty: string | null;
  banner: string | null;
  /** Over the stage while this page has no live video, with servers running. */
  noVideo: NoVideo | null;
  header: MinecraftHeader | null;
  resetAll: { label: string; disabled: boolean };
  cards: MinecraftCard[];
  panel: MinecraftPanel | null;
  renderer: McRenderer | null;
  /** The slot opened to the whole stage; null: the wall. */
  opened: string | null;
  /** The server the page holds as opened (`opened` of the input) is no server any more: the page forgets it, so it does not open by itself if the id is used again. */
  openedGone: boolean;
  /** With more servers than are listed as tiles: every server as a cell, six of them in the 3D tiles. */
  field: MinecraftFieldView | null;
  verify: ReturnType<typeof verifyView>;
  notice: string | null;
  sleep: SleepView | null;
}

function who(by: string, you: string | null): string {
  if (sameViewer(by, you)) return "you";
  return by.startsWith("viewer:") ? "another viewer" : by.replace(/_/g, " ");
}

export const DRIVE_KEYS_TEXT = "W A S D walk, the arrow keys or a drag across the tile turn, space jumps, shift sprints, E places a block and Q breaks one. Escape gives it back.";
export const DRIVE_PAD_TEXT = "Hold a button to walk or turn, or drag across the tile to turn. Place and Break act on the block in front of the bot.";

function firstChangeText(samples: readonly number[]): string {
  if (samples.length === 0) return "Press a key: the time to the first change it makes shows here.";
  const last = samples[samples.length - 1]!;
  const med = medianMs(samples)!;
  return `Key to first change: last ${Math.round(last)} ms, median ${Math.round(med)} ms (${fmt.count(samples.length, "key", "keys")})`;
}

/** A held or opened view this wide has its slot, rate, time and address on one line; a narrower one has this much room for two. */
const HELD_ONE_LINE_W = 520;
const HELD_TWO_LINES_H = 46;

/**
 * The held server's place: the largest square in `area` that leaves room for a caption under it,
 * at the top and centred across. `area` is the room beside the panel (above it on a phone).
 */
export function heldLayout(area: Box, id: string, narrow: boolean, dpr: number): { id: string; box: Box; caption: Box; compact: boolean } {
  // its caption has its address too: on a view too narrow for all of it on one line, two
  const capH = narrow ? MINECRAFT_CAPTIONS.compact : Math.min(area.w, area.h - MINECRAFT_CAPTIONS.full) >= HELD_ONE_LINE_W ? MINECRAFT_CAPTIONS.full : HELD_TWO_LINES_H;
  const side = Math.max(0, Math.floor(Math.min(area.w, area.h - capH) * dpr) / dpr);
  const x = area.x + Math.round((area.w - side) / 2);
  return { id, box: { x, y: area.y, w: side, h: side }, caption: { x, y: area.y + side, w: side, h: capH }, compact: narrow };
}

/** The phase the page gives a field server its host has not reported: no coordinator sends it. */
export const MC_NOT_REPORTED = "not_reported";
/** The phase the page gives a field server that waits for its turn to be restored: no coordinator sends it. */
export const MC_WAITING = "waiting";

/** A server that is not a listed tile, as a tile: what its cell and its host's rows say, and nothing they do not. */
function tileOfCell(c: FieldCell): MinecraftTile {
  return {
    id: c.id,
    half: "fcvm",
    side: "fcvm",
    rect: { x: 0, y: 0, w: 1, h: 1 },
    // not reported is not running: the tile is dark, and says so, until its host says what it is
    phase: c.phase === "none" ? MC_NOT_REPORTED : c.phase === "waiting" ? MC_WAITING : c.phase,
    slot: c.slot,
    vm: null,
    generation: null,
    fps: null,
    error: null,
    failure: null,
    frame_url: c.frame,
    frame_url_v4: c.frameV4,
    gpu: null,
    host: null,
    place: null,
    vm_stats: null,
    // its launch's time to the first chunk, as its row says it ("Up in 0.41 s")
    last_relaunch: c.launchMs === null || c.phase !== "running" ? null : { clicked_at: 0, first_frame_at: c.launchMs, phases: { total_ms: c.launchMs } },
    borrowed: null,
    join: null,
    forked_from: null,
  };
}

/** A fork as the numbers of its two servers; null when either name is not a field server's. */
function forkOnField(f: NonNullable<Minecraft["last_fork"]>): MinecraftFieldView["fork"] {
  const n = (slot: string) => Number(/^mc-(\d+)$/.exec(slot)?.[1] ?? Number.NaN);
  const [from, to] = [n(f.from), n(f.to)];
  return Number.isNaN(from) || Number.isNaN(to) ? null : { from, to, at: f.first_chunk_at ?? f.clicked_at };
}

function fieldAria(field: NonNullable<Minecraft["field"]>, cells: readonly FieldCell[], statuses: Readonly<Record<string, FieldStatus>>, now: number): string {
  const h = fieldHeadline(field, cells, statuses, now);
  return `${h.servers}: ${h.states.replaceAll(" · ", ", ")}`;
}

/** `listed` are the servers the coordinator lists as tiles, drawn here or not: they are the ones with an address. */
function headerOf(m: Minecraft, listed: readonly MinecraftTile[], you: string | null, srvNow: number, note: string | null, cells: readonly FieldCell[] | null = null, silent: string | null = null): MinecraftHeader {
  // With a field the figures are every server's, from the hosts' rows; else the listed tiles'.
  const times = cells === null ? upTimes(m.tiles) : cells.filter((c) => c.launchMs !== null).map((c) => c.launchMs!);
  const median = medianMs(times);
  const up = cells === null ? m.tiles.filter((t) => t.phase === "running").length : cells.filter((c) => c.phase === "running").length;
  const total = cells === null ? m.tiles.length : cells.length;
  const unreportedCount = cells === null ? 0 : cells.filter((c) => c.phase === "none").length;
  const recent = (at: number) => srvNow - at <= EVENT_MS;
  const f = m.last_fork;
  const forkAt = f === null ? 0 : (f.first_chunk_at ?? f.clicked_at);
  const r = m.last_reset_all;
  let event: string | null = null;
  // with a field its own line counts the reset (`wave`)
  if (r !== null && cells === null && recent(r.clicked_at) && r.clicked_at >= forkAt) event = `${fmt.count(r.servers, "server", "servers")} reset by ${who(r.by, you)}`;
  else if (f !== null && recent(forkAt)) {
    const total = f.total_ms ?? (f.first_chunk_at === null ? null : f.first_chunk_at - f.clicked_at);
    const split = forkSplitText(f.snapshot_ms, f.restore_ms);
    event = `${f.from} forked to ${f.to}${total === null ? "" : ` in ${hundredthsText(total)}`}${split ? ` (${split})` : ""}`;
  }
  const joinable = listed.find((t) => t.join !== null && t.phase === "running") ?? listed.find((t) => t.join !== null);
  const version = javaVersion(m.server);
  return {
    // with no server of a field reported there is no count to give: never a zero nobody read
    // and servers nobody reported are not down: the count is over the reported ones, and they are named beside it
    up: silent !== null ? silent : unreportedCount > 0 ? `${up} of ${total - unreportedCount} up, ${unreportedCount} not reported` : `${up} of ${total} up`,
    median: `median restore ${median === null ? "--" : hundredthsText(median)}`,
    slowest: `slowest ${times.length === 0 ? "--" : hundredthsText(Math.max(...times))}`,
    event,
    note,
    join: joinable === undefined ? null : { version: `Java Edition${version ? ` ${version}` : ""}`, address: `${joinable.join}:${MINECRAFT_JOIN_PORT}`, server: m.server },
  };
}

export function minecraftView(inp: MinecraftInput): MinecraftView {
  const s = inp.state;
  let m = s.accepted?.minecraft ?? null;
  // With a field every tile is keyed by its server's number, a listed tile too (fieldKeyOfSlot).
  if (m !== null && m.field !== null) m = { ...m, tiles: m.tiles.map((t) => ({ ...t, id: fieldKeyOfSlot(t.slot) ?? t.id })) };
  const online = s.connection === "open";
  const srvNow = serverNow(s.clock, inp.now);
  const common = {
    title: MINECRAFT_TITLE,
    landing: landingView("minecraft"),
    online,
    renderer: inp.renderer ?? null,
    verify: verifyView(s),
    notice: minecraftNotice(s.notices),
    sleep: s.accepted === null ? null : sleepView(s.accepted, srvNow, online, s.pending.some((p) => p.intent.name === "wake")),
  };
  const banner =
    s.accepted !== null && !online
      ? "Reconnecting to the coordinator. The worlds still come straight from the servers; the controls are paused until it is back."
      : null;
  if (m === null || s.accepted === null) {
    return {
      ...common,
      empty: s.accepted === null ? (s.connection === "closed" ? "Cannot reach the fleet yet. Trying again." : "Connecting to the fleet.") : noneListedText(s.accepted, NO_MINECRAFT, "Minecraft servers"),
      banner,
      noVideo: null,
      header: null,
      resetAll: { label: "Reset all", disabled: true },
      cards: [],
      panel: null,
      opened: null,
      openedGone: false,
      field: null,
    };
  }
  const mine = (t: MinecraftTile) => t.borrowed !== null && sameViewer(t.borrowed.viewer ?? null, s.you);
  const held = m.tiles.find((t) => mine(t) && t.borrowed?.session !== undefined && t.borrowed.session !== (inp.released ?? null)) ?? null;
  // A fleet with a field: its cells, and the servers drawn in 3D. The cards below are those
  // servers' (a listed tile as the coordinator sent it, any other made from its cell), plus
  // every lent tile, which is how this viewer's own server is found.
  const cells = m.field === null ? null : fieldCells(m.field, inp.statuses ?? {}, inp.now);
  // The opened server keeps its tile until the viewer closes it.
  const openedCell = cells?.find((c) => c.id === (inp.opened ?? null)) ?? null;
  const slots = cells === null ? null : stepSample(inp.sample ?? [], cells, FIELD_TILES, inp.now, { pins: inp.pins ?? [], held: held === null ? (openedCell?.n ?? null) : null, still: inp.reducedMotion === true });
  const sample = slots?.map((x) => x.n) ?? null;
  const all = m.tiles;
  if (cells !== null && sample !== null) {
    const listed = new Map(m.tiles.map((t) => [serverName(t), t]));
    const drawn = sample.map((n, j) => {
      const c = cells.find((x) => x.n === n)!;
      const rect = { x: (j % 3) / 3, y: Math.floor(j / 3) / 2, w: 1 / 3, h: 1 / 2 };
      const tile = listed.get(c.slot) ?? tileOfCell(c);
      // the coordinator's word for a server nobody has reported yet is "pending"; its cell knows more
      return { ...tile, phase: tile.phase === "pending" && c.phase === "waiting" ? MC_WAITING : tile.phase, rect };
    });
    m = { ...m, image_aspect: 1.5, tiles: [...drawn, ...all.filter((t) => t.borrowed !== null && !drawn.some((d) => d.id === t.id))] };
  }
  const panelOpen = held !== null;
  const area = inp.stage === null ? null : panelOpen ? openedArea(inp.stage, inp.narrow) : inp.stage;
  // While this viewer holds a server, it is the one view, as large as the room beside (or above)
  // the panel allows; the other servers wait off the stage until it is given back. A server
  // opened from the wall takes the stage the same way.
  const opened = held === null ? (m.tiles.find((t) => t.id === (inp.opened ?? null)) ?? null) : null;
  const alone = held ?? opened;
  // With a field the stage is shared: the count across its top, then the field beside the 3D
  // tiles (above them on a phone).
  let headBox: Box | null = null;
  let fieldBox: Box | null = null;
  let tilesArea = area;
  if (cells !== null && area !== null && alone === null) {
    const headH = inp.narrow ? FIELD_HEAD_H_NARROW : FIELD_HEAD_H;
    headBox = { x: area.x, y: area.y, w: area.w, h: headH };
    const body: Box = { x: area.x, y: area.y + headH, w: area.w, h: Math.max(0, area.h - headH) };
    if (inp.narrow) {
      const h = Math.round(body.h * FIELD_SHARE_NARROW);
      fieldBox = { ...body, h };
      tilesArea = { ...body, y: body.y + h + FIELD_GAP, h: Math.max(0, body.h - h - FIELD_GAP) };
    } else {
      const tilesW = Math.round(body.w * FIELD_TILES_SHARE);
      const w = Math.max(0, body.w - tilesW - 2 * FIELD_GAP);
      fieldBox = { ...body, w };
      tilesArea = { ...body, x: body.x + w + 2 * FIELD_GAP, w: tilesW };
      // Two columns of three, each as wide as its column: a 3D view is any shape. The map from
      // above is a square of blocks, so it stays one.
      if (inp.renderer !== "flat") {
        const rows = FIELD_TILES / 2;
        const tall = (body.h - rows * MINECRAFT_CAPTIONS.full - (rows - 1) * WINDOWS_TILE_GAP) / rows;
        const wide = (tilesW - WINDOWS_TILE_GAP) / 2;
        if (tall > 0) m = { ...m, image_aspect: 1.5 * Math.min(2, Math.max(1, wide / tall)) };
      }
    }
  }
  const walled = cells === null ? m.tiles : m.tiles.slice(0, sample!.length);
  const placed = new Map(
    area === null
      ? []
      : alone !== null
        ? [[alone.id, heldLayout(area, alone.id, inp.narrow, inp.dpr)]]
        : cells !== null
          ? layoutCaptioned({ area: tilesArea!, tiles: walled, imageAspect: m.image_aspect, narrow: inp.narrow, panel: false, dpr: inp.dpr, fill: true }, MINECRAFT_CAPTIONS).map((b) => [b.id, b] as const)
        : layoutCaptioned({ area, tiles: m.tiles, imageAspect: m.image_aspect, narrow: inp.narrow, panel: panelOpen, dpr: inp.dpr, fill: true }, MINECRAFT_CAPTIONS).map((b) => [b.id, b]),
  );
  const first = viewFirstMessage(s);
  /** What a running tile's stream says while its world is not in, and whether it failed. */
  const streamOf = (t: MinecraftTile, wanted: boolean): { text: string | null; short: string | null; failed: boolean } => {
    const slot = serverName(t);
    const live = inp.live[t.id];
    if (t.phase !== "running") return { text: null, short: null, failed: false };
    if (live?.open === true) return live.hasMap ? { text: null, short: null, failed: false } : { text: `Loading ${slot}'s world.`, short: "Loading", failed: false };
    // No socket to open: nothing to retry, so never a failure with a Retry.
    if (!wanted) {
      const dark = darkTile(s);
      if (first === null)
        return dark !== null ? { text: dark, short: dark === CHECK_TILE ? "After the check" : "No video", failed: false } : { text: `Waiting for the fleet to admit this page.`, short: "Waiting", failed: false };
      if (s.net.family === null) return { text: "Finding the way to the servers.", short: "Waiting", failed: false };
      return { text: `${slot} has no ${s.net.family === "v6" ? "IPv6" : "IPv4"} address yet.`, short: "No IP yet", failed: false };
    }
    const since = live?.connectingSince ?? null;
    const late = since !== null && inp.now - since >= MC_CONNECT_DEADLINE_MS;
    if ((live?.failures ?? 0) > 0 || late) return { text: `Cannot reach ${slot}'s view. Trying again.`, short: "No view", failed: true };
    return { text: `Connecting to ${slot}.`, short: "Opening", failed: false };
  };
  const pinnedNow = new Set((inp.pins ?? []).filter((x) => inp.now - x.at < PIN_MS).map((x) => `mc-${x.n}`));
  const cards: MinecraftCard[] = m.tiles.map((t) => {
    const p = placed.get(t.id);
    const slot = serverName(t);
    const running = t.phase === "running";
    const lentToOther = t.borrowed !== null && !mine(t);
    const live = inp.live[t.id];
    let takeTitle: string | null = null;
    if (held !== null && !mine(t)) takeTitle = `You are driving ${serverName(held)}. Give it back to take another.`;
    else if (lentToOther) takeTitle = "Lent to another viewer.";
    else if (!running) takeTitle = "It can be borrowed once it is running.";
    else if (live?.open !== true) takeTitle = `This page is not connected to ${slot} yet: its turn would run with nothing to drive.`;
    // Which server takes the copy is the coordinator's to say; the page names it only when it lists every server.
    const target = running ? (cells === null ? forkTarget(all, t) : t) : null;
    const forkTitle = !running ? "It can be copied once it is running." : target === null ? "No other server on its host can take a copy now." : cells !== null ? "Copies its world into the next server on its host." : `Copies its world into ${serverName(target)}.`;
    const resetTitle = mine(t) ? "Yours: give it back and it is reset." : lentToOther ? "Lent to another viewer." : null;
    const lastFork = m.last_fork !== null && m.last_fork.to === slot ? m.last_fork : null;
    const phases = t.last_relaunch?.phases ?? {};
    const split = t.forked_from === null ? null : forkSplitText(lastFork?.snapshot_ms ?? phases["snapshot_ms"], lastFork?.restore_ms ?? phases["restore_ms"]);
    // The view socket over the family the page's probe chose (core/net.ts), as every stream is:
    // a viewer with no IPv6 reaches the tile over its IPv4 name.
    const url = running ? streamUrl(t, s.net.family) : null;
    // Of a field's servers only the ones on the stage open a view socket.
    // A tab hidden for HIDDEN_PAUSE_MS holds none.
    const socket = url !== null && first !== null && !s.ui.suspended && (cells === null || p !== undefined) ? { url, first, key: `${url}#${t.generation ?? 0}` } : null;
    const stream = streamOf(t, socket !== null);
    const state = running ? "running" : t.phase === "failed" ? "failed" : t.phase === "forking" ? "forking" : t.phase === MC_NOT_REPORTED ? "not reported" : t.phase === MC_WAITING ? "waiting to be restored" : "restoring";
    // The world this one is a copy of, while that server still runs the launch it was copied from.
    const from = t.forked_from === null ? null : (m.tiles.find((x) => x.id !== t.id && serverName(x) === t.forked_from) ?? null);
    const source = from !== null && (from.last_relaunch?.clicked_at ?? 0) <= (t.last_relaunch?.clicked_at ?? 0) ? from : null;
    const differ = running && source !== null ? (live?.diff ?? null) : null;
    const flat = inp.renderer === "flat";
    const reduced = inp.renderer === "3d" && inp.reduced === true;
    // The copy's picture flies in from its source only when the page can draw that: in 3D, with
    // motion, both tiles on the stage and the source's world in. Otherwise the tile keeps its own
    // overlay and timer.
    const flies = t.phase === "forking" && source !== null && inp.renderer === "3d" && inp.reducedMotion !== true && p !== undefined && placed.has(source.id) && inp.live[source.id]?.hasMap === true;
    const said = [
      `${slot}, ${state}`,
      mine(t) ? "yours to drive" : lentToOther ? "lent" : null,
      running && (live?.bots ?? 0) > 0 ? `${live!.bots} bot${live!.bots === 1 ? "" : "s"}` : null,
      differ !== null ? `copy of ${t.forked_from}, ${differ} column${differ === 1 ? " differs" : "s differ"}` : null,
      flat ? "flat map" : reduced ? "reduced detail" : null,
    ];
    const showActions = !(p?.compact === true && panelOpen) && (p === undefined || alone !== null || p.box.w >= MC_ACTIONS_MIN_W);
    return {
      id: t.id,
      slot,
      tps: tpsText(running ? (live?.tps ?? null) : null),
      upIn: p !== undefined && p.compact && alone === null && !upInFits(slot, p.caption.w) ? null : upInText(t),
      forkedFrom: forkedFromText(t),
      forkSplit: split,
      join: t.join === null || alone?.id !== t.id ? null : `${t.join}:${MINECRAFT_JOIN_PORT}`,
      timer: isMcRestoring(t) ? mcTimerText(t, srvNow) : null,
      error: t.phase === "failed" ? mcFailedText(t) : null,
      box: p?.box ?? null,
      caption: p?.caption ?? null,
      dark: !running,
      compact: p?.compact ?? false,
      showActions,
      opens: !mine(t) && opened?.id !== t.id && (running || !showActions),
      socket,
      stream: stream.text,
      streamShort: stream.short,
      streamFailed: stream.failed,
      reset: { label: "Reset", disabled: !online || t.borrowed !== null, title: resetTitle },
      fork: { label: "Fork", disabled: !online || !running || target === null, title: forkTitle },
      take: { label: "Take over", disabled: !online || !running || t.borrowed !== null || held !== null || live?.open !== true, title: takeTitle },
      pinned: pinnedNow.has(slot),
      lentText: mine(t) ? "Yours" : lentToOther ? `Lent until ${fmt.utcClock(t.borrowed!.until)} UTC` : null,
      mine: mine(t),
      lent: lentToOther,
      ariaLabel: said.filter((x) => x !== null).join(", "),
      forkOf: source?.id ?? null,
      diff: differ === null ? null : diffText(differ),
      flight: flies ? { from: source.id, elapsedMs: Math.max(0, srvNow - (t.last_relaunch?.clicked_at ?? srvNow)) } : null,
      opened: opened?.id === t.id,
    };
  });
  let panel: MinecraftPanel | null = null;
  if (held !== null) {
    const b = held.borrowed!;
    const left = Math.max(0, Math.ceil((b.until - srvNow) / 1000));
    const live = inp.live[held.id];
    const driving = held.phase === "running" && live?.open === true && sameViewer(live.viewer, b.viewer ?? null);
    const heldCard = cards.find((c) => c.id === held.id);
    const failed = heldCard?.streamFailed === true;
    const waiting = driving
      ? null
      : held.phase !== "running"
        ? `${serverName(held)} is ${held.phase === "forking" ? "taking a copy" : "restoring"}; the keys reach its bot once it is running.`
        : live?.open === true
          ? "This page's view of the server acts as another viewer, so it cannot drive."
          : failed
            ? `Lost the connection to ${serverName(held)}. Trying again; Retry tries now.`
            : `Connecting to ${serverName(held)}.`;
    panel = {
      id: held.id,
      slot: serverName(held),
      session: b.session!,
      countdown: `Returns in ${left} s`,
      keys: inp.touch ? DRIVE_PAD_TEXT : DRIVE_KEYS_TEXT,
      firstChange: firstChangeText(inp.drive?.samples ?? []),
      driving,
      waiting,
      failed,
      refused: inp.drive?.refused ?? null,
      missed: inp.drive?.missed ?? null,
      pad: inp.touch ? DRIVE_PAD.map((x) => ({ ...x, label: x.input === "dig" ? "Break" : x.label })) : null,
      giveBack: "Give back",
    };
  }
  const belowH = (inp.narrow || inp.touch ? FIELD_READOUT_H_NARROW : FIELD_READOUT_H) + FIELD_LEGEND_H;
  const grid = fieldBox === null ? null : { ...fieldBox, h: Math.max(0, fieldBox.h - belowH) };
  return {
    ...common,
    empty: null,
    banner,
    noVideo: common.sleep === null && m.tiles.some((t) => t.phase === "running") ? noVideo(s) : null,
    header: headerOf(m, all, s.you, srvNow, inp.renderer === "flat" ? (inp.lost === true ? MC_LOST_NOTE : MC_FLAT_NOTE) : null, cells, cells === null || m.field === null ? null : unreported(m.field, cells, inp.statuses ?? {}, inp.now)),
    resetAll: { label: "Reset all", disabled: !online || m.tiles.length === 0 },
    cards,
    panel,
    opened: opened === null ? null : serverName(opened),
    openedGone: (inp.opened ?? null) !== null && !all.some((t) => t.id === inp.opened) && !(cells?.some((c) => c.id === inp.opened) ?? false),
    field:
      cells === null || m.field === null
        ? null
        : {
            head: headBox,
            box: fieldBox,
            grid,
            layout: grid === null ? null : fieldLayout(grid, cells.length),
            cells,
            shown: sample!,
            slots: slots!,
            pinned: (inp.pins ?? []).filter((p) => inp.now - p.at < PIN_MS && sample!.includes(p.n)).map((p) => p.n),
            headline: fieldHeadline(m.field, cells, inp.statuses ?? {}, inp.now),
            wave: m.last_reset_all === null ? null : resetWave(cells, m.last_reset_all, srvNow, inp.waveFrozen ?? null),
            read: first === null || s.net.family === null ? null : { first, family: s.net.family },
            fork: m.last_fork === null ? null : forkOnField(m.last_fork),
            ariaLabel: fieldAria(m.field, cells, inp.statuses ?? {}, inp.now),
          },
  };
}
