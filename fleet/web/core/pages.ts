// Pages mode ("One VM per page", `?mode=pages`; PROTOCOL.md, "Pages mode"): the view model of
// the wall of pages. Pure: the page passes in the coordinator's state, the frame socket's state
// (core/pages-frames.ts), the images it has loaded and the time, and draws what comes back. Every
// word comes from core/pages-text.ts; every figure from the host's report (the frame socket's
// `stats` while it is open, else `/live`'s copy with its age). The page never counts messages
// to make a figure.

import { serverNow } from "./clock.ts";
import { hostNowOf, IMAGE_FAILURES_SAID, linkReach, SIDES, tileKey, type FramesState, type LinkState, type Mark, type Side, type TileImage } from "./pages-frames.ts";
import { darkTile, noVideo, type NoVideo } from "./novideo.ts";
import * as T from "./pages-text.ts";
import { sameViewer, type Renders, type RendersSide, type RendersTile } from "./protocol.ts";
import { RENDERS_REFERENCE } from "./renders-reference.gen.ts";
import type { ClientState } from "./store.ts";
import { sleepView, verifyView, type SleepView } from "./view.ts";

/** A tile's time is filled when its side is sooner on the page by more than this (the council's 10 percent). */
export const FILLED_PERCENT = 10;
/**
 * After a back-off a side holds its level this long before it tries one more render in flight
 * (fleet/core/src/renders_search.rs, `SearchParams::default().hold_ms`). A report says when the
 * hold ends (`search.hold_until`); for a host that does not, the page adds this to `backed_off.at`.
 */
export const SEARCH_HOLD_MS = 300_000;
/**
 * The socket's `stats` come about once a second; older than this, the page treats the socket as
 * silent (the client also closes it) and shows /live's report, with its age.
 */
export const PAGES_STATS_STALE_MS = 5000;
/** The strip's window: one time scale on every tile. */
export const STRIP_WINDOW_MS = 10_000;
/** Lanes the strip stacks renders in flight in. */
export const STRIP_LANES = 3;
/** The least time between two renders of one tile the page asks the host for, and the least between two images it fetches. */
export const WANT_MS = 500;
export const WANT_MS_PHONE = 2000;
export const IMAGE_CAP_MS = 1000;
export const IMAGE_CAP_MS_PHONE = 3000;

const n0 = (x: number) => x.toLocaleString("en-US", { maximumFractionDigits: 0 });
const n1 = (x: number) => x.toLocaleString("en-US", { minimumFractionDigits: 1, maximumFractionDigits: 1 });
const clock = (ms: number) => {
  const s = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
};
function ago(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 1) return T.NOT_IN_TEXT.justNow;
  if (s < 60) return T.NOT_IN_TEXT.ago(`${s} s`);
  if (s < 3600) return T.NOT_IN_TEXT.ago(`${Math.floor(s / 60)} min`);
  return T.NOT_IN_TEXT.ago(`${Math.floor(s / 3600)} h`);
}

export interface PagesInput {
  state: ClientState;
  /** Local Unix ms. */
  now: number;
  frames: FramesState;
  link: LinkState;
  /** By tile key: the images the page has fetched and loaded. */
  images: Record<string, TileImage>;
  /** The last `state.renders` this page saw, kept for when the coordinator sends none. */
  lastRenders: Renders | null;
  /** A phone-sized screen: it asks for less. */
  phone: boolean;
}

export interface MarkView {
  /** Where the render starts and how long it is, as shares of the strip's width. */
  x: number;
  w: number;
  lane: number;
  /** How much of `w`, from `x`, is the restore; null when the host did not say. */
  restore: number | null;
  kind: Mark["kind"];
}

export interface PageTileView {
  key: string;
  side: Side;
  page: string;
  url: string;
  name: string;
  aria: string;
  /** How long the last render took: the figure on the tile. */
  time: string | null;
  /** Its side is sooner on this page by more than FILLED_PERCENT. */
  filled: boolean;
  count: string;
  failed: string | null;
  /** The count line as drawn: the count, and the failed count beside it. */
  line: string[];
  /** What is happening, when the tile does not show a live image. */
  status: string | null;
  clock: string | null;
  /** How long a render has been out, over the last image. */
  rendering: string | null;
  /** The age of the report the numbers come from, when they are not the live ones. */
  age: string | null;
  img: string | null;
  /** The image is the last one seen, not live. */
  dim: boolean;
  marks: MarkView[];
  zoom: ZoomView;
}

/** A tile zoomed in on: how many VMs (or renders) drew the page so far, and the times of the render whose picture is shown. */
export interface ZoomView {
  /** What the control that opens it is called. */
  aria: string;
  rows: { label: string; value: string }[];
  note: string;
}

export interface SetupItem {
  text: string;
  /** A value shown as it came (an instance type), not a string of the page's. */
  data: boolean;
}

export interface HalfView {
  side: Side;
  name: string;
  header: string | null;
  notApplied: string | null;
  setupLabel: string;
  setup: SetupItem[];
  /** What was done to make this side fast, under its Setup list; the fcvm side only. */
  fast: { label: string; items: readonly string[]; gain: T.Linked; url: string } | null;
  key: string;
  tiles: PageTileView[];
}

export interface Pair {
  label: string;
  values: [string, string];
}

export interface CentreView {
  live: string | null;
  /** What is happening, when the host's socket is not open or there is no host. */
  status: string | null;
  age: string | null;
  /** The host's own reason for rendering nothing, as it gave it. */
  withheld: { text: string; data: true } | null;
  inFlight: (Pair & { limits: [string | null, string | null] }) | null;
  states: [string | null, string | null];
  backoffs: [string | null, string | null];
  sooner: (Pair & { of: string }) | null;
  rate: Pair | null;
  cpu: Pair | null;
  around: [string | null, string | null];
  failed: string | null;
  curve: { caption: string; sides: [CurveSideView, CurveSideView] } | null;
  legend: string[];
}

export interface ControlButton {
  name: string;
  label: string;
  pressed: boolean;
  disabled: boolean;
}

export interface ControlsView {
  placeholder: string;
  add: { label: string; disabled: boolean };
  clear: { label: string; disabled: boolean };
  maxChars: number;
  groups: { heading: string; buttons: ControlButton[] }[];
  /** Every control waits (offline, a change in flight, or this viewer's interval). */
  disabled: boolean;
  /** "One change every N s." while this viewer's interval holds the controls. */
  note: string | null;
  refused: string | null;
}

export interface CurveSideView {
  /** SVG polyline points on a 100 x 40 box: renders a second, and render time; null under two levels. */
  rate: string | null;
  time: string | null;
  /** What the side's curve waits for, while it has under two levels. */
  waiting: string | null;
}

export interface ReferenceView {
  heading: string;
  notLive: T.Linked;
  href: string;
  caption: string;
  sub: string;
  columns: [string, string];
  /** The held regime's rows; null when the reference has none, and `none` says so. */
  rows: Pair[] | null;
  none: string | null;
  line: T.Linked;
  build: T.Linked;
  buildHref: string;
}

export interface WhatIsView {
  label: string;
  lines: string[];
}

export interface PagesView {
  title: string;
  landing: string;
  landingPhone: string;
  switchLabel: string;
  online: boolean;
  /** Why there are no tiles to draw, when there are none. */
  empty: string | null;
  /** Why this page has no live images, when the coordinator gave it no place. */
  noVideo: NoVideo | null;
  halves: HalfView[];
  centre: CentreView;
  overlay: string | null;
  controls: ControlsView | null;
  reference: ReferenceView;
  whatIs: WhatIsView;
  sleep: SleepView | null;
  verify: ReturnType<typeof verifyView>;
  want: number;
  imageCapMs: number;
}

// ---- the recorded table ------------------------------------------------------------------

interface ReferenceSide {
  rendersPerS: number;
  pageMeanMs: number;
  cpuMsPerRender: number;
  inFlight: number;
  failed: number;
  renders: number;
}
/** The generated reference as the page reads it (core/renders-reference.gen.ts). */
export interface Reference {
  campaign: string;
  date: string;
  instanceType: string;
  kernel: string;
  regimes: { held?: { sides: { fcvm: ReferenceSide; kitesurf: ReferenceSide } } } & Record<string, unknown>;
}

/** The table under the wall: the reference's `held` regime, both sides at their limit; null without one. */
export function referenceRows(ref: Reference = RENDERS_REFERENCE): Pair[] | null {
  const held = ref.regimes.held;
  if (!held) return null;
  const f = held.sides.fcvm;
  const k = held.sides.kitesurf;
  return [
    { label: T.ROW_RATE, values: [n1(f.rendersPerS), n1(k.rendersPerS)] },
    { label: T.ROW_ONE_OF_EACH, values: [T.msText(n0(f.pageMeanMs)), T.msText(n0(k.pageMeanMs))] },
    { label: T.ROW_CPU, values: [T.msText(n0(f.cpuMsPerRender)), T.msText(n0(k.cpuMsPerRender))] },
    { label: T.ROW_IN_FLIGHT, values: [n0(f.inFlight), n0(k.inFlight)] },
    { label: T.ROW_FAILED, values: [T.ofCount(n0(f.failed), n0(f.renders)), T.ofCount(n0(k.failed), n0(k.renders))] },
  ];
}

export function referenceView(ref: Reference = RENDERS_REFERENCE): ReferenceView {
  const rows = referenceRows(ref);
  return {
    heading: T.RECORDED_RUNS,
    notLive: T.NOT_LIVE,
    href: T.REPORT_URL,
    caption: T.TABLE_CAPTION,
    sub: T.tableSub(ref.campaign, ref.date, ref.instanceType, ref.kernel),
    columns: [T.SIDE_NAMES.fcvm, T.SIDE_NAMES.kitesurf],
    rows,
    none: rows === null ? T.NO_RECORDED_RUN : null,
    line: T.HOSTED_LINE,
    build: T.BUILD_LINE,
    buildHref: T.BUILD_URL,
  };
}

/**
 * A side's curve as SVG polyline points on a 100 x 40 box: renders a second and render time,
 * each scaled to its own largest value. Maxima by a loop (a spread of a long list throws), and a
 * scale of at least 1, so levels or values that are all 0 give no NaN.
 */
export function curveLines(points: readonly { in_flight: number; renders_per_s: number; render_ms: number }[]): { rate: string; time: string } | null {
  if (points.length < 2) return null;
  let maxX = 0;
  let maxR = 0;
  let maxM = 0;
  for (const p of points) {
    if (p.in_flight > maxX) maxX = p.in_flight;
    if (p.renders_per_s > maxR) maxR = p.renders_per_s;
    if (p.render_ms > maxM) maxM = p.render_ms;
  }
  const sx = maxX > 0 ? maxX : 1;
  const sr = maxR > 0 ? maxR : 1;
  const sm = maxM > 0 ? maxM : 1;
  const x = (v: number) => (4 + (Math.max(0, v) / sx) * 92).toFixed(1);
  const y = (v: number) => (36 - (Math.max(0, v)) * 32).toFixed(1);
  const line = (f: (p: (typeof points)[number]) => number) => points.map((p) => `${x(p.in_flight)},${y(f(p))}`).join(" ");
  return { rate: line((p) => p.renders_per_s / sr), time: line((p) => p.render_ms / sm) };
}

function curveSide(points: readonly { in_flight: number; renders_per_s: number; render_ms: number }[]): CurveSideView {
  const c = curveLines(points);
  return c === null ? { rate: null, time: null, waiting: T.NOT_IN_TEXT.curveWaiting } : { ...c, waiting: null };
}

// ---- pieces -------------------------------------------------------------------------------

/** Each side's mark positions on the strip, stacked in lanes where renders overlap. */
export function pageMarksOf(marks: readonly Mark[], hostNow: number | null): MarkView[] {
  if (hostNow === null) return [];
  const from = hostNow - STRIP_WINDOW_MS;
  const laneEnd: number[] = Array.from({ length: STRIP_LANES }, () => -Infinity);
  const out: MarkView[] = [];
  // a skipped mark sits just before the render that reported it, one tick apart
  let skippedRun = 0;
  for (let i = 0; i < marks.length; i++) {
    const m = marks[i]!;
    if (m.kind === "skipped") {
      skippedRun++;
      continue;
    }
    const start = m.at - m.ms;
    const tick = STRIP_WINDOW_MS / 100;
    for (let j = skippedRun; j > 0; j--) {
      const at = start - j * tick;
      if (at >= from) out.push({ x: (at - from) / STRIP_WINDOW_MS, w: 0, lane: 0, restore: null, kind: "skipped" });
    }
    skippedRun = 0;
    if (m.at < from) continue;
    let lane = laneEnd.findIndex((e) => e <= start);
    if (lane < 0) lane = STRIP_LANES - 1;
    laneEnd[lane] = m.at;
    const x0 = Math.max(0, (start - from) / STRIP_WINDOW_MS);
    const x1 = Math.min(1, (m.at - from) / STRIP_WINDOW_MS);
    const restored = m.restoreMs === null ? null : Math.min(x1, (start + m.restoreMs - from) / STRIP_WINDOW_MS);
    out.push({ x: x0, w: Math.max(0, x1 - x0), lane, restore: restored === null ? null : Math.max(0, restored - x0), kind: m.kind });
  }
  return out;
}

/** For each page, which side is sooner by more than FILLED_PERCENT, from the last render time each tile shows. */
function soonerBy(lastMs: (side: Side, page: string) => number | null, pages: readonly string[]): Map<string, Side | null> {
  const out = new Map<string, Side | null>();
  for (const p of pages) {
    const [f, k] = [lastMs("fcvm", p), lastMs("kitesurf", p)];
    let s: Side | null = null;
    if (f !== null && k !== null && f > 0 && k > 0) {
      const t = 1 + FILLED_PERCENT / 100;
      if (k > f * t) s = "fcvm";
      else if (f > k * t) s = "kitesurf";
    }
    out.set(p, s);
  }
  return out;
}

/**
 * The zoomed tile's figures. The times are of the render whose picture is shown (`drawn`), and are
 * left out when the page no longer holds them: another render's are not put under it. With no
 * picture yet, the last render's total (`lastMs`) stands alone.
 */
function zoomRows(side: Side, count: string, drawn: Mark | null, lastMs: number | null, otherMs: number | null): ZoomView["rows"] {
  const rows = [{ label: side === "fcvm" ? T.ZOOM_VM : T.ZOOM_RENDER, value: count }];
  const ms = (label: string, v: number) => rows.push({ label, value: T.msText(n0(v)) });
  if (drawn !== null && drawn.restoreMs !== null && drawn.restoreMs > 0) {
    ms(T.ZOOM_RESTORED, drawn.restoreMs);
    ms(T.ZOOM_DRAWN, Math.max(0, drawn.ms - drawn.restoreMs));
  }
  const total = drawn?.ms ?? lastMs;
  if (total !== null) ms(T.ZOOM_TOTAL, total);
  // beside this side's own total only: alone it would read as this picture's
  if (total !== null && otherMs !== null) ms(T.zoomOther(T.SIDE_NAMES[side === "fcvm" ? "kitesurf" : "fcvm"]), otherMs);
  return rows;
}

function stateLine(sd: RendersSide | undefined, hostNow: number | null): string | null {
  if (!sd) return null;
  const s = sd.search;
  if (s.phase === "adding") return T.ADDING;
  if (s.phase !== "holding") return null;
  const b = s.backed_off;
  const end = s.hold_until ?? (b !== null ? b.at + SEARCH_HOLD_MS : null);
  if (end !== null && hostNow !== null && hostNow < end) {
    const m = Math.max(1, Math.ceil((end - hostNow) / 60_000));
    return T.holdLine(n0(s.in_flight), n0(s.in_flight + 1), String(m));
  }
  return T.holdingAt(n0(s.in_flight));
}

function backoffLine(sd: RendersSide | undefined): string | null {
  const b = sd?.search.backed_off ?? null;
  if (b === null) return null;
  if (b.cause === "render_time" && b.ratio !== null) return T.backedOffTime(n0(b.from), n0((b.ratio - 1) * 100));
  if (b.cause === "cpu_pressure") return T.backedOffCpus(n0(b.from));
  return null;
}

/**
 * A half's Setup list: TEXT.md's items, each from the host's `build` name for it (PROTOCOL.md,
 * "Pages mode", `build` names), overridden by the side's live `setup` under the same name. An
 * item the host sends no value for is left out: memory, workerd's version, the replay's protocol
 * and the warm-up renders have no name today.
 */
function setupOf(side: Side, r: Renders, sd: RendersSide | undefined): SetupItem[] {
  const v: Record<string, string> = { ...r.build, ...(sd?.setup ?? {}) };
  const items: SetupItem[] = [];
  const add = (text: string | null, data = false) => {
    if (text !== null) items.push({ text, data });
  };
  const has = (k: string) => (v[k] !== undefined && v[k] !== "" ? v[k]! : null);
  const map = (k: string, f: (x: string) => string) => {
    const x = has(k);
    return x === null ? null : f(x);
  };
  if (side === "fcvm") {
    add(map("vcpus", T.setupVcpu));
    add(map("page_size", T.setupPageSize));
    add(T.setupOneSnapshot(n0(r.pages.length)));
    add(map("kernel", T.setupKernel));
    add(map("fcvm_commit", T.setupFcvm));
  } else {
    add(map("kitesurf_commit", (c) => T.setupCommit(c.slice(0, 12))));
    add(T.SETUP_RELEASE);
    if (sd?.engines !== null && sd?.engines !== undefined) add(T.setupEngines(sd.engines));
    const mib = has("recycle_mib");
    if (mib !== null && Number.isFinite(Number(mib))) add(T.setupRecycled(String(Math.round((Number(mib) / 1024) * 10) / 10)));
  }
  if (sd) add(T.setupInFlight(n0(sd.search.in_flight)));
  add(T.setupPinned(n0(r.cpus)));
  add(has("instance_type"), true);
  return items;
}

/** This viewer's latest committed change that the interval counts, by the coordinator's clock: a clear is none. */
function lastChangeAt(s: ClientState): number | null {
  let best: number | null = null;
  for (const a of s.accepted?.actions ?? []) {
    if (!a.name.startsWith("renders_") || a.name === "renders_clear" || a.outcome === "refused" || !sameViewer(a.viewer, s.you)) continue;
    if (best === null || a.at > best) best = a.at;
  }
  return best;
}

function controlsOf(s: ClientState, r: Renders, srvNow: number, overlayOn: boolean, current: string | null): ControlsView {
  const pending = s.pending.some((p) => p.intent.name.startsWith("renders_"));
  const last = lastChangeAt(s);
  // How long this viewer's interval still holds the controls: over 0 while it does.
  // No longer than the interval: before the first clock sample this browser's clock may be behind.
  const lockedMs = last === null ? 0 : Math.min(r.change_interval_s * 1000, last + r.change_interval_s * 1000 - srvNow);
  const locked = lockedMs > 0;
  const disabled = s.connection !== "open" || pending || locked;
  const group = (heading: string, names: readonly string[]) => ({
    heading,
    buttons: names.flatMap((name) => {
      const label = T.TRANSFORM_LABELS[name];
      return label === undefined ? [] : [{ name, label, pressed: current === name, disabled }];
    }),
  });
  let refused: string | null = null;
  for (let i = s.notices.length - 1; i >= 0; i--) {
    const n = s.notices[i]!;
    if (n.kind === "refused" && n.intent.startsWith("renders_")) {
      // The two rate limits read in plain words, and beside the countdown only for a Clear, which
      // the countdown does not hold; any other refusal says why the change was not shown.
      const mine = /^one change every (\d+) s$/.exec(n.reason ?? "");
      const anyones = /^the pages changed less than \d+ s ago; try again$/.test(n.reason ?? "");
      if (mine || anyones) refused = locked && n.intent !== "renders_clear" ? null : mine ? T.oneChangeEvery(mine[1]!) : T.JUST_CHANGED;
      else refused = T.notShown(n.reason ?? "refused");
      break;
    }
  }
  return {
    placeholder: T.PLACEHOLDER,
    add: { label: T.ADD, disabled },
    clear: { label: T.CLEAR, disabled: s.connection !== "open" || pending || !overlayOn },
    maxChars: r.max_overlay_chars,
    groups: [group(T.GROUP_BOTH, r.transforms.both), group(T.GROUP_CHROMIUM, r.transforms.chromium_only)],
    disabled,
    note: locked ? T.lockedNote(n0(r.change_interval_s), n0(Math.ceil(lockedMs / 1000))) : null,
    refused,
  };
}

// ---- the view -------------------------------------------------------------------------------

export function pagesView(inp: PagesInput): PagesView {
  const s = inp.state;
  const online = s.connection === "open";
  const srvNow = serverNow(s.clock, inp.now);
  const st = s.accepted;
  const current = st?.renders ?? null;
  const r = current ?? inp.lastRenders;
  const reach = linkReach(inp.link);
  const statsFresh = inp.frames.statsAt !== null && inp.now - inp.frames.statsAt <= PAGES_STATS_STALE_MS;
  const fromSocket = reach === "open" && inp.frames.stats !== null && statsFresh && current !== null;
  const report = fromSocket ? inp.frames.stats : (r?.report ?? null);
  // How old the numbers are when they are not the socket's: the coordinator's copy's age.
  const reportAge = !fromSocket && r !== null && r.report_at !== null ? Math.max(0, srvNow - r.report_at) : null;
  const hostNow = hostNowOf(inp.frames, inp.now) ?? (report !== null && reportAge !== null ? report.at + reportAge : null);
  const overlay = current?.overlay && current.overlay.until > srvNow ? current.overlay : null;
  const chromiumOnly = overlay !== null && overlay.chromium_only && overlay.transform !== null;
  // The renders host is no host of the wall's (PROTOCOL.md, "Pages mode"): its notice is in this section only.
  const draining = current?.draining === true;
  const asleep = st !== null && st.fleet.power.state !== "awake";
  // No socket is tried without the coordinator's admission: a page it gave no place says that. One
  // that has not heard yet waits, and so does one just seated, whose socket opens after it draws.
  const hosted = current !== null && !asleep;
  const unseated = hosted ? darkTile(s) : null;
  const named = current !== null && (current.frame_url !== null || current.frame_url_v4 !== null);
  const waiting = hosted && unseated === null && reach === "none" && (named || s.admission === null);
  // The words a tile and the centre use when the host's socket is not open.
  const cut = current === null || asleep || reach === "unreachable" || reach === "none" || (draining && reach !== "open");
  const sleep = st === null ? null : sleepView(st, srvNow, online, s.pending.some((p) => p.intent.name === "wake"));
  const pages = r?.pages ?? [];

  const empty =
    st === null
      ? s.connection === "closed"
        ? T.NOT_IN_TEXT.cannotReachFleet
        : T.NOT_IN_TEXT.connecting
      : r === null
        ? T.NOT_IN_TEXT.noHost
        : r.pages.length === 0
          ? T.NOT_IN_TEXT.noPages
          : null;

  /** How long a tile's last render took: the socket's figure while it is open, else the report's. */
  const lastMsOf = (side: Side, page: string): number | null =>
    (fromSocket || reach === "open" ? inp.frames.tiles[tileKey(side, page)]?.ms : undefined) ?? report?.tiles.find((t) => t.page === page && t.side === side)?.last_ms ?? null;
  const sooner = soonerBy(lastMsOf, pages.map((p) => p.id));

  const tileOf = (side: Side, page: { id: string; url: string }): PageTileView => {
    const key = tileKey(side, page.id);
    const rt: RendersTile | undefined = report?.tiles.find((t) => t.page === page.id && t.side === side);
    const fr = fromSocket || reach === "open" ? inp.frames.tiles[key] : undefined;
    const img = inp.images[key];
    const src = img?.loadedSrc ?? null;
    const lastMs = lastMsOf(side, page.id);
    // The render the picture on the tile came from: the page fetches fewer pictures than there are renders.
    const drawn = img?.loaded ? ([...(fr?.marks ?? [])].reverse().find((m) => m.sha === img.loaded) ?? null) : null;
    const across: Side = side === "fcvm" ? "kitesurf" : "fcvm";
    // the time on that side's own tile
    const otherMs = chromiumOnly ? null : lastMsOf(across, page.id);
    // The host says so of a render that has been out for 2 s.
    const since = reach === "open" ? inp.frames.rendering[key] : undefined;
    const outFor = since !== undefined && hostNow !== null ? Math.floor((hostNow - since) / 1000) : 0;
    const rendering = outFor >= 1 ? T.NOT_IN_TEXT.renderingFor(n0(outFor)) : null;
    let status: string | null = null;
    let tileClock: string | null = null;
    if (side === "kitesurf" && rt?.state === "unsupported" && rt.reason) status = T.unsupported(rt.reason);
    else if (unseated !== null) status = unseated;
    else if (cut && !waiting) status = T.UNREACHABLE;
    // a fetch that failed: said at once with no image yet, else after IMAGE_FAILURES_SAID in a row, over the image kept
    else if (img !== undefined && img.failures > 0 && (src === null || img.failures >= IMAGE_FAILURES_SAID)) status = T.UNREACHABLE;
    else if (rt?.state === "stopped") {
      const since = rt.last_at ?? report?.sides[side]?.since ?? null;
      status = T.stoppedFor(n0(since !== null && hostNow !== null ? Math.max(0, (hostNow - since) / 1000) : 0));
    } else if (src === null) {
      status = rendering ?? T.WAITING;
      tileClock = waiting || rendering !== null ? null : clock(inp.now - inp.link.since);
    }
    const done = rt?.done ?? 0;
    const count = side === "fcvm" ? T.vmCount(n0(done)) : T.renderCount(n0(done));
    const time = lastMs !== null ? T.msText(n0(lastMs)) : null;
    const failed = rt && rt.failed > 0 ? T.failedCount(n0(rt.failed)) : null;
    return {
      key,
      side,
      page: page.id,
      url: page.url,
      name: T.tileName(page.id),
      aria: T.tileAria(page.id),
      time,
      filled: !chromiumOnly && sooner.get(page.id) === side,
      count,
      failed,
      line: [count, ...(failed !== null ? [failed] : [])],
      status,
      clock: tileClock,
      rendering: status === null ? rendering : null,
      age: status !== null && reportAge !== null && rt ? ago(reportAge) : null,
      img: src,
      dim: (status === T.UNREACHABLE || (unseated !== null && status === unseated)) && src !== null,
      marks: fr ? pageMarksOf(fr.marks, hostNowOf(inp.frames, inp.now)) : [],
      zoom: { aria: T.zoomIn(page.id, T.SIDE_NAMES[side]), rows: zoomRows(side, n0(done), drawn, src === null ? lastMs : null, otherMs), note: side === "fcvm" ? T.ZOOM_FCVM : T.ZOOM_KITESURF },
    };
  };

  const sides = report?.sides ?? {};
  const halves: HalfView[] = r === null || r.pages.length === 0
    ? []
    : SIDES.map((side) => {
        const sd = sides[side];
        const vcpus = sd?.setup["vcpus"] ?? r.build["vcpus"] ?? null;
        return {
          side,
          name: T.SIDE_NAMES[side],
          header: side === "fcvm" ? (vcpus !== null ? T.fcvmHeader(vcpus) : null) : T.KITESURF_HEADER,
          notApplied: side === "kitesurf" && chromiumOnly ? T.notApplied(T.TRANSFORM_LABELS[overlay!.transform!] ?? overlay!.transform!) : null,
          setupLabel: T.SETUP,
          setup: setupOf(side, r, sd),
          fast: side === "fcvm" ? { label: T.FAST, items: T.FAST_ITEMS, gain: T.FAST_GAIN, url: T.BUILD_URL } : null,
          key: side === "fcvm" ? T.KEY_FCVM : T.KEY_KITESURF,
          tiles: r.pages.map((p) => tileOf(side, p)),
        };
      });

  const f = sides["fcvm"];
  const k = sides["kitesurf"];
  const pair = <X>(g: (x: RendersSide) => X | null): [X | null, X | null] => [f ? g(f) : null, k ? g(k) : null];
  const both = (label: string, g: (x: RendersSide) => string | null): Pair | null => {
    const [a, b] = pair(g);
    return a !== null && b !== null ? { label, values: [a, b] } : null;
  };
  const counts = [...sooner.values()];
  const failedTotal = (x: RendersSide) => [n0(x.failed), n0(x.done + x.failed)] as const;
  const centre: CentreView = {
    live: r !== null && report !== null ? T.live(n0(r.cpus)) : null,
    status: r === null ? null : unseated !== null ? unseated : waiting ? T.WAITING : cut ? T.UNREACHABLE : report === null ? T.WAITING : null,
    // the figures are /live's copy whenever they are not the socket's: say how old
    age: reportAge !== null && report !== null ? ago(reportAge) : null,
    withheld: report?.withheld ? { text: report.withheld, data: true } : null,
    inFlight: f && k ? { label: T.IN_FLIGHT, values: [n0(f.search.in_flight), n0(k.search.in_flight)], limits: pair((x) => (x.search.limit !== null ? T.limitFound(n0(x.search.limit)) : null)) } : null,
    states: [stateLine(f, hostNow), stateLine(k, hostNow)],
    backoffs: [backoffLine(f), backoffLine(k)],
    sooner: chromiumOnly || report === null || pages.length === 0 ? null : { label: T.SOONER_ON, values: [n0(counts.filter((x) => x === "fcvm").length), n0(counts.filter((x) => x === "kitesurf").length)], of: T.ofPages(n0(pages.length)) },
    rate: chromiumOnly ? null : both(T.RENDERS_A_SECOND, (x) => n1(x.renders_per_s)),
    cpu: chromiumOnly ? null : both(T.CPU_PER_RENDER, (x) => (x.cpu_ms_per_render !== null ? T.msText(n0(x.cpu_ms_per_render)) : null)),
    around: [f ? T.microVms(n0(f.done + f.failed)) : null, k && k.engines !== null ? T.engines(n0(k.engines)) : null],
    failed: f && k ? T.failedLine(...failedTotal(f), ...failedTotal(k)) : null,
    curve: f && k ? { caption: T.CURVE_CAPTION, sides: [curveSide(f.search.curve), curveSide(k.search.curve)] } : null,
    legend: [T.LEGEND_TIME, T.legendFilled(String(FILLED_PERCENT)), T.LEGEND_STRIP],
  };

  const label = (name: string | null) => (name === null ? null : (T.TRANSFORM_LABELS[name] ?? null));
  return {
    title: T.TITLE,
    landing: T.LANDING,
    landingPhone: T.LANDING_PHONE,
    switchLabel: T.SWITCH,
    online,
    empty,
    noVideo: hosted ? noVideo(s) : null,
    halves,
    centre,
    overlay: overlay !== null && (overlay.text !== null || overlay.transform !== null) ? T.band(overlay.text, label(overlay.transform), n0(Math.ceil((overlay.until - srvNow) / 1000))) : null,
    controls: current !== null ? controlsOf(s, current, srvNow, overlay !== null, overlay?.transform ?? null) : null,
    reference: referenceView(),
    whatIs: {
      label: T.WHAT_IS,
      lines: [
        ...(pages.length > 0 ? [T.whatIs1(n0(pages.length))] : []),
        T.WHAT_IS_2,
        T.WHAT_IS_3,
        ...(r !== null ? [T.whatIs4(n0(r.cpus), n0(SEARCH_HOLD_MS / 60_000))] : []),
        T.WHAT_IS_OVERLAY,
      ],
    },
    sleep,
    verify: verifyView(s),
    want: inp.phone ? WANT_MS_PHONE : WANT_MS,
    imageCapMs: inp.phone ? IMAGE_CAP_MS_PHONE : IMAGE_CAP_MS,
  };
}

/** The tile keys and their pages, in the wall's order, for the client's image fetches. */
export function tileKeys(r: Renders | null): { key: string; side: Side; page: string }[] {
  if (r === null) return [];
  return SIDES.flatMap((side) => r.pages.map((p) => ({ key: tileKey(side, p.id), side, page: p.id })));
}
