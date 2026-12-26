// Phones mode (`?mode=phones`): the phones' own image, drawn seamless or zoomed out into
// bezels, and the panel of one opened phone. Pure: the page measures the stage and passes
// it in, and draws what comes back (PROTOCOL.md, "Phones mode").

import { landingView, type LandingView } from "./landing.ts";
import {
  easeZoom,
  fitContain,
  lerpBox,
  rectOnScreen,
  snap,
  streamHeightFor,
  ZOOM_MS,
  type Box,
} from "./layout.ts";
import { pictureBitrate, streamBitrate, type Quality } from "./bandwidth.ts";
import * as fmt from "./format.ts";
import { frameSocketUrl, mirrorSocketUrl, streamUrl } from "./net.ts";
import { PHONES_LINK } from "./linkbudget.ts";
import { megabytes, mbits } from "./meter.ts";
import { sameViewer, type GpuInfo, type VmStats, type PhoneTile, type Phones, type Tile } from "./protocol.ts";
import { serverNow } from "./clock.ts";
import type { ClientState, Notice } from "./store.ts";
import { darkTile, noVideo, type NoVideo } from "./novideo.ts";
import {
  COLORS,
  noneListedText,
  phaseText,
  REDUCED_MOTION_DARK_FADE_MS,
  sleepView,
  timelineOf,
  verifyView,
  type DrawPlan,
  type DrawSource,
  type DrawTile,
  type SleepView,
  type TimelineStep,
} from "./view.ts";

export const PHONES_TITLE = "Phones";
export const NO_PHONES = "This fleet runs no phones.";

/** A phone's screen, pixels. */
export const PHONE_SCREEN = { w: 720, h: 1280 } as const;
/** A phone's screen, width over height. */
export const PHONE_ASPECT = PHONE_SCREEN.w / PHONE_SCREEN.h;
/** How far a stream's picture may stray from the phone's screen shape before the page draws it as
 *  another shape. The page asks each stream at the size it draws, and the encoder rounds that size to
 *  whole pixels, so the first frame after a resize has a width over height a few thousandths off the
 *  last frame's (158 x 280 is 0.564, 162 x 286 is 0.566). Drawn as is, the screen, and the tap target
 *  over it, moved by half a pixel under a click aimed a moment earlier (e2e/phones.spec.ts, 2026-11-27). */
export const ASPECT_SNAP = 0.02;
/** The aspect a phone's screen is drawn at, from a picture `w` wide and `h` high: the phone's own
 *  shape, upright or turned, when the picture is within ASPECT_SNAP of it, else the picture's own. */
export function screenAspect(w: number, h: number): number {
  const a = w / h;
  for (const own of [PHONE_ASPECT, 1 / PHONE_ASPECT]) if (Math.abs(a / own - 1) <= ASPECT_SNAP) return own;
  return Math.round(a * 1000) / 1000;
}

/** The phone body around the screen, as fractions of the screen's short side. */
export const BEZEL = {
  /** Beside the screen (the long edges). */
  side: 0.06,
  /** Above and below it (the short edges, where the speaker and the camera sit). */
  end: 0.1,
  /** Between two bodies. */
  gap: 0.14,
  /** The body's outer corner radius. */
  radius: 0.12,
} as const;

/** Room under a phone's body for its label, CSS pixels. */
export const LABEL_H = 44;
/** The panel beside an opened phone on a wide screen, and the space left between. */
export const PANEL_W = 380;
export const PANEL_GAP = 16;
/** The share of a narrow screen's stage an opened phone gets; the sheet takes the rest. */
export const NARROW_PHONE_SHARE = 0.5;

/** Distance (CSS px) the two ends of one axis may differ and still be the same row or column. */
const SAME = 1e-6;

export interface Pad {
  top: number;
  right: number;
  bottom: number;
  left: number;
}

/** One phone placed: where its screen is drawn and the body around it. A null box: not drawn. */
export interface PhoneBox {
  id: string;
  box: Box | null;
  /** The body: `box` grown by `pad`. Equal to `box` with no pad at progress 0. */
  bezel: Box | null;
  pad: Pad;
  /** The body's outer corner radius, CSS px. */
  radius: number;
  /** 0 seamless, 1 apart. */
  bezelOpacity: number;
  /** Under the body. */
  label: Box | null;
}

export interface PhoneLayout {
  /** The phones' whole image when stitched. */
  image: Box;
  phones: PhoneBox[];
  /** Eased progress, 0 (seamless) to 1 (apart). */
  eased: number;
}

export interface PhoneLayoutInput {
  area: Box;
  imageAspect: number;
  tiles: readonly Tile[];
  /** Linear progress of the zoom, 0 seamless to 1 apart. */
  progress: number;
  dpr: number;
  /** One phone shown on its own, apart, whatever the progress; the others are not placed. */
  open?: string | null;
  /** A phone's screen width over height when it is not the upright 9:16 (a turned phone). */
  aspects?: Readonly<Record<string, number>>;
  labelH?: number;
}

const NO_PAD: Pad = { top: 0, right: 0, bottom: 0, left: 0 };

/** Pads and body size for a screen of `aspect` whose short side is `u`. */
function bodyOf(u: number, aspect: number): { pad: Pad; w: number; h: number; sw: number; sh: number } {
  const landscape = aspect > 1;
  const sw = landscape ? u * aspect : u;
  const sh = landscape ? u : u / aspect;
  const pad: Pad = landscape
    ? { top: u * BEZEL.side, bottom: u * BEZEL.side, left: u * BEZEL.end, right: u * BEZEL.end }
    : { top: u * BEZEL.end, bottom: u * BEZEL.end, left: u * BEZEL.side, right: u * BEZEL.side };
  return { pad, sw, sh, w: sw + pad.left + pad.right, h: sh + pad.top + pad.bottom };
}

/** The rows of a set of rectangles: each tile's row and its place in it, and the longest row. */
export function gridOf(tiles: readonly Tile[]): { rows: number; cols: number; at: Map<string, { row: number; col: number; len: number }> } {
  const ys: number[] = [];
  for (const t of [...tiles].sort((a, b) => a.rect.y - b.rect.y)) if (!ys.some((y) => Math.abs(y - t.rect.y) < SAME)) ys.push(t.rect.y);
  const rowOf = (t: Tile) => ys.findIndex((y) => Math.abs(y - t.rect.y) < SAME);
  const byRow = ys.map((_, r) => tiles.filter((t) => rowOf(t) === r).sort((a, b) => a.rect.x - b.rect.x));
  const at = new Map<string, { row: number; col: number; len: number }>();
  byRow.forEach((row, r) => row.forEach((t, c) => at.set(t.id, { row: r, col: c, len: row.length })));
  return { rows: ys.length, cols: Math.max(0, ...byRow.map((r) => r.length)), at };
}

/**
 * Every phone's screen and body at a zoom progress. At 0 the screens are the phones' image
 * fitted in the area, each phone at its rectangle: neighbours share edges exactly, as the
 * wall's tiles do. At 1 each phone sits in a body of its own, in the same rows and columns, with
 * gaps between the bodies and a label under each. In between the boxes move linearly (the
 * progress eased), the body grows from nothing and fades in.
 */
export function layoutPhones(inp: PhoneLayoutInput): PhoneLayout {
  const { area, tiles, dpr } = inp;
  const labelH = inp.labelH ?? LABEL_H;
  const e = inp.open != null ? 1 : easeZoom(inp.progress);
  const fitted = fitContain(area, inp.imageAspect);
  const image: Box = {
    x: snap(fitted.x, dpr),
    y: snap(fitted.y, dpr),
    w: snap(fitted.x + fitted.w, dpr) - snap(fitted.x, dpr),
    h: snap(fitted.y + fitted.h, dpr) - snap(fitted.y, dpr),
  };
  const aspectOf = (id: string) => {
    const a = inp.aspects?.[id];
    return a !== undefined && a > 0 && Number.isFinite(a) ? a : PHONE_ASPECT;
  };
  /** The body of a phone fitted in a cell of `cell` (label room already taken off), centred. */
  const fitBody = (id: string, cell: Box) => {
    const one = bodyOf(1, aspectOf(id));
    const f = Math.max(0, Math.min(cell.w / one.w, cell.h / one.h));
    const b = bodyOf(f, aspectOf(id));
    const bezel: Box = { x: cell.x + (cell.w - b.w) / 2, y: cell.y + (cell.h - b.h) / 2, w: b.w, h: b.h };
    const box: Box = { x: bezel.x + b.pad.left, y: bezel.y + b.pad.top, w: b.sw, h: b.sh };
    return { box, bezel, pad: b.pad, u: f };
  };
  /**
   * Where a phone sits in the seamless view: its part of the picture, or, for a turned phone
   * (its stream's orientation is not its rect's), its whole screen fitted inside that part and
   * centred, since a turned phone draws its whole screen.
   */
  const seamlessBox = (id: string, rect: Box | null): Box | null => {
    const a = inp.aspects?.[id];
    if (rect === null || rect.h <= 0 || a === undefined || !(a > 0) || !Number.isFinite(a)) return rect;
    if (rect.w / rect.h > 1 === a > 1) return rect;
    const h = Math.min(rect.h, rect.w / a);
    const w = h * a;
    return { x: rect.x + (rect.w - w) / 2, y: rect.y + (rect.h - h) / 2, w, h };
  };
  const place = (id: string, apart: Box | null, stitched: Box | null, label: Box | null): PhoneBox => {
    if (apart === null) return { id, box: null, bezel: null, pad: NO_PAD, radius: 0, bezelOpacity: 0, label: null };
    // A body that grows from the screen's own edge: its pad follows the box it surrounds.
    const box = stitched === null || e >= 1 ? apart : lerpBox(stitched, apart, e);
    const u = Math.min(box.w, box.h) * e;
    const landscape = box.w > box.h;
    const pad: Pad = landscape
      ? { top: u * BEZEL.side, bottom: u * BEZEL.side, left: u * BEZEL.end, right: u * BEZEL.end }
      : { top: u * BEZEL.end, bottom: u * BEZEL.end, left: u * BEZEL.side, right: u * BEZEL.side };
    const bezel: Box = { x: box.x - pad.left, y: box.y - pad.top, w: box.w + pad.left + pad.right, h: box.h + pad.top + pad.bottom };
    return { id, box, bezel, pad, radius: u * BEZEL.radius, bezelOpacity: e, label };
  };

  if (inp.open != null) {
    const cell: Box = { x: area.x, y: area.y, w: area.w, h: Math.max(0, area.h - labelH) };
    return {
      image,
      eased: 1,
      phones: tiles.map((t) => {
        if (t.id !== inp.open) return place(t.id, null, null, null);
        const fit = fitBody(t.id, cell);
        // alone on the stage, its label has the stage's width, centred under the body as before
        const label: Box = { x: cell.x, y: fit.bezel.y + fit.bezel.h + 6, w: cell.w, h: labelH - 6 };
        return place(t.id, fit.box, null, label);
      }),
    };
  }

  const grid = gridOf(tiles);
  // The cell of the widest row and the tallest column: every body the same size.
  const gapUnits = BEZEL.gap;
  const one = bodyOf(1, PHONE_ASPECT);
  const widthPerU = grid.cols * one.w + (grid.cols - 1) * gapUnits;
  const heightPerU = grid.rows * one.h + (grid.rows - 1) * gapUnits;
  const u = grid.cols === 0 ? 0 : Math.max(0, Math.min(area.w / widthPerU, (area.h - grid.rows * labelH) / heightPerU));
  const cellW = one.w * u;
  const cellH = one.h * u;
  const gap = gapUnits * u;
  const blockH = grid.rows * (cellH + labelH) + Math.max(0, grid.rows - 1) * gap;
  const top = area.y + (area.h - blockH) / 2;
  return {
    image,
    eased: e,
    phones: tiles.map((t) => {
      const g = grid.at.get(t.id)!;
      const rowW = g.len * cellW + (g.len - 1) * gap;
      const cell: Box = {
        x: area.x + (area.w - rowW) / 2 + g.col * (cellW + gap),
        y: top + g.row * (cellH + labelH + gap),
        w: cellW,
        h: cellH,
      };
      const fit = fitBody(t.id, cell);
      const label: Box = { x: cell.x, y: cell.y + cell.h + 6, w: cell.w, h: labelH - 6 };
      return place(t.id, fit.box, seamlessBox(t.id, rectOnScreen(fitted, t.rect, dpr)), label);
    }),
  };
}

/** Where an opened phone goes: the stage without the panel on its right, or the top of the stage above a bottom sheet. */
export function openedArea(stage: Box, narrow: boolean): Box {
  if (narrow) return { x: stage.x, y: stage.y, w: stage.w, h: Math.round(stage.h * NARROW_PHONE_SHARE) };
  return { x: stage.x, y: stage.y, w: Math.max(0, stage.w - PANEL_W - 2 * PANEL_GAP), h: stage.h };
}

/** The zoom's linear progress `now` ms after it started moving from `from` to `to` (0 or 1). */
export function zoomProgressAt(from: number, to: number, startedAt: number, now: number): number {
  const k = Math.min(1, Math.max(0, (now - startedAt) / ZOOM_MS));
  return from + (to - from) * k;
}

// ---- words ---------------------------------------------------------------------

/** "Phone 2" for `phone:2`. */
export function phoneName(t: { id: string }): string {
  const k = /:(\d+)$/.exec(t.id)?.[1];
  return k === undefined ? t.id : `Phone ${k}`;
}

export const tenths = (ms: number) => `${(Math.max(0, ms) / 1000).toFixed(1)} s`;

/**
 * How a phone says it was restored: "Phone restored in 4.6 s" from the click to the app's first
 * frame, "Restoring" while it is not running and has not drawn one, nothing before the
 * coordinator has timed a launch.
 */
export function restoreText(t: Tile): { text: string; restoring: boolean } | null {
  const lr = t.last_relaunch;
  if (lr !== null && lr.first_frame_at !== null) return { text: `Phone restored in ${tenths(lr.first_frame_at - lr.clicked_at)}`, restoring: false };
  if (t.phase !== "running") return { text: "Restoring", restoring: true };
  return null;
}

/** The short line under a phone: "Phone 2 · restored in 22.3 s". */
export function phoneLabel(t: Tile): string {
  const lr = t.last_relaunch;
  if (lr !== null && lr.first_frame_at !== null) return `${phoneName(t)} · restored in ${tenths(lr.first_frame_at - lr.clicked_at)}`;
  return t.phase !== "running" ? `${phoneName(t)} · Restoring` : phoneName(t);
}

export const ACTION_LABELS: Record<string, string> = {
  switch_screen: "Switch screen",
  rotate: "Rotate",
  dark_mode: "Dark mode",
  dance: "Dance",
  wave: "Wave",
  gpu_benchmark: "GPU benchmark",
  restart_app: "Restart app",
  open_browser: "Open nvidia.com",
  open_app: "Robot Park",
  reboot_phone: "Reboot phone",
};

/**
 * A touch on the phone's screen (PROTOCOL.md, "Phones mode"): sent by a click on the screen in
 * the take-over panel, never shown as a button. The coordinator takes one every
 * TAP_INTERVAL_MS from a holder, and only while Robot Park is in front.
 */
export const TAP = "tap";
export const TAP_INTERVAL_MS = 200;
export const TAP_BROWSER_NOTE = "Taps reach the phone only in Robot Park.";
/** Under an opened phone the viewer does not hold, whose host takes taps: its screen takes them only from its holder. */
export const TAP_TAKE_OVER_NOTE = "Take over this phone to tap its screen.";
/** While the coordinator's connection is down: the banner opens with it, and it is the line under a phone that cannot be taken over for that reason. */
export const RECONNECTING_NOTE = "Reconnecting to the coordinator.";

/**
 * A click on a screen that takes no taps from this viewer (`TapView.locked`): the phone, the
 * line under it that the click marked, whether it pointed at the take-over button, and how many
 * such clicks that line has had (each restarts its mark).
 */
export interface TapAsk {
  tileId: string;
  note: string | null;
  takeable: boolean;
  n: number;
}

/**
 * How many clicks mark the line under the opened phone now. 0 once the mark's state is over:
 * another phone, a phone that is held or closed, a line that says something else (another
 * viewer took the phone, it restarted, the last phone was lent), or a phone that stopped or
 * started being takeable.
 */
export function tapAsked(ask: TapAsk | null, taps: TapView | null): number {
  if (ask === null || !taps?.locked) return 0;
  if (taps.tileId !== ask.tileId || taps.note !== ask.note || taps.locked.takeable !== ask.takeable) return 0;
  return ask.n;
}

/** The ask after one more click on the locked screen of `taps`; null when its screen is not locked. */
export function askTap(prev: TapAsk | null, taps: TapView | null): TapAsk | null {
  if (!taps?.locked) return null;
  return { tileId: taps.tileId, note: taps.note, takeable: taps.locked.takeable, n: tapAsked(prev, taps) + 1 };
}

const PHONE_INTENTS = new Set(["claim_phone", "release_phone", "phone_action", "phones_zoom"]);

/** The newest refusal of a phone intent still on screen, as the reason the coordinator gave. */
export function phoneNotice(notices: readonly Notice[]): string | null {
  for (let i = notices.length - 1; i >= 0; i--) {
    const n = notices[i]!;
    if (n.kind === "refused" && PHONE_INTENTS.has(n.intent)) return n.reason ?? "The coordinator refused it.";
  }
  return null;
}

// ---- the draw plan -------------------------------------------------------------------

export function isLive(t: Tile): boolean {
  return t.phase === "running" && (t.frame_url !== null || t.frame_url_v4 !== null);
}

export interface PhonesPlanInput {
  state: ClientState;
  phones: Phones;
  layout: PhoneLayout;
  dpr: number;
  reducedMotion: boolean;
  /** A phone whose video this viewer does not receive (its holder chose the GPU mirror alone). */
  noVideo?: string | null;
  /** What the streams may add up to, bits per second (core/linkbudget.ts); the budget's start when absent. */
  budgetBps?: number;
  /** The phone shown is this viewer's to tap: its frames are drawn as they arrive, not on the even schedule. */
  live?: boolean;
}

export interface DirectPlanInput {
  state: ClientState;
  tiles: readonly Tile[];
  /** The width over height of the tiles' image, for the cost of each stream. */
  imageAspect: number;
  /** Where each tile is drawn; a tile with no box streams nothing. */
  boxes: ReadonlyMap<string, Box | null>;
  dpr: number;
  reducedMotion: boolean;
  /** A tile whose video this viewer does not receive. */
  noVideo?: string | null;
}

/**
 * What the frame drawer gets for tiles that are not part of the wall's picture (phones, Windows
 * sandboxes): one direct stream per tile placed, each filling its own box (the plan has no image,
 * so the drawer does not seat frames by the stream's grid), and a tile that is not running drawn
 * dark. A tile that is not placed streams nothing.
 */
export function directPlan(inp: DirectPlanInput): DrawPlan {
  const { state: s, dpr } = inp;
  const family = s.net.family;
  // these streams take the direct seat's token as the wall's do (the streamer checks it)
  const admit = s.admission?.direct?.value ?? null;
  // a viewer who came when every seat was held has no token, and the streamer refuses it
  const seated = s.admission?.locked !== true;
  let bps = 0;
  const direct: DrawSource[] = [];
  for (const t of inp.tiles) {
    if (!seated) break;
    const box = inp.boxes.get(t.id) ?? null;
    const base = streamUrl(t, family);
    if (box === null || base === null || !isLive(t) || t.id === inp.noVideo) continue;
    const height = streamHeightFor(box.h * dpr, box.w / box.h);
    bps += streamBitrate(t.rect, inp.imageAspect, height);
    direct.push({ id: `d:${t.id}`, url: frameSocketUrl(base, height, "std"), baseUrl: base, height, box, admit });
  }
  const tiles: DrawTile[] = inp.tiles.map((t) => ({
    id: t.id,
    half: t.half,
    box: inp.boxes.get(t.id) ?? null,
    dark: t.phase !== "running",
    outline: COLORS.fcvm.darkOutline,
    slowFade: false,
  }));
  return {
    mode: "direct",
    direct,
    aggregated: [],
    tiles,
    focus: null,
    zoom: null,
    image: null,
    separate: true,
    dpr,
    darkFill: "#06080B",
    estimatedBps: bps,
    poster: null,
    paused: s.ui.paused,
    darkFadeMs: inp.reducedMotion ? REDUCED_MOTION_DARK_FADE_MS : 0,
    suspended: s.ui.suspended,
    posterFull: false,
    posterFixed: false,
    gen: 0,
    atT: 0,
  };
}

/** What one phone's stream costs: its streamer sends the whole screen, whatever height is asked. */
export function phoneBitrate(q: Quality): number {
  return pictureBitrate(PHONE_SCREEN.w * PHONE_SCREEN.h, q);
}

/**
 * The quality of `n` phones' streams on a budget: std when all of them fit at std, else lo, so
 * phones side by side never differ. An opened phone is the only one placed, so it has std on a
 * budget that holds the overview at lo. Nothing under lo exists to ask for. `mid` is not asked
 * for: the phone streamers (fleet/phone, fleet/windows) may run a build that does not know it.
 */
export function phonesQuality(n: number, budgetBps: number): Quality {
  return n * phoneBitrate("std") <= budgetBps ? "std" : "lo";
}

/** The phones' plan: one direct stream per phone placed, at the quality the budget allows. */
export function phonesPlan(inp: PhonesPlanInput): DrawPlan {
  const plan = directPlan({
    state: inp.state,
    tiles: inp.phones.tiles,
    imageAspect: inp.phones.image_aspect,
    boxes: new Map(inp.layout.phones.map((p) => [p.id, p.box])),
    dpr: inp.dpr,
    reducedMotion: inp.reducedMotion,
    noVideo: inp.noVideo ?? null,
  });
  const n = plan.direct.length;
  const quality = phonesQuality(n, inp.budgetBps ?? PHONES_LINK.startBps);
  // Stitched (no zoom, none opened), the phones are one picture and keep the common t.
  const stitched = inp.layout.eased === 0;
  return {
    ...plan,
    separate: !stitched,
    dimByArrival: stitched,
    direct: plan.direct.map((d) => ({ ...d, url: d.url === null ? null : frameSocketUrl(d.url, d.height, quality) })),
    estimatedBps: n * phoneBitrate(quality),
    bestBps: n * phoneBitrate("std"),
    paced: inp.live !== true,
  };
}

// ---- the view -----------------------------------------------------------------------

export interface PhoneCard {
  id: string;
  name: string;
  /** Under the phone when apart. */
  label: string;
  box: Box | null;
  bezel: Box | null;
  pad: Pad;
  radius: number;
  bezelOpacity: number;
  labelBox: Box | null;
  dark: boolean;
  /** Said on the dark screen of a running phone whose video this page does not get; null when it does. */
  note: string | null;
  /** The overview button's name: it opens the phone, wherever on its picture the click lands. */
  ariaLabel: string;
  /** The same in short, for the button's tooltip: "Open Phone 2". */
  title: string;
  /** This viewer holds it. */
  mine: boolean;
  /** Someone else holds it. */
  lent: boolean;
}

/**
 * How the viewer holding a phone sees it (docs/fleet/ARCHITECTURE.md, "The GPU mirror"): the
 * phone's video, the GPU mirror (the phone's GL commands drawn by this browser's WebGL2, while
 * the phone's GPU answers every call), or both side by side. With the mirror alone the page
 * does not receive the phone's video.
 */
export type TakeoverView = "video" | "mirror" | "both";
export const TAKEOVER_VIEWS: readonly { name: TakeoverView; label: string }[] = [
  { name: "video", label: "Video" },
  { name: "mirror", label: "GPU mirror" },
  { name: "both", label: "Both" },
];

/** One stream's cost and pace as the panel prints it (core/meter.ts measures them). */
export interface StreamReadout {
  /** Wire bytes per second over the last second. */
  bps: number;
  /** Wire bytes since the take-over. */
  total: number;
  fps: number;
  /** The mirror's: blocking calls per second the phone's GPU answered. */
  repliesPerSec?: number;
  /** Why the stream is not drawing, when it is not. */
  note?: string | null;
  /** The mirror's: joined without restarting the app (its host does not list restart_app), so it draws only what the app creates after the join. */
  partial?: boolean;
  /** With both views: how far the mirror's scene time is ahead of the video's (ms; negative behind). */
  leadMs?: number | null;
  /** The mirror's: the commands' bytes over the wire's, and the wire's encoding. */
  ratio?: number | null;
  codec?: string | null;
  /** The mirror's: milliseconds a second this browser spends decoding the wire (zstd only). */
  decodeMsPerSec?: number | null;
}

/** A stamp the mirror read from a posted frame: Robot Park's frame number k (scene time k/60 s), and when (local Unix ms). */
export interface MirrorStamp {
  k: number;
  at: number;
}

/**
 * Robot Park's stamp (PROTOCOL.md, "Phone app", `stamp`): its frame number in the bottom 8 rows
 * of its surface, at 60 a scene second. The streamer crops those rows from the video
 * (fleet/phone/streamer/logic.cpp, `crop_bottom`).
 */
export const STAMP_ROWS = 8;
const STAMP_FPS = 60;
/** The streamer's rule for a stamp, which has no checksum: its t within 5 s of the scene clock (`stamp_plausible`). */
const STAMP_PLAUSIBLE_MS = 5000;
/** The mirror reads its stamp every 15 frames it posts (4 a second at 60 fps): an older reading is not the screen it shows. */
const STAMP_FRESH_MS = 1000;

/** When a stamp's age is judged (local Unix ms: the mirror's report), and the scene time (ms) at a local time, or null before the scene is known. */
export interface SceneClock {
  now: number;
  sceneAt: (localMs: number) => number | null;
}

/**
 * The mirror's last stamp, when it is one: read within `maxAgeMs` (a second, for the lead), and
 * naming a scene time within 5 s of the scene clock when it was read. A screen with no band
 * (Settings) can read as a number.
 */
export function sceneStamp(stamp: MirrorStamp | null, clock: SceneClock, maxAgeMs = STAMP_FRESH_MS): MirrorStamp | null {
  if (!stamp || clock.now - stamp.at > maxAgeMs) return null;
  const scene = clock.sceneAt(stamp.at);
  if (scene === null) return null;
  return Math.abs((stamp.k * 1000) / STAMP_FPS - scene) <= STAMP_PLAUSIBLE_MS ? stamp : null;
}

/**
 * Whether the picture the mirror shows carries the stamp band: its last reading found a stamp
 * on the scene clock, however long ago (the mirror reads every 15 posts, and a still picture
 * posts nothing). Unlike the lead, this does not age: the canvas still holds that frame.
 */
export function mirrorBanded(stamp: MirrorStamp | null, sceneAt: SceneClock["sceneAt"]): boolean {
  return stamp !== null && sceneStamp(stamp, { now: stamp.at, sceneAt }, Infinity) !== null;
}

/**
 * How far the mirror's scene time runs ahead of the video's, from Robot Park's stamp in each:
 * both extrapolated to one moment at their 1 s of scene time a second. Null without both.
 */
export function mirrorLeadMs(stamp: MirrorStamp | null, videoT: number | null, videoAt: number | null, clock: SceneClock): number | null {
  const st = sceneStamp(stamp, clock);
  if (!st || videoT === null || videoAt === null) return null;
  const t = Math.max(st.at, videoAt);
  return ((st.k / STAMP_FPS) + (t - st.at) / 1000 - (videoT + (t - videoAt) / 1000)) * 1000;
}

/** The picture the mirror last drew (its whole surface) and whether it carries the stamp band. */
export interface MirrorPicture {
  id: string;
  w: number;
  h: number;
  banded: boolean;
}

export interface ReadoutRow {
  name: string;
  label: string;
  value: string;
  /** The round trips the phone's GPU answered: what it saves the phone. */
  detail: string | null;
}

export type PhoneBorrowView =
  | {
      kind: "free";
      button: { label: string; disabled: boolean };
      note: string;
      /** Why it cannot be taken over now, in the note's own words; null when it can. */
      blocked: string | null;
    }
  | {
      kind: "yours";
      session: string;
      countdown: string;
      /** `title` says why an action is not offered when its reason is not that the phone is not running or the page is offline. */
      actions: { name: string; label: string; disabled: boolean; title?: string }[];
      giveBack: string;
      views: { name: TakeoverView; label: string; pressed: boolean; disabled: boolean }[];
      /** Why only the video can be shown here, when that is so. */
      viewsNote: string | null;
      readouts: ReadoutRow[];
    }
  | { kind: "lent"; text: string };

/** The readout of one stream: "1.42 Mbit/s · 12.3 MB · 30 fps". */
export function readoutValue(r: StreamReadout | null): string {
  if (r === null) return "off";
  if (r.note) return r.note;
  return `${mbits(r.bps)} Mbit/s · ${megabytes(r.total)} · ${Math.round(r.fps)} fps`;
}

/** The streams a holder receives in a view, with their readouts. */
export function readoutRows(view: TakeoverView, video: StreamReadout | null, mirror: StreamReadout | null): ReadoutRow[] {
  const rows: ReadoutRow[] = [];
  if (view !== "mirror") rows.push({ name: "video", label: "Video", value: readoutValue(video), detail: null });
  if (view !== "video")
    rows.push({
      name: "mirror",
      label: "GPU mirror",
      value: readoutValue(mirror),
      detail:
        mirror && !mirror.note && mirror.repliesPerSec !== undefined
          ? `${Math.round(mirror.repliesPerSec)} blocking calls a second answered by the phone's GPU, none sent to this browser` +
            (mirror.codec && mirror.ratio ? `. ${mirror.codec}, ${mirror.ratio.toFixed(1)}x smaller than the commands` : "") +
            (mirror.decodeMsPerSec !== undefined && mirror.decodeMsPerSec !== null
              ? `, decoded in ${(mirror.decodeMsPerSec / 10).toFixed(1)}% of a core`
              : "") +
            (mirror.leadMs !== undefined && mirror.leadMs !== null
              ? `. ${Math.abs(Math.round(mirror.leadMs))} ms ${mirror.leadMs >= 0 ? "ahead of" : "behind"} the video`
              : "") +
            (mirror.partial ? ". Draws only what the app creates from now on, so it can stay blank (Video shows the phone): this phone's host does not support restarting the app" : "")
          : null,
    });
  return rows;
}

/**
 * One live reading: `text` has fixed-width digits and `fraction` (0..1) drives a bar. A reading
 * with a bar is a meter, named `meter.name` with `meter.valuetext` as its value; one without
 * is plain text under its `term`.
 */
export interface PhoneStat {
  key: string;
  term: string;
  text: string;
  fraction: number | null;
  meter: { name: string; valuetext: string } | null;
}

/** A reading older than this is dropped (the renderer is sampled about once a second). */
export const STATS_STALE_MS = 5000;

const pad = (n: number, w: number) => String(Math.round(n)).padStart(w, "\u2007");
const clamp01 = (x: number) => Math.min(1, Math.max(0, x));
const gb = (mb: number) => (Math.round((mb / 1024) * 10) / 10).toString();

/**
 * The readings of a phone, GPU first. `at` is the coordinator's receipt time, so a reading is
 * dropped as stale only against the coordinator's clock: with `clocked` false (the page has
 * no clock sample yet) its local clock is not trusted and every reading is shown.
 */
export function statsOf(g: GpuInfo | null, vm: VmStats | null, srvNow: number, clocked = true): PhoneStat[] {
  const fresh = (at: number | null) => at === null || !clocked || srvNow - at <= STATS_STALE_MS;
  return [...(g !== null && fresh(g.at) ? gpuStats(g) : []), ...(vm !== null && fresh(vm.at) ? vmStatsOf(vm) : [])];
}

function vmStatsOf(vm: VmStats): PhoneStat[] {
  const n = `${vm.vcpus} vCPU${vm.vcpus === 1 ? "" : "s"}`;
  return [
    { key: "vm-cpu", term: "CPU", text: `${pad(vm.cpu_pct, 3)} %  ${n}`, fraction: clamp01(vm.cpu_pct / 100), meter: { name: "CPU", valuetext: `${Math.round(vm.cpu_pct)} percent of ${n}` } },
  ];
}

function gpuStats(g: GpuInfo): PhoneStat[] {
  const out: PhoneStat[] = [];
  if (g.util_pct !== null) out.push({ key: "gpu-util", term: "GPU", text: `${pad(g.util_pct, 3)} %`, fraction: clamp01(g.util_pct / 100), meter: { name: "GPU utilisation", valuetext: `${Math.round(g.util_pct)} percent` } });
  if (g.temp_c !== null) out.push({ key: "gpu-temp", term: "Temperature", text: `${pad(g.temp_c, 3)} \u00b0C`, fraction: null, meter: null });
  if (g.power_w !== null) out.push({ key: "gpu-power", term: "Power", text: `${pad(g.power_w, 3)} W`, fraction: null, meter: null });
  if (g.mem_used_mb !== null) {
    const total = g.mem_total_mb !== null && g.mem_total_mb > 0 ? g.mem_total_mb : null;
    out.push({
      key: "gpu-mem",
      term: "GPU memory",
      text: total === null ? `${pad(g.mem_used_mb, 5)} MB` : `${pad(g.mem_used_mb, 5)} of ${pad(total, 5)} MB`,
      fraction: total === null ? null : clamp01(g.mem_used_mb / total),
      meter: total === null ? null : { name: "GPU memory", valuetext: `${gb(g.mem_used_mb)} of ${gb(total)} GB` },
    });
  }
  return out;
}

export interface PhonePanel {
  id: string;
  title: string;
  state: string;
  rows: { term: string; value: string }[];
  /** Live readings, one row each; a reading the phone does not report has no row. */
  stats: PhoneStat[];
  restoreTitle: string;
  restoreTotal: string;
  restoreNote: string;
  /** While it restores: where it is now. */
  restoreNow: string;
  timeline: TimelineStep[];
  borrow: PhoneBorrowView;
  back: string;
}

export interface PhonesInput {
  state: ClientState;
  /** Local Unix ms. */
  now: number;
  dpr: number;
  /** Where the phones may go: the page under its header, measured. */
  stage: Box | null;
  /** Linear progress of the zoom (0 seamless, 1 apart). */
  progress: number;
  narrow: boolean;
  reducedMotion: boolean;
  /** The phone this viewer has opened. */
  openId: string | null;
  canDecode: boolean;
  /** How this viewer sees the phone it holds. */
  takeover?: TakeoverView;
  readouts?: { video: StreamReadout | null; mirror: StreamReadout | null };
  /**
   * The mirror's picture, while the holder has it in view: it shapes the phone shown by the
   * mirror alone (a turned phone), and a banded one is drawn with the band below the box.
   */
  mirrorPicture?: MirrorPicture | null;
  /** Why this browser cannot show the mirror (no WebGL2), or null. */
  mirrorUnavailable?: string | null;
  /** The phones' streams' bandwidth budget, bits per second (the budget's start when absent). */
  budgetBps?: number;
}

/**
 * Where a click on the held phone's screen becomes a tap: the box its video or its GPU mirror
 * is drawn in, and the drawn picture's height over the screen's (both leave out Robot Park's
 * stamp band at the screen's bottom, so a click's height is scaled into the whole screen's).
 */
export interface TapTarget {
  name: "video" | "mirror";
  box: Box;
  yScale: number;
}

/** Taps on the phone this viewer has opened, when its host takes them: sent only from a phone it holds. */
export interface TapView {
  tileId: string;
  /** The borrow the taps are sent with; null on a phone this viewer does not hold. */
  session: string | null;
  /** Empty while the phone takes no taps (the browser in front, not running, offline). */
  targets: TapTarget[];
  /** One line under the screen, when there is something to say. */
  note: string | null;
  /**
   * On a phone this viewer does not hold: its screen, where a click sends nothing and the page
   * points at `note` and, when the phone can be taken over now, at the take-over button. Null
   * on a held phone.
   */
  locked: { box: Box; takeable: boolean } | null;
}

/** The drawn picture's height over the whole screen's: `height` after the stream's crop, `fullHeight` before it. */
export function screenYScale(height: number, fullHeight: number | undefined): number {
  if (!(height > 0) || fullHeight === undefined || !(fullHeight >= height)) return 1;
  return height / fullHeight;
}

/**
 * The tap a click at (cx, cy) CSS px sends: fractions of the phone's screen as it is turned now,
 * four places. Null for a click outside the drawn screen (on the bezel).
 */
export function tapPoint(t: TapTarget, cx: number, cy: number): { x: number; y: number } | null {
  if (!(t.box.w > 0 && t.box.h > 0)) return null;
  const fx = (cx - t.box.x) / t.box.w;
  const fy = (cy - t.box.y) / t.box.h;
  if (!(fx >= 0 && fx <= 1 && fy >= 0 && fy <= 1)) return null;
  const four = (v: number) => Math.round(Math.min(1, Math.max(0, v)) * 10_000) / 10_000;
  return { x: four(fx), y: four(fy * Math.min(1, Math.max(0, t.yScale))) };
}

/** Where the GPU mirror draws, and the stream it draws: for the phone this viewer holds and has opened. */
export interface MirrorPlacement {
  tileId: string;
  box: Box;
  url: string | null;
  admit: string | null;
  /** The holder's session, for the app restart that joins the mirror. */
  session: string;
  /**
   * The canvas's height in CSS px, from the box's top: taller than the box by the stamp band
   * when the picture carries one, so the box clips it as the streamer crops it from the video.
   */
  canvasHeight: number;
}

export interface PhonesView {
  title: string;
  landing: LandingView;
  online: boolean;
  /** Why there is nothing to show, when there is nothing. */
  empty: string | null;
  banner: string | null;
  zoom: { label: string; out: boolean; disabled: boolean };
  layout: PhoneLayout | null;
  cards: PhoneCard[];
  panel: PhonePanel | null;
  verify: ReturnType<typeof verifyView>;
  /** A refusal the viewer should read. */
  notice: string | null;
  plan: DrawPlan;
  mirror: MirrorPlacement | null;
  taps: TapView | null;
  /** Asleep or waking, with the Wake button while asleep (the wall's card). */
  sleep: SleepView | null;
  /** Over the stage while this page has no live video, with phones running. */
  noVideo: NoVideo | null;
}

export const BLANK_PLAN = (s: ClientState, dpr: number): DrawPlan => ({
  mode: "direct",
  direct: [],
  aggregated: [],
  tiles: [],
  focus: null,
  zoom: null,
  image: null,
  dpr,
  darkFill: "#06080B",
  estimatedBps: 0,
  poster: null,
  paused: false,
  darkFadeMs: 0,
  suspended: s.ui.suspended,
  posterFull: false,
  posterFixed: false,
  gen: 0,
  atT: 0,
});

export function phonesView(inp: PhonesInput): PhonesView {
  const s = inp.state;
  const phones = s.accepted?.phones ?? null;
  const online = s.connection === "open";
  const srvNow = serverNow(s.clock, inp.now);
  const common = {
    title: PHONES_TITLE,
    landing: landingView("phones"),
    online,
    verify: verifyView(s),
    notice: phoneNotice(s.notices),
    sleep: s.accepted === null ? null : sleepView(s.accepted, srvNow, online, s.pending.some((p) => p.intent.name === "wake")),
  };
  const zoomOut = phones?.zoomed_out === true;
  const zoom = { label: zoomOut ? "Zoom in" : "Zoom out", out: zoomOut, disabled: !online || phones === null };
  const banner = !inp.canDecode
    ? "This browser cannot decode H.264 with WebCodecs, so the picture stays still. Chrome, Edge and Safari 16.4 or later can."
    : s.accepted !== null && !online
      ? `${RECONNECTING_NOTE} The picture still streams straight from the phones; the controls are paused until it is back.`
      : null;
  if (phones === null || s.accepted === null) {
    return {
      ...common,
      empty: s.accepted === null ? (s.connection === "closed" ? "Cannot reach the fleet yet. Trying again." : "Connecting to the fleet.") : noneListedText(s.accepted, NO_PHONES, "phones"),
      banner,
      noVideo: null,
      zoom,
      layout: null,
      cards: [],
      panel: null,
      plan: BLANK_PLAN(s, inp.dpr),
      mirror: null,
      taps: null,
    };
  }
  const open = inp.openId !== null && phones.tiles.some((t) => t.id === inp.openId) ? inp.openId : null;
  const stage = inp.stage;
  // A turned phone draws its screen at the other aspect: the drawer reports each stream's size.
  const aspects: Record<string, number> = {};
  for (const t of phones.tiles) {
    const fs = s.frames?.tiles[`d:${t.id}`];
    if (fs && fs.width > 0 && fs.height > 0 && fs.newestT !== null) aspects[t.id] = screenAspect(fs.width, fs.height);
  }
  // The phone this viewer holds, opened with the GPU mirror in view: side by side with its video
  // ("both"), or in the video's place ("mirror").
  const takeover = inp.takeover ?? "video";
  const mp = inp.mirrorPicture ?? null;
  const shown = (p: MirrorPicture) => p.h - (p.banded ? STAMP_ROWS : 0);
  // with the mirror alone there is no video to say what shape the screen is: the mirror says
  if (takeover === "mirror" && mp && mp.w > 0 && shown(mp) > 0) aspects[mp.id] = screenAspect(mp.w, shown(mp));
  const heldTile = open === null ? null : (phones.tiles.find((t) => t.id === open && t.borrowed !== null && sameViewer(t.borrowed.viewer ?? null, s.you)) ?? null);
  const mirrorView = heldTile !== null && heldTile.borrowed?.session !== undefined && takeover !== "video" ? takeover : null;
  const opened = open !== null && stage ? openedArea(stage, inp.narrow) : null;
  const split = mirrorView === "both" && opened !== null;
  const layout = stage
    ? layoutPhones({
        area: opened !== null ? (split ? { ...opened, w: Math.floor(opened.w / 2) } : opened) : stage,
        imageAspect: phones.image_aspect,
        tiles: phones.tiles,
        progress: inp.progress,
        dpr: inp.dpr,
        open,
        aspects,
      })
    : null;
  const placed = new Map(layout?.phones.map((p) => [p.id, p]) ?? []);
  const mine = (t: Tile) => t.borrowed !== null && sameViewer(t.borrowed.viewer ?? null, s.you);
  const cards: PhoneCard[] = phones.tiles.map((t) => {
    const p = placed.get(t.id);
    const lentToOther = t.borrowed !== null && !mine(t);
    const state = t.phase === "running" ? "streaming" : phaseText(t.phase);
    return {
      id: t.id,
      name: phoneName(t),
      label: phoneLabel(t),
      box: p?.box ?? null,
      bezel: p?.bezel ?? null,
      pad: p?.pad ?? NO_PAD,
      radius: p?.radius ?? 0,
      bezelOpacity: p?.bezelOpacity ?? 0,
      labelBox: p?.label ?? null,
      dark: t.phase !== "running",
      note: inp.canDecode && t.phase === "running" ? darkTile(s) : null,
      ariaLabel: `Open ${phoneName(t)}: ${state}${mine(t) ? ", your phone" : lentToOther ? ", borrowed" : ""}.`,
      title: `Open ${phoneName(t)}`,
      mine: mine(t),
      lent: lentToOther,
    };
  });
  const openTile = open === null ? null : phones.tiles.find((t) => t.id === open)!;
  let mirror: MirrorPlacement | null = null;
  const heldBox = heldTile ? placed.get(heldTile.id)?.box : undefined;
  if (mirrorView !== null && heldTile !== null && heldBox && opened !== null) {
    // it closes with the video: a paused tab's place may be another's already
    const closed = s.ui.suspended || s.admission?.locked === true;
    const base = closed ? null : streamUrl(heldTile, s.net.family);
    const pic = mp && mp.id === heldTile.id && mp.banded && shown(mp) > 0 ? mp : null;
    mirror = {
      tileId: heldTile.id,
      box: split ? { ...heldBox, x: heldBox.x + Math.floor(opened.w / 2) } : heldBox,
      canvasHeight: pic ? (heldBox.h * pic.h) / shown(pic) : heldBox.h,
      url: base === null ? null : mirrorSocketUrl(base),
      admit: s.admission?.direct?.value ?? null,
      session: heldTile.borrowed!.session!,
    };
  }
  // Taps: on the held phone's screen, video and mirror alike, when its host lists tap.
  let taps: TapView | null = null;
  if (heldTile !== null && heldTile.borrowed?.session !== undefined && heldTile.actions.includes(TAP) && heldBox) {
    const targets: TapTarget[] = [];
    let note: string | null = null;
    if (heldTile.front === "browser") note = TAP_BROWSER_NOTE;
    else if (online && heldTile.phase === "running") {
      const fs = s.frames?.tiles[`d:${heldTile.id}`];
      if (takeover !== "mirror") targets.push({ name: "video", box: heldBox, yScale: fs ? screenYScale(fs.height, fs.fullHeight) : 1 });
      if (mirror !== null) {
        const pic = mp && mp.id === heldTile.id && mp.banded && mp.h > 0 ? mp : null;
        targets.push({ name: "mirror", box: mirror.box, yScale: pic ? shown(pic) / pic.h : 1 });
      }
    }
    taps = { tileId: heldTile.id, session: heldTile.borrowed.session, targets, note, locked: null };
  }
  const panel =
    openTile === null
      ? null
      : panelOf(s, phones, openTile, srvNow, online, takeover, inp.readouts ?? { video: null, mirror: null }, inp.mirrorUnavailable ?? null);
  // Not held: the screen takes no tap, and the line under it says what would let it, or why
  // the phone cannot be taken over now (the panel's own words, or the banner's while the
  // coordinator's connection is down). With the browser in front a holder's taps reach nothing
  // either, so the line says that, as it does for a holder, and promises none.
  const openBox = openTile === null ? undefined : placed.get(openTile.id)?.box;
  if (taps === null && openTile !== null && panel !== null && panel.borrow.kind !== "yours" && openTile.actions.includes(TAP) && openBox) {
    const b = panel.borrow;
    const blocked = b.kind === "lent" ? b.text : (b.blocked ?? (online ? null : RECONNECTING_NOTE));
    taps = {
      tileId: openTile.id,
      session: null,
      targets: [],
      note: blocked ?? (openTile.front === "browser" ? TAP_BROWSER_NOTE : TAP_TAKE_OVER_NOTE),
      locked: { box: openBox, takeable: blocked === null && b.kind === "free" && !b.button.disabled },
    };
  }
  return {
    ...common,
    empty: null,
    banner,
    noVideo: inp.canDecode && common.sleep === null && phones.tiles.some((t) => t.phase === "running") ? noVideo(s) : null,
    zoom,
    layout,
    cards,
    panel,
    plan: layout
      ? phonesPlan({ state: s, phones, layout, dpr: inp.dpr, reducedMotion: inp.reducedMotion, noVideo: mirrorView === "mirror" ? heldTile!.id : null, budgetBps: inp.budgetBps, live: heldTile !== null })
      : BLANK_PLAN(s, inp.dpr),
    mirror,
    taps,
  };
}

function panelOf(
  s: ClientState,
  phones: Phones,
  t: PhoneTile,
  srvNow: number,
  online: boolean,
  takeover: TakeoverView,
  readouts: { video: StreamReadout | null; mirror: StreamReadout | null },
  mirrorUnavailable: string | null,
): PhonePanel {
  const lr = t.last_relaunch;
  const { steps, total } = lr ? timelineOf(lr.phases) : { steps: [], total: 0 };
  const running = t.phase === "running";
  const restoring = !running || (lr !== null && lr.first_frame_at === null);
  const restoredMs = lr !== null && lr.first_frame_at !== null ? lr.first_frame_at - lr.clicked_at : null;
  const restored = restoreText(t);
  const b = t.borrowed;
  const youHold = phones.tiles.find((x) => x.borrowed !== null && sameViewer(x.borrowed.viewer ?? null, s.you)) ?? null;
  let borrow: PhoneBorrowView;
  if (b !== null && sameViewer(b.viewer ?? null, s.you) && b.session !== undefined) {
    const left = Math.max(0, Math.ceil((b.until - srvNow) / 1000));
    borrow = {
      kind: "yours",
      session: b.session,
      countdown: `Returns in ${left} s`,
      // the phone's own list: what its host carries out (a tap is a click on the screen, not a button).
      // Robot Park (open_app) only brings Robot Park to the front: with it already there, the
      // phone would show no change, so it is offered while the browser is in front.
      actions: t.actions
        .filter((name) => name !== TAP)
        .map((name) => {
          const label = ACTION_LABELS[name] ?? name.replace(/_/g, " ");
          if (name === "open_app" && t.front === "app") return { name, label, disabled: true, title: "Robot Park is in front" };
          return { name, label, disabled: !online || !running };
        }),
      giveBack: "Give it back",
      views: TAKEOVER_VIEWS.map((v) => ({ ...v, pressed: v.name === takeover, disabled: mirrorUnavailable !== null && v.name !== "video" })),
      viewsNote: mirrorUnavailable,
      readouts: readoutRows(takeover, readouts.video, readouts.mirror),
    };
  } else if (b !== null) {
    borrow = { kind: "lent", text: `Borrowed by another viewer until ${fmt.utcClock(b.until)} UTC` };
  } else if (youHold !== null) {
    const note = `You are using ${phoneName(youHold)}. Give it back to take another.`;
    borrow = { kind: "free", button: { label: "Take over this phone", disabled: true }, note, blocked: note };
  } else if (!running) {
    const note = "It can be borrowed once it has restored.";
    borrow = { kind: "free", button: { label: "Take over this phone", disabled: true }, note, blocked: note };
  } else {
    const lentNow = `${phones.borrow.lent} of ${phones.borrow.cap} lent now.`;
    borrow = {
      kind: "free",
      button: { label: "Take over this phone", disabled: !online },
      note: `${t.actions.includes(TAP) ? "Fixed actions, and taps on the screen in Robot Park" : "Fixed actions only"}, for ${fmt.span(phones.claim_secs * 1000)}. ${lentNow}`,
      // the coordinator lends no more than the cap, and refuses a claim past it
      blocked: phones.borrow.lent >= phones.borrow.cap ? lentNow : null,
    };
  }
  const g = t.gpu;
  return {
    id: t.id,
    title: phoneName(t),
    stats: running ? statsOf(g, t.vm_stats, srvNow, s.clock.offsetMs !== null) : [],
    state: running ? (restored && !restored.restoring ? restored.text : "streaming") : restored?.text ?? phaseText(t.phase),
    rows: [
      { term: "GPU", value: g?.name ?? "none yet" },
      { term: "Place", value: t.place ?? "none yet" },
      { term: "VM", value: t.vm ?? "none yet" },
      { term: "Up for", value: lr?.first_frame_at != null && running ? fmt.span(srvNow - lr.first_frame_at) : "--" },
      { term: "Restored in", value: restoredMs === null ? "--" : tenths(restoredMs) },
      ...(t.error ? [{ term: "Error", value: t.error }] : []),
    ],
    restoreTitle: restoring && lr !== null ? "This restore" : "Last restore",
    restoreTotal: restoredMs !== null ? tenths(restoredMs) : restoring && lr ? fmt.raceClock(srvNow - lr.clicked_at) : "--",
    restoreNote: "From the click to the app's first frame, measured by the coordinator.",
    restoreNow: restoring ? `now: ${phaseText(t.phase)}` : "",
    timeline: steps.map((x) => ({ ...x, fraction: total > 0 ? x.fraction : 0 })),
    borrow,
    back: "Back to the phones",
  };
}
