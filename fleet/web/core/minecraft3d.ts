// Minecraft mode in 3D: the players as figures, the camera that flies through a tile's world, its
// sky, a fork's flight between two tiles, and the guard that slows the drawing down on a slow
// device. The world itself is minecraft-scene.ts (columns to blocks) and minecraft-mesh.ts (blocks
// to faces), in textures of our own (minecraft-textures.ts). Pure: the page passes the worlds and
// the time in and draws what comes back with WebGL2 (app/_wall/minecraft-gl.ts).
//
// Scene coordinates: x and z are a column's place in the grid, y is the height byte of the view
// socket (`y + 64`), so a column whose byte is h has its top face at y = h.

import type { Box } from "./layout.ts";
import { groundAt, landAt, topAt, type McScene } from "./minecraft-scene.ts";
import { FIGURE_PARTS } from "./minecraft-textures.ts";
import { MATERIAL_COLORS, type McPlayer, type McRegion } from "./minecraft.ts";

export const MATERIAL_RGB01: readonly (readonly [number, number, number])[] = MATERIAL_COLORS.map((hex) => {
  const v = Number.parseInt(hex.slice(1), 16);
  return [((v >> 16) & 255) / 255, ((v >> 8) & 255) / 255, (v & 255) / 255] as const;
});

function hash2(x: number, z: number): number {
  let h = Math.imul(x, 374761393) + Math.imul(z, 668265263);
  h = Math.imul(h ^ (h >>> 13), 1274126177);
  return ((h ^ (h >>> 16)) >>> 0) / 4294967296;
}

// ---- figures ---------------------------------------------------------------------------------

export interface ScenePlayer {
  name: string;
  x: number;
  y: number;
  z: number;
  /** Radians; 0 faces +z, a quarter turn faces -x (the game's yaw). */
  yaw: number;
  bot: boolean;
  driven: boolean;
  /** How far its right leg is forward, radians; 0 stands (minecraft-gait.ts). */
  stride: number;
}

/** A player in scene coordinates: feet at `y + 63` (standing on a column of byte h is y = h). */
export function scenePlayer(region: McRegion, p: McPlayer): ScenePlayer {
  return { name: p.name, x: p.x - region.x0, y: p.y + 63, z: p.z - region.z0, yaw: (p.yaw * Math.PI) / 180, bot: p.bot, driven: p.driven, stride: 0 };
}

/**
 * The square of `step` blocks whose surroundings a coarse picture draws block for block
 * (SceneOpts.near): the one the followed player stands in, on the tile the viewer drives or has
 * opened. The rest of a wall does without it: every step a bot takes meshes its square again.
 */
export function nearOf(t: { mine?: boolean; opened?: boolean }, players: readonly McPlayer[], follows: string | null, region: McRegion, step: number): { x: number; z: number } | null {
  if (step === 1 || !(t.mine || t.opened)) return null;
  const p = players.find((q) => q.name === follows);
  return p === undefined ? null : { x: Math.floor((p.x - region.x0) / step), z: Math.floor((p.z - region.z0) / step) };
}

/** Whether any of a figure shows above the land or water it stands in; a roof over it is no matter, the camera sees past that (McCamera.open). */
export function showsAbove(s: McScene, p: ScenePlayer): boolean {
  return p.x >= 0 && p.z >= 0 && p.x < s.w && p.z < s.h && p.y + 1.7 >= landAt(s, p.x, p.z);
}

/** Floats of a box instance: its place, its size, its yaw and its swing, its colour, its glow (below 0: a shadow), and its part's index in FIGURE_PARTS. */
export const BOX_FLOATS = 13;
const PART = Object.fromEntries(FIGURE_PARTS.map((n, i) => [n, i])) as Record<(typeof FIGURE_PARTS)[number], number>;

/**
 * A figure as boxes appended to `out`: legs, arms, body and head, the limbs swung by its stride;
 * `beacon` adds a thin light above it for the shots that stand far back, `driven` a plate under
 * its feet. `rgb` is its shirt's colour.
 */
export function figureBoxes(out: number[], p: ScenePlayer, rgb: readonly [number, number, number], scale: number, o: { glow: number; beacon: boolean }): void {
  const cy = Math.cos(p.yaw);
  const sy = Math.sin(p.yaw);
  const put = (part: keyof typeof PART, ox: number, oy: number, sx: number, sh: number, sz: number, swing: number, glow: number) => {
    out.push(p.x + ox * cy * scale, p.y + oy * scale, p.z + ox * sy * scale, sx * scale, sh * scale, sz * scale, p.yaw, swing, rgb[0], rgb[1], rgb[2], glow, PART[part]);
  };
  put("leg", -0.125, 0, 0.245, 0.72, 0.245, p.stride, 0);
  put("leg", 0.125, 0, 0.245, 0.72, 0.245, -p.stride, 0);
  put("body", 0, 0.7, 0.5, 0.72, 0.26, 0, o.glow * 0.25);
  put("arm", -0.36, 0.72, 0.22, 0.7, 0.24, -p.stride * 0.9, 0);
  put("arm", 0.36, 0.72, 0.22, 0.7, 0.24, p.stride * 0.9, 0);
  put("head", 0, 1.42, 0.5, 0.5, 0.5, 0, o.glow * 0.2);
  if (o.beacon) out.push(p.x, p.y + 2.4 * scale, p.z, 0.09 * scale, 7 * scale, 0.09 * scale, 0, 0, rgb[0], rgb[1], rgb[2], 1, PART.plain);
  if (p.driven) out.push(p.x, p.y + 0.03, p.z, 1.5 * scale, 0.05, 1.5 * scale, p.yaw, 0, 0.49, 0.77, 1, 1, PART.plain);
}

/** The soft shadow under a figure, on the ground or the roof it is over. */
export function shadowBox(out: number[], s: McScene, p: ScenePlayer, scale: number): void {
  const y = Math.min(p.y, groundAt(s, p.x, p.z));
  const size = 1.25 * scale * Math.max(0.4, 1 - (p.y - y) * 0.15);
  out.push(p.x, y + 0.02, p.z, size, 0.01, size, 0, 0, 0, 0, 0, -1, PART.plain);
}

// ---- cameras ---------------------------------------------------------------------------------

export type McVec3 = [number, number, number];

export interface McCamera {
  eye: McVec3;
  target: McVec3;
  /** Vertical field of view, radians. */
  fov: number;
  fog: [number, number];
  /** Trees within `cut` blocks or so of the line from the eye to `subject` are not drawn (0: all are). */
  subject: McVec3;
  cut: number;
  /** A build stands before the subject or round the eye: it is left out the same way. */
  open: boolean;
  /** The region's outermost blocks fade into the sky over this many (0: its edge shows, cut like a cake). */
  edgeFade: number;
}

export type ShotKind = "chase" | "orbit" | "wide";

export interface McShot {
  kind: ShotKind;
  cam: McCamera;
  /** Figures are drawn this many times life size, with a beacon from 1.25 up. */
  figScale: number;
  /** The player the shot follows, if it follows one. */
  follows: string | null;
  /** When a still view was taken. */
  at?: number;
  /** Which way a view that follows a player looks: the next one of the same cut turns on from it. */
  look?: McLook;
}

interface McLook {
  cut: number;
  /** Along the ground, radians from east to south. */
  angle: number;
  at: number;
}

/** Leaves over more than this share of the ground within 4 blocks of a player: the camera stays close to it, under them. */
const WOODED = 0.3;

/** Whether a player stands under trees. */
function wooded(s: McScene, p: { x: number; z: number }): boolean {
  let under = 0;
  for (let dz = -4; dz <= 4; dz++) for (let dx = -4; dx <= 4; dx++) if (topAt(s, p.x + dx, p.z + dz) > groundAt(s, p.x + dx, p.z + dz) + 2) under++;
  return under > 81 * WOODED;
}

/** A tile holds one shot this long, then cuts to the next. */
export const SHOT_MS = 10_000;
/** A column that changed this recently draws the next cut to it. */
export const RECENT_CUT_MS = 15_000;
const KINDS: readonly ShotKind[] = ["orbit", "chase"];

type HeightAt = (s: McScene, x: number, z: number) => number;

function keepAbove(s: McScene, eye: McVec3, clear: number, height: HeightAt = landAt): McVec3 {
  let top = 0;
  for (let dz = -2; dz <= 2; dz++) for (let dx = -2; dx <= 2; dx++) top = Math.max(top, height(s, eye[0] + dx, eye[2] + dz));
  eye[1] = Math.max(eye[1], top + clear);
  return eye;
}

/** Whether anything `height` says stands between the eye and `to`. */
function hides(s: McScene, eye: McVec3, to: McVec3, height: HeightAt): boolean {
  for (let k = 1; k < 24; k++) {
    const t = k / 24;
    const x = eye[0] + (to[0] - eye[0]) * t;
    const z = eye[2] + (to[2] - eye[2]) * t;
    if (x >= 0 && z >= 0 && x < s.w && z < s.h && height(s, x, z) > eye[1] + (to[1] - eye[1]) * t - 0.3) return true;
  }
  return false;
}

/** A build this near the eye, blocks each way, is out of its way. */
const NEAR_EYE = 3;

/** Whether a build hides `to` from the eye, or stands so near the eye that it would fill the picture. */
function shutIn(s: McScene, eye: McVec3, to: McVec3): boolean {
  for (let dz = -NEAR_EYE; dz <= NEAR_EYE; dz++) {
    for (let dx = -NEAR_EYE; dx <= NEAR_EYE; dx++) {
      const x = eye[0] + dx;
      const z = eye[2] + dz;
      if (x >= 0 && z >= 0 && x < s.w && z < s.h && groundAt(s, x, z) > landAt(s, x, z) + 1 && groundAt(s, x, z) > eye[1] - 1) return true;
    }
  }
  return hides(s, eye, to, groundAt);
}

/**
 * Whether any of a box can be within reach of the cut between the eye and what it looks at (the
 * shader's: 1.35 times `cut` from that line, 4 blocks from the eye, by a block's middle).
 */
export function inTheWay(cam: McCamera, box: { min: readonly [number, number, number]; max: readonly [number, number, number] }): boolean {
  const reach = Math.max(4, cam.cut * 1.35) + 1;
  return [0, 2].every((a) => Math.max(cam.eye[a]!, cam.subject[a]!) + reach > box.min[a]! && Math.min(cam.eye[a]!, cam.subject[a]!) - reach < box.max[a]!);
}

/** Raise the eye, up to `lifts` times, until no land stands between it and `to`; whether it then sees it. */
function clearSight(s: McScene, eye: McVec3, to: McVec3, lifts: number): boolean {
  for (let lift = 0; ; lift++) {
    if (!hides(s, eye, to, landAt)) return true;
    if (lift >= lifts) return false;
    eye[1] += 3;
  }
}

/** A view from inside a region shows no edge of the world: it fades over at most this many blocks. */
const EDGE_FADE = 14;

/** How far the edge fades in a view of (x, z): not as far as what it looks at, which may stand by the edge. */
function edgeFadeAt(s: McScene, x: number, z: number): number {
  return Math.max(2, Math.min(EDGE_FADE, Math.min(x, z, s.w - x, s.h - z) - 4));
}

/** With the region's edge nearer than this ahead of a player, the camera looks past it into the world instead. */
const EDGE_NEAR = 24;

/** The way (dx, dz), a length of one, bent towards the middle of the region the nearer the edge is that way from (x, z), and all of it at half EDGE_NEAR. */
function inward(s: McScene, x: number, z: number, dx: number, dz: number): [number, number] {
  const ahead = Math.min(dx > 0 ? (s.w - x) / dx : dx < 0 ? -x / dx : Infinity, dz > 0 ? (s.h - z) / dz : dz < 0 ? -z / dz : Infinity);
  if (ahead >= EDGE_NEAR) return [dx, dz];
  const k = Math.min(1, 2 - (2 * Math.max(0, ahead)) / EDGE_NEAR);
  const [mx, mz] = [s.w / 2 - x, s.h / 2 - z];
  const m = Math.max(1, Math.hypot(mx, mz));
  const [vx, vz] = [dx * (1 - k) + (mx / m) * k, dz * (1 - k) + (mz / m) * k];
  const l = Math.hypot(vx, vz);
  // straight out and half way, the two cancel: neither way is better
  return l < 1e-6 ? [dx, dz] : [vx / l, vz / l];
}

/** A view that follows a player turns at most this fast within a shot, radians a second. */
const TURN_RATE = Math.PI / 2;

/**
 * The way a shot looks along the ground, given the way it would look (dx, dz) and the picture
 * before it in the same shot. Inland a view may point any way and at the edge only inwards, so
 * somewhere between the two a view straight out has to turn round: it does so at TURN_RATE.
 */
function turned(last: McLook | null, dx: number, dz: number, timeMs: number): number {
  const to = Math.atan2(dz, dx);
  if (last === null) return to;
  const by = Math.atan2(Math.sin(to - last.angle), Math.cos(to - last.angle));
  const most = (TURN_RATE * Math.max(0, timeMs - last.at)) / 1000;
  return last.angle + Math.max(-most, Math.min(most, by));
}

/** Behind and above a player, looking past it at what it faces. */
export function chaseCam(s: McScene, p: { x: number; y: number; z: number; yaw: number }, o: { back?: number; up?: number; side?: number } = {}): McCamera {
  const fx = -Math.sin(p.yaw);
  const fz = Math.cos(p.yaw);
  const far = o.back ?? 7;
  const up = o.up ?? 3.5;
  const side = o.side ?? 2.5;
  const subject: McVec3 = [p.x, p.y + 1, p.z];
  // with a slope behind the player, closer before higher
  let eye: McVec3 = [0, 0, 0];
  for (const back of [far, far * 0.7, far * 0.5, far]) {
    eye = keepAbove(s, [p.x - fx * back - fz * side, p.y + up, p.z - fz * back + fx * side], 2.2);
    if (eye[1] <= p.y + up + 2 && !hides(s, eye, subject, landAt)) break;
  }
  clearSight(s, eye, subject, 6);
  return { eye, target: [p.x + fx * 3, p.y + 1.6, p.z + fz * 3], fov: 1.0, fog: [45, 120], subject, cut: 2.6, open: shutIn(s, eye, subject), edgeFade: edgeFadeAt(s, p.x, p.z) };
}

/** A low circle round a point, from where the point can be seen: round a figure when it has a `y`, else round the top of what stands there. */
export function orbitCam(s: McScene, p: { x: number; z: number; y?: number }, o: { az: number; r?: number; up?: number; look?: number }): McCamera {
  const r = o.r ?? 15;
  const gy = p.y ?? groundAt(s, p.x, p.z);
  const subject: McVec3 = [p.x, gy + 1, p.z];
  // From the side asked for; if a hill hides the point from there, from the next side that sees it.
  let eye: McVec3 = [0, 0, 0];
  for (const turn of [0, 1.2, -1.2, 2.4, -2.4, Math.PI]) {
    eye = keepAbove(s, [p.x + Math.cos(o.az + turn) * r, gy + (o.up ?? 9), p.z + Math.sin(o.az + turn) * r], 2.5);
    if (clearSight(s, eye, subject, 2)) break;
  }
  return { eye, target: [p.x, gy + (o.look ?? 2), p.z], fov: 0.9, fog: [50, 130], subject, cut: 2.8, open: shutIn(s, eye, subject), edgeFade: edgeFadeAt(s, p.x, p.z) };
}

/** The wide view's eye is never further than this from the middle of the world, blocks along the ground. */
export const WIDE_MAX_R = 240;

/**
 * The whole region from outside it. A region over 260 blocks a side is seen from inside it: its
 * middle must stay within the fog (which ends 330 blocks from the eye) and the far plane, and
 * the eye above the ground it then stands over.
 */
export function wideCam(s: McScene, az: number): McCamera {
  const r = Math.min(Math.max(s.w, s.h) * 0.92, WIDE_MAX_R);
  const mid = groundAt(s, s.w / 2, s.h / 2);
  const eye: McVec3 = [s.w / 2 + Math.cos(az) * r, mid + 64, s.h / 2 + Math.sin(az) * r];
  if (eye[0] >= 0 && eye[0] < s.w && eye[2] >= 0 && eye[2] < s.h) keepAbove(s, eye, 2.5, groundAt);
  return { eye, target: [s.w / 2, mid + 2, s.h / 2], fov: 0.72, fog: [150, 330], subject: [0, 0, 0], cut: 0, open: false, edgeFade: 0 };
}

export interface ShotInput {
  scene: McScene;
  players: readonly ScenePlayer[];
  /** The tile's place in the wall: tiles cut at different times and start on different shots. */
  seed: number;
  timeMs: number;
  /** Reduced motion: the camera stands behind a bot and stays there (`stillShotOf`). */
  still: boolean;
  /** A device that draws too slowly for a flight: every picture is from behind a bot. */
  slow?: boolean;
  /** This page's viewer drives the tile's bot: the view from behind it is theirs also when the tile stands still. */
  mine?: boolean;
  /** The changed column this cut features, chosen when the cut began (`shotCue`). */
  cue?: number | null;
  /** The player a still view already follows, if it does. */
  keep?: string | null;
  /** The shot before this one. */
  last?: McShot | null;
}

/** The cut a tile is in at `timeMs`: tiles cut at different times by their seed. */
export function cutOf(timeMs: number, seed: number): number {
  return Math.floor((timeMs + seed * 3700) / SHOT_MS);
}

/** The cut a tile's cue was chosen for, and the changed column it features (none: the tile's own shot). */
export interface ShotCue {
  cut: number;
  site: number | null;
}

/**
 * Which changed column, if any, a tile's present cut features. Chosen once, when the cut begins,
 * and kept for the whole cut: bots that go on building do not move the camera's subject in the
 * middle of a shot. A column that changed within RECENT_CUT_MS takes the next cut, but never two
 * cuts in a row, so the tile's own sequence of shots goes on however long the bots build.
 */
export function shotCue(prev: ShotCue | null, inp: { seed: number; timeMs: number; last: { i: number; at: number } | null }): ShotCue {
  const cut = cutOf(inp.timeMs, inp.seed);
  if (prev !== null && prev.cut === cut) return prev;
  const fresh = inp.last !== null && inp.timeMs - inp.last.at < RECENT_CUT_MS;
  const afterCue = prev !== null && prev.cut === cut - 1 && prev.site !== null;
  return { cut, site: fresh && !afterCue ? inp.last!.i : null };
}

/**
 * Where a tile's camera is at `timeMs`. A driven bot is followed from behind (on a tile that
 * stands still, only for the viewer who drives it). Otherwise every SHOT_MS the tile cuts to its
 * next shot of a bot that shows above ground, from near and from about a person's height: from
 * behind it, or in a circle round it, closer under trees than in the open. A cut with a cue
 * (`shotCue`) takes the bot beside the column that changed. With no bot to follow it circles that
 * column, or something the bots built, and the whole region is seen from above only when there is
 * nothing of theirs either.
 */
export function shotOf(inp: ShotInput): McShot {
  const s = inp.scene;
  const driven = inp.players.find((p) => p.driven) ?? null;
  // Standing still (reduced motion), another viewer's driving does not move this page's tile.
  if (driven !== null && (!inp.still || inp.mine === true)) return { kind: "chase", cam: chaseCam(s, driven, { back: 7, up: 5, side: 0 }), figScale: 1, follows: driven.name };
  const cut = inp.still ? 0 : cutOf(inp.timeMs, inp.seed);
  const u = inp.still ? 0 : (inp.timeMs + inp.seed * 3700) / SHOT_MS - cut;
  const pick = cut + inp.seed;
  const turn = hash2(cut, inp.seed) * Math.PI * 2;
  const shown = inp.players.filter((p) => showsAbove(s, p));
  const lookOf = (kind: ShotKind, p: ScenePlayer, dx: number, dz: number): McLook => {
    const l = inp.last ?? null;
    const on = !inp.still && l !== null && l.kind === kind && l.follows === p.name && l.look?.cut === cut ? l.look : null;
    return { cut, angle: turned(on, ...inward(s, p.x, p.z, dx, dz), inp.timeMs), at: inp.timeMs };
  };
  const near = (p: ScenePlayer, side: number): McShot => {
    const look = lookOf("chase", p, -Math.sin(p.yaw), Math.cos(p.yaw));
    const cam = chaseCam(s, { ...p, yaw: look.angle - Math.PI / 2 }, wooded(s, p) ? { back: 6, up: 2.6, side: side * 0.7 } : { side });
    return { kind: "chase", cam, figScale: 1, follows: p.name, ...(inp.still ? {} : { look }) };
  };
  if (inp.still && shown.length > 0) {
    const own = shown.filter((p) => !p.driven);
    return near(shown.find((p) => p.name === inp.keep) ?? (own.length > 0 ? own : shown)[pick % (own.length || shown.length)]!, 2.5);
  }
  const siteOf = (i: number) => ({ x: (i % s.w) + 0.5, z: Math.floor(i / s.w) + 0.5 });
  // round a build always from high, looking down at it and not over it
  const site = (p: { x: number; z: number }, r: number): McShot => ({ kind: "orbit", cam: orbitCam(s, p, { az: turn + u, r, up: r * 0.55, look: -2 }), figScale: 1.15, follows: null });
  const round = (p: ScenePlayer): McShot => {
    const [r, up] = wooded(s, p) ? [7 + (pick % 3), 3] : [9 + (pick % 3) * 3, 3.5 + (pick % 3)];
    const look = lookOf("orbit", p, -Math.cos(turn + u), -Math.sin(turn + u));
    return { kind: "orbit", cam: orbitCam(s, p, { az: look.angle + Math.PI, r, up, look: 1.5 }), figScale: 1, follows: p.name, ...(inp.still ? {} : { look }) };
  };
  const cue = inp.cue ?? null;
  const recent = cue !== null && cue >= 0 && cue < s.w * s.h ? siteOf(cue) : null;
  if (recent !== null) {
    const by = shown.find((p) => Math.hypot(p.x - recent.x, p.z - recent.z) < 12);
    if (by !== undefined) return inp.slow === true ? near(by, 2.5) : round(by);
  }
  if (shown.length === 0) {
    if (recent !== null) return site(recent, 13);
    if (s.sites.length === 0) return { kind: "wide", cam: wideCam(s, inp.still ? 0.7 + inp.seed * 1.9 : turn + u * 0.35), figScale: 3.2, follows: null };
    return site(siteOf(s.sites[pick % s.sites.length]!), 14 + (pick % 3) * 4);
  }
  const bot = shown[pick % shown.length]!;
  // the two kinds and the bots each take their own turn, so each bot is seen both ways
  return KINDS[((pick % shown.length) + Math.floor(pick / shown.length)) % KINDS.length]! === "chase" || inp.slow === true ? near(bot, 2 + u * 1.5) : round(bot);
}

/** A still view that has lost its player is taken again no sooner than this after it was taken. */
export const STILL_MIN_MS = 4000;

/**
 * The shot of a tile that stands still (`shotOf` with `still`), given the one it drew last. It stays
 * where it was while the world changes under it and while the player it follows is in the picture;
 * once that player has left it, or land hides them, it is taken again from behind them. A view of
 * the world alone (nobody to follow) is taken again when the tile is at another place in the wall
 * or its region changes size (the eye's place moves), and when ground rises to within 2.5 blocks
 * of the eye, which it then clears.
 */
export function stillShotOf(prev: McShot | null, inp: ShotInput): McShot {
  const next = shotOf({ ...inp, keep: prev?.follows ?? null, last: prev });
  if (!inp.still) return next;
  const taken = { ...next, at: inp.timeMs };
  if (prev === null || (inp.mine === true && inp.players.some((p) => p.driven))) return taken;
  const s = inp.scene;
  const [px, py, pz] = prev.cam.eye;
  const inside = px >= 0 && px < s.w && pz >= 0 && pz < s.h;
  if (prev.follows !== null && next.follows !== null) {
    if (inp.timeMs - (prev.at ?? 0) < STILL_MIN_MS && prev.follows === next.follows) return prev;
    const p = inp.players.find((q) => q.name === prev.follows);
    if (p === undefined || p.name !== next.follows) return taken;
    const at: McVec3 = [p.x, p.y + 1, p.z];
    const q = project(viewProj(prev.cam, 1), at);
    const seen = q !== null && Math.abs(q[0]) < 0.6 && Math.abs(q[1]) < 0.8 && Math.hypot(p.x - px, p.z - pz) < 16 && !hides(s, prev.cam.eye, at, landAt);
    return seen && (!inside || landAt(s, px, pz) + 1 < py) ? prev : taken;
  }
  if (prev.kind !== next.kind || prev.follows !== next.follows || px !== next.cam.eye[0] || pz !== next.cam.eye[2]) return taken;
  return inside && keepAbove(s, [px, py, pz], 2.5, groundAt)[1] > py ? taken : prev;
}

// ---- matrices (column-major, as WebGL takes them) ----------------------------------------------

const sub = (a: McVec3, b: McVec3): McVec3 => [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
const cross = (a: McVec3, b: McVec3): McVec3 => [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
const dot = (a: McVec3, b: McVec3) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
const unit = (a: McVec3): McVec3 => {
  const l = Math.hypot(a[0], a[1], a[2]) || 1;
  return [a[0] / l, a[1] / l, a[2] / l];
};

/** The far plane of every camera, blocks from the eye. */
export const VIEW_FAR = 420;

/** The camera's right, up and forward, each as long as the frame is wide or high at one block's distance: a pixel looks along forward + x right + y up. */
export function cameraRays(cam: McCamera, aspect: number): { right: McVec3; up: McVec3; forward: McVec3 } {
  const forward = unit(sub(cam.target, cam.eye));
  const right = unit(cross(forward, [0, 1, 0]));
  const up = cross(right, forward);
  const k = Math.tan(cam.fov / 2);
  return { right: [right[0] * k * aspect, right[1] * k * aspect, right[2] * k * aspect], up: [up[0] * k, up[1] * k, up[2] * k], forward };
}

/** Whether any of the box between two corners can be in the frame: false only when it is wholly outside one side of it. */
export function inView(vp: Float32Array, min: readonly [number, number, number], max: readonly [number, number, number]): boolean {
  const out = [0, 0, 0, 0, 0, 0];
  for (let k = 0; k < 8; k++) {
    const x = k & 1 ? max[0] : min[0];
    const y = k & 2 ? max[1] : min[1];
    const z = k & 4 ? max[2] : min[2];
    const c = [0, 1, 2, 3].map((r) => vp[r]! * x + vp[4 + r]! * y + vp[8 + r]! * z + vp[12 + r]!);
    const w = c[3]!;
    for (let a = 0; a < 3; a++) {
      if (c[a]! < -w) out[a * 2]!++;
      if (c[a]! > w) out[a * 2 + 1]!++;
    }
  }
  return out.every((n) => n < 8);
}

/** View times projection for `cam` on a rectangle of `aspect` (width over height). */
export function viewProj(cam: McCamera, aspect: number): Float32Array {
  const near = 0.4;
  const far = VIEW_FAR;
  const f = 1 / Math.tan(cam.fov / 2);
  const fw = unit(sub(cam.target, cam.eye));
  const sd = unit(cross(fw, [0, 1, 0]));
  const up = cross(sd, fw);
  const view = [sd[0], up[0], -fw[0], 0, sd[1], up[1], -fw[1], 0, sd[2], up[2], -fw[2], 0, -dot(sd, cam.eye), -dot(up, cam.eye), dot(fw, cam.eye), 1];
  const proj = [f / aspect, 0, 0, 0, 0, f, 0, 0, 0, 0, (far + near) / (near - far), -1, 0, 0, (2 * far * near) / (near - far), 0];
  const out = new Float32Array(16);
  for (let col = 0; col < 4; col++) {
    for (let row = 0; row < 4; row++) {
      out[col * 4 + row] = proj[row]! * view[col * 4]! + proj[4 + row]! * view[col * 4 + 1]! + proj[8 + row]! * view[col * 4 + 2]! + proj[12 + row]! * view[col * 4 + 3]!;
    }
  }
  return out;
}

/** A point in clip space divided through: x and y in -1..1 inside the frame; null behind the camera. */
export function project(vp: Float32Array, p: McVec3): [number, number] | null {
  const w = vp[3]! * p[0] + vp[7]! * p[1] + vp[11]! * p[2] + vp[15]!;
  if (w <= 0.01) return null;
  return [(vp[0]! * p[0] + vp[4]! * p[1] + vp[8]! * p[2] + vp[12]!) / w, (vp[1]! * p[0] + vp[5]! * p[1] + vp[9]! * p[2] + vp[13]!) / w];
}

export interface McLabel {
  name: string;
  /** CSS pixels inside the tile: the middle of the name's baseline, over the head. */
  x: number;
  y: number;
  driven: boolean;
}

/** Each player's name over its head, in a tile `boxW` x `boxH`: not one outside the frame, or with ground or water between the camera and the head. */
export function labelsOf(s: McScene, players: readonly ScenePlayer[], cam: McCamera, boxW: number, boxH: number, figScale: number): McLabel[] {
  const vp = viewProj(cam, boxW / boxH);
  const out: McLabel[] = [];
  for (const p of players) {
    const head: McVec3 = [p.x, p.y + 2.25 * figScale, p.z];
    const q = project(vp, head);
    if (q === null || Math.abs(q[0]) > 0.97 || Math.abs(q[1]) > 0.95) continue;
    // the one the camera follows shows where a build is cut open for it
    const height = cam.open && Math.hypot(p.x - cam.subject[0], p.z - cam.subject[2]) < 1 ? landAt : groundAt;
    let hidden = false;
    for (let k = 1; k < 32 && !hidden; k++) {
      const t = k / 32;
      const x = cam.eye[0] + (head[0] - cam.eye[0]) * t;
      const z = cam.eye[2] + (head[2] - cam.eye[2]) * t;
      if (x >= 0 && z >= 0 && x < s.w && z < s.h && height(s, x, z) > cam.eye[1] + (head[1] - cam.eye[1]) * t + 0.2) hidden = true;
    }
    if (!hidden) out.push({ name: p.name, x: (q[0] * 0.5 + 0.5) * boxW, y: (0.5 - q[1] * 0.5) * boxH - 4, driven: p.driven });
  }
  return out;
}

// ---- sky -------------------------------------------------------------------------------------

export interface McSky {
  /** Towards the sun, or the moon at night. */
  light: McVec3;
  lightColor: McVec3;
  ambient: McVec3;
  zenith: McVec3;
  horizon: McVec3;
  /** 0 by day, 1 at night: the bots carry a light then. */
  night: number;
  sunUp: boolean;
}

/** The time of day every world is lit at when its tile sends no clock: mid-morning. */
export const DEFAULT_DAY_TIME = 2900;

const mix = (a: McVec3, b: McVec3, t: number): McVec3 => [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t];
const smooth = (a: number, b: number, x: number) => {
  const t = Math.max(0, Math.min(1, (x - a) / (b - a)));
  return t * t * (3 - 2 * t);
};

// The clouds and the water move by the seconds the page gives the shaders, which start over after
// MOTION_S so that they stay exact. Every motion below is back where it began by then.
/** Blocks the clouds drift a second. */
export const CLOUD_SPEED = 1.1;
/** A cloud is squares of so many blocks, and its shape noise on every fifth of them. */
export const CLOUD_SQUARE = 9;
export const CLOUD_NOISE = 5;
/** The clouds repeat after so many points of that noise: 7,920 blocks, far past where they fade. */
export const CLOUD_REPEAT = 176;
/** Pixels of its texture the water moves a second, and how often it sways; the sway has 16 steps. */
export const WATER_PIXELS = 6;
export const WATER_SWAYS = 3;
export const WATER_SWAY_STEPS = 16;
/** Two hours: the clouds have drifted once round, and the water has gone through all its places. */
export const MOTION_S = 7200;
export const motionTime = (nowMs: number): number => (nowMs % (MOTION_S * 1000)) / 1000;

/** The light of a world at `dayTime`, the game's ticks of the day (0 sunrise, 6000 noon, 12000 sunset, 18000 midnight). */
export function skyOf(dayTime: number | null): McSky {
  const d = (((dayTime ?? DEFAULT_DAY_TIME) % 24000) + 24000) % 24000;
  const a = (d / 24000) * Math.PI * 2;
  const el = Math.sin(a);
  const az = Math.cos(a);
  const day = smooth(-0.08, 0.3, el);
  const gold = Math.max(0, 1 - Math.abs(el) / 0.32);
  const sunUp = el >= -0.05;
  let zenith = mix([0.03, 0.05, 0.12], [0.25, 0.5, 0.86], day);
  let horizon = mix([0.09, 0.13, 0.26], [0.7, 0.84, 0.95], day);
  horizon = mix(horizon, [0.86, 0.52, 0.36], gold * 0.8);
  zenith = mix(zenith, [0.22, 0.24, 0.5], gold * 0.7);
  const light = unit(sunUp ? [az * 0.85, Math.max(0.12, el), 0.4] : [-az * 0.85, Math.max(0.2, -el), -0.4]);
  const k = 0.55 + 0.45 * day;
  const warm = mix([1.0, 0.62, 0.36], [1.0, 0.97, 0.9], smooth(0.05, 0.45, el));
  const lightColor: McVec3 = sunUp ? [warm[0] * k, warm[1] * k, warm[2] * k] : [0.3, 0.36, 0.56];
  return { light, lightColor, ambient: mix([0.2, 0.25, 0.42], [0.5, 0.53, 0.58], smooth(-0.3, 0.2, el)), zenith, horizon, night: smooth(0.08, -0.22, el), sunUp };
}

// ---- a fork's flight -------------------------------------------------------------------------

/** A landing takes this long once the copy's world is in. */
export const FLIGHT_LAND_MS = 300;

/**
 * How far a fork's picture is from its source (0) to the tile taking the copy (1): it closes on
 * 0.85 for as long as the fork runs, and lands in FLIGHT_LAND_MS once the copy's world is in.
 */
export function flightProgress(elapsedMs: number, landedForMs: number | null): number {
  const out = 0.85 * (1 - Math.exp(-Math.max(0, elapsedMs) / 700));
  if (landedForMs === null) return out;
  const t = Math.max(0, Math.min(1, landedForMs / FLIGHT_LAND_MS));
  return out + (1 - out) * t * t * (3 - 2 * t);
}

/** The flying picture's box at progress `p`: 0.6 of a tile in mid flight, on an arc above the straight line. */
export function flightBox(from: Box, to: Box, p: number): Box {
  const t = Math.max(0, Math.min(1, p));
  const mid = Math.sin(Math.PI * t);
  const k = 1 - 0.4 * mid;
  const w = (from.w + (to.w - from.w) * t) * k;
  const h = (from.h + (to.h - from.h) * t) * k;
  const cx = from.x + from.w / 2 + (to.x + to.w / 2 - from.x - from.w / 2) * t;
  const cy = from.y + from.h / 2 + (to.y + to.h / 2 - from.y - from.h / 2) * t - mid * Math.min(from.h, to.h) * 0.12;
  return { x: cx - w / 2, y: cy - h / 2, w, h };
}

// ---- drawing within a device's means -----------------------------------------------------------

/**
 * What a device that draws slowly gives up, a level at a time: first detail (one column drawn for
 * every 2 x 2 blocks), then frames, and at the last level the flight: one still view a second,
 * a column for every 4 x 4 blocks.
 */
export const FRAME_LEVELS: readonly { everyMs: number; step: number }[] = [
  { everyMs: 33, step: 1 },
  { everyMs: 33, step: 2 },
  { everyMs: 100, step: 2 },
  { everyMs: 1000, step: 4 },
];
/** A drawn frame should be on screen within this. */
export const FRAME_BUDGET_MS = 40;
const BUDGET_WINDOW = 20;
const BUDGET_RECOVER_MS = 20_000;
const BUDGET_RECOVER_MAX_MS = 320_000;

/**
 * Whose turn it is to take a new step this frame: a world meshed again whole is the dearest thing
 * the page does, and it is due just when frames are late, so one tile takes it a frame. The tile
 * whose viewer plays goes first, then the rest in their order. Null: every world has the step.
 */
export function stepTurn(tiles: readonly { id: string; step: number | null; answering: boolean }[], step: number): string | null {
  const due = tiles.filter((t) => t.step !== null && t.step !== step);
  return (due.find((t) => t.answering) ?? due[0])?.id ?? null;
}

/** How long a changed column glows, and so how long the page remembers that it changed. */
export const RECENT_GLOW_MS = 1200;
/** A tile's geometry is rebuilt at most this often, however fast its deltas, glows and source change. */
export const REBUILD_MIN_MS = 200;

/**
 * The time between the display's ticks, from the spacings of the page's last animation frames:
 * their median, within 4 to 100 ms. Not their least: one callback that came late makes the next
 * spacing short, and a 30 Hz display read as a faster one never keeps up by [`FrameBudget`]'s
 * rule, so it would never step back up. With no spacing yet, 100.
 */
export function displayTick(spacings: readonly number[]): number {
  if (spacings.length === 0) return 100;
  const sorted = [...spacings].sort((a, b) => a - b);
  return Math.max(4, Math.min(100, sorted[sorted.length >> 1]!));
}

/**
 * Slows the drawing down when frames run long, rather than stutter: the page gives it the time
 * each drawn frame took until the GPU had drawn it. When the median of the last 20 is over
 * FRAME_BUDGET_MS, or the last three each took over four times that, it goes down a level
 * (FRAME_LEVELS). It tries one level up after 20 s of frames that keep up with the display (done
 * by the display's next tick, whatever its rate). A recovery that fails doubles the wait before
 * the next (to 320 s), so a device between two levels settles on the lower; one that holds
 * starts the wait over. A software renderer starts at the last level.
 */
export class FrameBudget {
  level: number;
  private costs: number[] = [];
  /** When the window being filled began. */
  private windowAt = 0;
  /** Since when every window has kept up with the display: from the last level change, or from the first window after one that did not. */
  private keptUpSince: number | null = null;
  private wait = BUDGET_RECOVER_MS;
  /** When the last step up was made, until a step down judges it. */
  private triedUpAt: number | null = null;

  /** `slow`: start at the last level and work up (a software renderer), not at the first and down. */
  constructor(slow = false) {
    this.level = slow ? FRAME_LEVELS.length - 1 : 0;
  }

  get everyMs(): number {
    return FRAME_LEVELS[this.level]!.everyMs;
  }

  /** Blocks each drawn column spans each way. */
  get step(): number {
    return FRAME_LEVELS[this.level]!.step;
  }

  /** The camera stands still: the last level. */
  get still(): boolean {
    return this.level === FRAME_LEVELS.length - 1;
  }

  /** `displayMs`: the time between the display's ticks (16.7 at 60 Hz), as the page measured it ([`displayTick`]). */
  sample(costMs: number, nowMs: number, displayMs = 16.7): void {
    if (this.costs.length === 0) this.windowAt = nowMs;
    this.costs.push(costMs);
    const far = this.costs.length >= 3 && this.costs.slice(-3).every((x) => x > FRAME_BUDGET_MS * 4);
    if (this.costs.length < BUDGET_WINDOW && !far) return;
    const sorted = [...this.costs].sort((a, b) => a - b);
    const median = sorted[sorted.length >> 1]!;
    this.costs = [];
    const keepsUp = !far && median <= FRAME_BUDGET_MS && median <= Math.max(FRAME_BUDGET_MS / 2, displayMs * 1.25);
    // Three frames far over the budget step down whatever came before them in the window.
    if ((median > FRAME_BUDGET_MS || far) && this.level < FRAME_LEVELS.length - 1) {
      if (this.triedUpAt !== null) this.wait = nowMs - this.triedUpAt < this.wait ? Math.min(this.wait * 2, BUDGET_RECOVER_MAX_MS) : BUDGET_RECOVER_MS;
      this.triedUpAt = null;
      this.level++;
      this.keptUpSince = nowMs;
      return;
    }
    if (!keepsUp) {
      // A window that missed the display starts the wait again, even when it broke no budget.
      this.keptUpSince = null;
      return;
    }
    this.keptUpSince ??= this.windowAt;
    if (this.level > 0 && nowMs - this.keptUpSince >= this.wait) {
      this.level--;
      this.keptUpSince = nowMs;
      this.triedUpAt = nowMs;
    }
  }
}

/** The factor that holds a canvas of `w` x `h` CSS pixels at `dpr` to `cap` device pixels. */
export function pixelScale(w: number, h: number, dpr: number, cap = 2_500_000): number {
  const px = w * h * dpr * dpr;
  return px <= cap ? dpr : dpr * Math.sqrt(cap / px);
}

/** Whether any of `box` is inside a viewport `vw` x `vh`. */
export function onScreen(box: Box, vw: number, vh: number): boolean {
  return box.x < vw && box.y < vh && box.x + box.w > 0 && box.y + box.h > 0;
}
