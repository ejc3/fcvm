// View models: everything the page draws, every word it shows, every number it
// prints. React and the frame drawer read these and compute nothing themselves.

import { hasAwsHalf } from "./aws.ts";
import { serverNow } from "./clock.ts";
import { STARTS_BOOT_STEPS } from "./starts-notice.ts";
import * as fmt from "./format.ts";
import {
  DETAIL_TILE_PX,
  STREAM_HEIGHTS,
  boxesMeet,
  fitContain,
  layoutMosaic,
  layoutZoom,
  rectOnScreen,
  snap,
  streamHeightFor,
  seamSegments,
  tileAspectOf,
  tileAt,
  zoomTarget,
  type Box,
  type MosaicLayout,
  type PlacedTile,
  type Segment,
  type ZoomInsets,
  type ZoomLayout,
  type ZoomStep,
} from "./layout.ts";
import { FAMILY_PROBE_ATTEMPTS, FAMILY_PROBE_MS, frameSocketUrl, streamUrl, type Family } from "./net.ts";
import { broadcastToggle, watchesBroadcast, type BroadcastToggle } from "./broadcast.ts";
import { fitBandwidth, type StreamAsk } from "./bandwidth.ts";
import { suggestMode } from "./mode.ts";
import { FRAME_RATE, sameViewer, WAKE_PHASES, type Action, type Aggregate, type Backing, type FleetState, type Half, type IntentMsg, type Nudges, type RaceRecord, type Rect, type Tile } from "./protocol.ts";
import { KIND_TAG, NOT_AWAKE_NOTE, raceOnImage, resultLine, runningRace, scoreView, type RaceOnImage, type ScoreView } from "./race.ts";
import { sceneUnixMs } from "./scene.ts";
import { reelStill, reelView, type ReelMeta, type ReelView } from "./reel.ts";
import { ownAutopilot, type ClientState, type FrameStats, type GpuSample, type Notice, type StreamMode, type TileFrameStats } from "./store.ts";
import { sceneAgeMs } from "./lag.ts";
import { landingView, type LandingView } from "./landing.ts";

export const SITE = "fcvm.dev";
export const TITLE = "Every GPU, live";
/** The tag on each half of the image: who it is, and how its VMs start. */
export const SIDE_TAGS: Record<Half, { tag: string; text: string }> = {
  fcvm: { tag: "FCVM", text: "restored from a snapshot" },
  ec2: { tag: "EC2", text: "launched from an AMI" },
};
export const CAPTIONS: Record<Backing, string> = {
  fcvm: "a fresh VM restored from a snapshot on a running host, GPU reset",
  ec2: "a fresh EC2 instance launched from an AMI",
  lambda: "a new Lambda environment on a GPU instance already running",
};
export const NO_FLEET = "FLEET_COORD_URL is not set, so this page has no fleet to show.";

export const COLORS = {
  fcvm: { accent: "#7CC4FF", soft: "#CFE8FF", darkOutline: "#1E3A52" },
  ec2: { accent: "#F5A524", soft: "#FFE2B0", darkOutline: "#4A3410" },
  lambda: { accent: "#C9A2FF", soft: "#EADCFF", darkOutline: "#3A2A55" },
} as const;

export const KIND_NAME: Record<Backing, string> = { fcvm: "fcvm VM", ec2: "EC2 instance", lambda: "Lambda environment" };

/** A dark-out fades in over this long when the viewer asks for less motion (no flash). */
export const REDUCED_MOTION_DARK_FADE_MS = 700;
/** A tile lent to a visitor fades out of the image over this long, so the change reads. */
export const BORROW_FADE_MS = 1200;

const PHASE_TEXT: Record<string, string> = {
  running: "streaming",
  relaunching: "restart sent",
  requested: "restart sent",
  stopping: "stopping the old VM",
  restoring: "restoring the snapshot",
  starting: "starting the renderer",
  pending: "waiting for its host",
  waiting_capacity: "AWS had no spot GPU",
  failed: "failed",
};

/**
 * The parts of a restart, in the order they run, with the label each gets. The
 * coordinator reports `<part>_ms`; `restore_ms` contains `gpu_ms`, so the
 * timeline shows the restore without the GPU and the GPU after it. `total_ms`
 * and `ack_ms` are sums or other clocks, and the renderer's own startup times
 * are counted from its process start, inside `container_ms` and `first_frame_ms`:
 * none of them is a part.
 */
const PART_ORDER: [string, string][] = [
  ["capacity_wait_ms", "waited for spot capacity"],
  ["teardown_ms", "old VM stopped"],
  ["restore_ms", "snapshot restored"],
  ["gpu_ms", "GPU reset and driver loaded"],
  ["launch_ms", "instance launched"],
  ["ready_ms", "instance boot to first frame"],
  ["container_ms", "renderer started"],
  ["first_frame_ms", "first frame"],
];
const NOT_PARTS = new Set(["total_ms", "ack_ms", "renderer_gpu_ready_ms", "renderer_first_frame_ms"]);

/** The parts of a restart's timings, in order, as [key, label, ms]. */
export function relaunchParts(phases: Record<string, number>): [string, string, number][] {
  const out: [string, string, number][] = [];
  const restore = phases["restore_ms"];
  const gpu = phases["gpu_ms"];
  for (const [k, label] of PART_ORDER) {
    let ms = phases[k];
    if (ms === undefined) continue;
    if (k === "restore_ms" && gpu !== undefined && restore !== undefined) ms = Math.max(0, restore - gpu);
    out.push([k, label, ms]);
  }
  for (const [k, ms] of Object.entries(phases)) {
    if (NOT_PARTS.has(k) || PART_ORDER.some(([p]) => p === k)) continue;
    out.push([k, k.replace(/_ms$/, "").replace(/_/g, " "), ms]);
  }
  return out;
}

/** A Lambda tile's phases in its own words: a restart publishes a new version of its function. */
const LAMBDA_PHASE_TEXT: Record<string, string> = {
  launching: "publishing a new version",
  waiting_capacity: "Lambda is starting a GPU instance",
  starting: "waiting for its new environment",
};

export function phaseText(phase: string, half: Backing = "fcvm"): string {
  return (half === "lambda" ? LAMBDA_PHASE_TEXT[phase] : undefined) ?? PHASE_TEXT[phase] ?? phase.replace(/_/g, " ");
}

/** The name a viewer reads for a tile: "fcvm VM 3", "EC2 VM 3", "Lambda VM 1". */
export function tileName(t: { id: string; half: Backing }): string {
  const k = /:(\d+)$/.exec(t.id)?.[1];
  return k === undefined ? t.id : `${KIND_TAG[t.half]} VM ${k}`;
}

/** A renderer under this rate skips slots, and the wall drops to its rate. */
const SLOW_RENDERER_FPS = 29;

/**
 * The stream stats' line on the wall's rate. The page shows every tile at one scene time
 * (core/sync.ts), so the wall moves at its slowest renderer's rate; a renderer that has
 * dropped under SLOW_RENDERER_FPS (its own `/health` fps, as the coordinator reports it) is
 * named. Empty until the drawer reports a rate.
 */
export function wallRateLine(frames: FrameStats | null, tiles: readonly Tile[]): string {
  if (frames === null || frames.wallFps === undefined) return "";
  const wall = `wall ${Math.round(frames.wallFps)} fps`;
  let slow: Tile | null = null;
  for (const t of tiles) {
    if (!isLive(t) || t.fps === null || t.fps <= 0) continue;
    if (slow === null || t.fps < slow.fps!) slow = t;
  }
  return slow !== null && slow.fps! < SLOW_RENDERER_FPS ? `${wall} · held back by ${tileName(slow)} at ${Math.round(slow.fps!)} fps` : wall;
}

/** A viewer as the activity feed names it. */
export function viewerName(v: string | null, you: string | null): string {
  if (v === null || v === "") return "someone";
  if (sameViewer(v, you)) return "you";
  if (v === "schedule") return "the schedule";
  const k = /(\d+)$/.exec(v)?.[1];
  return k === undefined ? v : `viewer ${k}`;
}

export interface WallInput {
  state: ClientState;
  /** Local Unix ms. */
  now: number;
  dpr: number;
  /** Where the image and its captions may go, measured by the page. */
  mosaicArea: Box | null;
  /**
   * The zoom between the wall and an opened VM as the page animates it. Absent, an opened VM
   * (ui.focusId) is shown fully zoomed.
   */
  zoom?: ZoomStep | null;
  /** Where an opened VM may fill: the viewport (mosaicArea when absent). */
  zoomArea?: Box | null;
  /** Room an opened VM leaves for the page's controls (zoomInsetsFor(phone, 0) when absent). */
  zoomInsets?: ZoomInsets;
  /** Where the viewer's own GPU is drawn, measured by the page. */
  ownArea?: Box | null;
  /** WebCodecs H.264 is available. */
  canDecode: boolean;
  phone: boolean;
  /** The viewer asked for less motion. */
  reducedMotion?: boolean;
  /** The browser's downlink estimate (Mbit/s), when it gives one. */
  downlinkMbps?: number | null;
  /** Share of drawn tiles behind the common t lately, in direct mode. */
  lateShare?: number | null;
  /** Boxes the hover label must not cover, measured by the page. */
  avoid?: Box[];
  /** The controls drawn over the image (the top row, the bottom strip), measured by the page. */
  hud?: Box[];
  /** The hover label's measured size. */
  labelSize?: { w: number; h: number };
  /** The direct streams' bandwidth budget, bits per second (BANDWIDTH_BUDGET_BPS when absent). */
  budgetBps?: number;
  /** The coordinator's poster URL. */
  poster?: string | null;
  /** Where the video's files are served from, and what its metadata says. */
  media?: { base: string; meta: ReelMeta | null | undefined };
  /** The browser asks to save data. */
  saveData?: boolean;
  /** In broadcast mode, how far the frame on screen is behind the coordinator (ms), once one is shown. */
  broadcastLatencyMs?: number | null;
}

// ---- tiles -------------------------------------------------------------------

export interface HoverLabel {
  id: string;
  kind: string;
  gpu: string;
  host: string;
  last: string;
}

/** What a dark tile shows instead of a clock: how far its restart is, or what is wrong. */
export interface Glyph {
  kind: "progress" | "failed" | "capacity" | "empty" | "borrowed";
  /** Steps of a restart in this half, and how many are done. */
  steps: number;
  done: number;
}

export interface TileView {
  id: string;
  name: string;
  half: Backing;
  box: Box | null;
  accent: string;
  /** Drawn dark, with its glyph and phase over it. */
  dark: boolean;
  /**
   * Where a dark tile's glyph and phase go: the tallest band of its box that no control
   * drawn over the image covers (clearBand), or null when the controls cover all of it.
   */
  content: Box | null;
  /** Hatched: EC2 waiting for spot capacity, or an fcvm place waiting for a host AWS has not supplied. */
  hatch: boolean;
  glyph: Glyph;
  /** One line over a dark tile: the phase, or the failure. */
  phase: string;
  /** A second line for a failure: "retrying in 0:12". */
  detail: string;
  darkOutline: string;
  /** Leaves the image slowly (lent to a visitor), whatever the motion setting. */
  slowFade: boolean;
  /** Shown dimmed: behind the common time. */
  behind: boolean;
  ariaLabel: string;
  hover: HoverLabel;
  stats: string[];
  /** While a race runs and this tile is still dark: its own clock since the race began, or "". */
  clock: string;
  /** Once it has relit in the running race: its measured time, big for CHIP_FRESH_MS, then in its corner. */
  chip: { text: string; fresh: boolean } | null;
}

/** A relit tile's time stays big this long before it moves to the tile's corner. */
export const CHIP_FRESH_MS = 3000;

const STEPS: Record<Backing, Record<string, number>> = {
  fcvm: { relaunching: 0, requested: 0, stopping: 1, restoring: 2, starting: 3 },
  ec2: { relaunching: 0, requested: 0, stopping: 0, waiting_capacity: 0, pending: 1, starting: 2 },
  // A new version is published, Lambda places its environment, the renderer comes up.
  lambda: { relaunching: 0, requested: 0, launching: 0, waiting_capacity: 1, starting: 2 },
};
const STEP_COUNT: Record<Backing, number> = { fcvm: 4, ec2: 3, lambda: 3 };

function relaunchMs(t: Tile): number | null {
  const lr = t.last_relaunch;
  if (!lr || lr.first_frame_at === null) return null;
  return lr.first_frame_at - lr.clicked_at;
}

function pendingRelaunch(pending: readonly IntentMsg[], t: Tile): boolean {
  return pending.some((i) => (i.name === "relaunch" && i.args["tile"] === t.id) || i.name === "restart_now");
}

/** Running with a renderer to connect to, over either family (the overlays follow this). */
function isLive(t: Tile): boolean {
  return t.phase === "running" && (t.frame_url !== null || t.frame_url_v4 !== null);
}

function glyphFor(t: Tile, phase: string): Glyph {
  const steps = STEP_COUNT[t.half];
  if (phase === "borrowed" || (t.borrowed !== null && phase !== "running")) return { kind: "borrowed", steps, done: 0 };
  if (phase === "failed" || t.failure) return { kind: "failed", steps, done: 0 };
  if (phase === "waiting_capacity") return { kind: t.half === "fcvm" ? "empty" : "capacity", steps, done: 0 };
  const step = STEPS[t.half][phase];
  return { kind: "progress", steps, done: step ?? 0 };
}

/** What an fcvm place with no GPU says once nothing of the wake is still coming up (awaitsAwsGpu). */
export const NO_AWS_GPU = "AWS had no GPU";

/**
 * Whether the fcvm places with no GPU wait on AWS: the fleet wakes from zero (it has woken
 * before), is awake, and every host its wake launched has its tiles rendering, so the side is
 * short of a host AWS has not supplied (a launch refused for capacity, a reclaimed host's
 * replacement). Waking, or with a host of the wake still booting, such a place is still to come.
 */
export function awaitsAwsGpu(st: FleetState): boolean {
  const p = st.fleet.power;
  if (p.state !== "awake" || (p.last_wake === null && p.wakes.length === 0)) return false;
  return p.hosts.every((h) => h.phases.some((x) => x.phase === "tiles_rendering"));
}

/** What a tile that is not up is waiting for, in a phrase that follows "waiting for". */
function waitingFor(t: Tile): string {
  if (t.half === "lambda") return t.phase === "waiting_capacity" ? "Lambda to start a GPU instance" : "its new Lambda environment";
  if (t.phase === "waiting_capacity") return t.half === "ec2" ? "EC2 capacity" : "a free GPU";
  return t.half === "ec2" ? "the instance to launch" : "the VM to restore";
}

/**
 * The hover card's three lines. A line with nothing to report says why: a tile that is up
 * says the coordinator has not named it, one that is not up says what it waits for. The
 * host line is the tile's public place, never the agent's own host name.
 */
export function hoverLabel(t: Tile, name: string, rms: number | null, aws = false): HoverLabel {
  const up = t.phase === "running";
  const wait = `waiting for ${waitingFor(t)}`;
  // An fcvm place with no GPU behind it: the side keeps it for a GPU that has not joined
  // (a host still connecting, a GPU warming after an operator released it), or, once the
  // wake is done (`aws`, awaitsAwsGpu), for a host AWS has not supplied.
  if (t.half === "fcvm" && t.slot === null && !up) {
    return { id: name, kind: KIND_TAG[t.half], gpu: "no GPU in this place", host: aws ? "waiting for AWS to supply a GPU host" : "waiting for a GPU to join", last: "no VM has run here" };
  }
  return {
    id: name,
    kind: KIND_TAG[t.half],
    gpu: t.gpu?.name ?? (up ? "GPU model not reported" : wait),
    host: t.place ?? (up ? "location not reported" : wait),
    last: rms !== null ? `last restart ${fmt.seconds(rms)}` : up ? "launch time not recorded" : "no launch recorded",
  };
}

/**
 * A tile's frame ages on the coordinator's clock, ms: when its frames arrived, came out of
 * the decoder and were first drawn in step (p50 of the drawer's recent frames), and the
 * age shown on its card: the drawn age, or before any draw, the newest frame's age when
 * the drawer reported (not now: the report can be up to 500 ms old).
 */
export function frameAges(
  fs: TileFrameStats,
  s: ClientState,
  epochUnixMs: number,
): { shown: number; arrive: number | null; decoded: number | null; drawn: number | null } {
  const off = s.clock.offsetMs ?? 0;
  const lag = fs.lag;
  const at = (x: number | null | undefined) => (x === null || x === undefined ? null : sceneAgeMs(x, off, epochUnixMs));
  const drawn = at(lag?.drawn);
  const newest = fs.newestT === null || s.frames === null ? null : serverNow(s.clock, s.frames.at) - sceneUnixMs(epochUnixMs, fs.newestT);
  return { shown: drawn ?? newest ?? 0, arrive: at(lag?.arrive), decoded: at(lag?.decoded), drawn };
}

function tileView(
  t: Tile,
  s: ClientState,
  st: FleetState,
  box: Box | null,
  srvNow: number,
  pendingIntents: readonly IntentMsg[],
): TileView {
  const requested = pendingRelaunch(pendingIntents, t) && isLive(t);
  const phase = requested ? "requested" : t.phase;
  const fs = s.frames?.tiles[sourceIdFor(t, s.ui.shownMode, st.aggregates)];
  const waitingForFrames = isLive(t) && !requested && (!fs || fs.newestT === null);
  const dark = !isLive(t) || requested;
  const accent = COLORS[t.half].accent;
  const rms = relaunchMs(t);
  const base = glyphFor(t, phase);
  const aws = base.kind === "empty" && awaitsAwsGpu(st);
  // Drawn as EC2's capacity wait is: hatched, with the dashed mark.
  const glyph: Glyph = aws ? { ...base, kind: "capacity" } : base;
  const name = tileName(t);

  let phaseLine = phaseText(phase, t.half);
  let detail = "";
  if (glyph.kind === "empty") phaseLine = "no GPU here yet";
  if (aws) phaseLine = NO_AWS_GPU;
  if (glyph.kind === "borrowed") {
    phaseLine = "a visitor's private GPU";
    const left = t.borrowed ? Math.max(0, t.borrowed.until - srvNow) : 0;
    detail = st.relaunch_all !== null && st.relaunch_all.fcvm_done_at === null && t.half === "fcvm" ? `sitting out this race · back in ${fmt.countdown(left)}` : `back in ${fmt.countdown(left)}`;
  }
  if (glyph.kind === "failed") {
    phaseLine = `failed: ${t.failure?.message || t.error || "no reason given"}`;
    const retry = t.failure?.retry_at ?? null;
    detail = retry === null ? "" : retry > srvNow ? `retrying in ${fmt.countdown(retry - srvNow)}` : "retrying now";
  }

  const hover = hoverLabel(t, name, rms, aws);

  const stats: string[] = [];
  if (fs && fs.newestT !== null) {
    stats.push(`${Math.round(fs.fps)} fps · ${fs.height}p`);
    const ages = frameAges(fs, s, st.scene.epoch_unix_ms);
    stats.push(`frame age ${fmt.millis(Math.max(0, ages.shown))}`);
    if (ages.arrive !== null && ages.decoded !== null && ages.drawn !== null) {
      stats.push(`arrives ${fmt.millis(Math.max(0, ages.arrive))} · decoded ${fmt.millis(Math.max(0, ages.decoded))} · drawn ${fmt.millis(Math.max(0, ages.drawn))}`);
    }
  } else {
    stats.push(dark ? phaseLine : waitingForFrames ? "connecting" : "no frames");
  }
  if (t.gpu) {
    const parts = [
      t.gpu.temp_c === null ? null : `${Math.round(t.gpu.temp_c)} °C`,
      t.gpu.power_w === null ? null : `${Math.round(t.gpu.power_w)} W`,
      t.gpu.util_pct === null ? null : `${Math.round(t.gpu.util_pct)}%`,
    ].filter((x): x is string => x !== null);
    if (parts.length > 0) stats.push(parts.join(" · "));
  }
  stats.push(name);

  // In a running race: a dark tile counts, a relit one shows when it came back.
  const ra = runningRace(st);
  const ff = t.last_relaunch?.first_frame_at ?? null;
  const clock = ra !== null && dark && glyph.kind === "progress" ? fmt.raceClock(Math.max(0, srvNow - ra.started_at)) : "";
  const chip = ra !== null && !dark && ff !== null && ff >= ra.started_at ? { text: fmt.seconds(ff - ra.started_at), fresh: srvNow - ff < CHIP_FRESH_MS } : null;

  const ariaLabel = `${name}, ${KIND_NAME[t.half]}, ${dark ? [phaseLine, detail].filter(Boolean).join(", ") : "streaming"}${
    rms === null ? "" : `, last restart ${fmt.seconds(rms)}`
  }. Open it.`;

  return {
    id: t.id,
    name,
    half: t.half,
    box,
    accent,
    dark,
    content: dark ? box : null,
    hatch: dark && glyph.kind === "capacity",
    glyph,
    phase: phaseLine,
    detail,
    darkOutline: glyph.kind === "failed" ? "#B04A3E" : COLORS[t.half].darkOutline,
    slowFade: glyph.kind === "borrowed",
    behind: fs?.behind ?? false,
    ariaLabel,
    hover,
    stats,
    clock,
    chip,
  };
}

// ---- counters and isolation ------------------------------------------------------

export interface CounterView {
  label: string;
  value: string;
  /** The raw total, so the page can mark a change. */
  total: number;
  lastHour: string;
  /** "GPU memory scrubs: 1,284", or "" until the scrub has shipped. */
  scrubs: string;
  /** The last wake from zero, as measured: "Last wake: 16 GPUs from zero in 2:07", or "". */
  wake: string;
}

function wakeStat(st: FleetState): string {
  const w = st.fleet.power.last_wake;
  if (w === null) return "";
  return `Last wake: ${fmt.count(w.gpus, "GPU", "GPUs")} from zero in ${fmt.minSec(w.awake_at - w.started_at)} (${fmt.utcDate(w.started_at)})`;
}

function counterView(st: FleetState): CounterView | null {
  const c = st.counters;
  if (c === null) return null;
  return {
    wake: wakeStat(st),
    label: "GPU VMs restored",
    value: fmt.thousands(c.restores),
    total: c.restores,
    lastHour: `${fmt.thousands(c.restores_last_hour)} in the last hour`,
    scrubs: scrubShipped(st) ? `GPU memory scrubs: ${fmt.thousands(c.scrubs)}` : "",
  };
}

/** The page speaks of the GPU memory scrub only once an agent has reported one. */
function scrubShipped(st: FleetState | null): boolean {
  return (st?.counters?.scrubs ?? 0) > 0;
}

export const REPOSITORY_URL = "https://github.com/ejc3/fcvm";

export interface IsolationView {
  title: string;
  sentences: string[];
  link: { label: string; href: string };
}

/**
 * How a square is isolated, in plain words. Each sentence is what
 * docs/fleet/ARCHITECTURE.md describes: one Firecracker microVM per slot with
 * its own guest kernel, hosts with the IOMMU on and every GPU bound to
 * vfio-pci, a fresh VM restored from the gold snapshot with the slot's GPU
 * (`fcvm snapshot run --snapshot <gold> --gpu <sbdf>`, the GPU attached during
 * the restore). The scrub sentence appears only once the coordinator has counted
 * a scrub an agent reported (`counters.scrubs`).
 */
export function isolationView(st: FleetState | null): IsolationView {
  const sentences = [
    "Each square is its own virtual machine with its own Linux kernel.",
    "Its GPU is handed to that virtual machine alone by the hardware's IOMMU (VFIO passthrough), not shared through a proxy in the host kernel.",
    "A restart throws the old virtual machine away, restores a fresh one from a snapshot, and attaches the GPU as it restores.",
  ];
  if (scrubShipped(st)) sentences.push("GPU memory is cleared before a GPU moves to the next virtual machine.");
  return {
    title: "How it's isolated",
    sentences,
    link: { label: "The fcvm repository", href: REPOSITORY_URL },
  };
}

// ---- asleep and waking -------------------------------------------------------------

const WAKE_LABEL: Record<string, string> = {
  instance_pending: "instances requested",
  booted: "hosts booted",
  store_ready: "snapshot store ready",
  agent_connected: "agents connected",
  tiles_rendering: "tiles rendering",
};

export interface WakeStep {
  phase: string;
  label: string;
  state: "done" | "partial" | "waiting";
  /** When every host had reached it, since the wake began ("0:41.2"), or "1 of 2 hosts". */
  value: string;
}

export interface SleepView {
  state: "asleep" | "waking";
  title: string;
  line: string;
  /** Since the wake began, counting; "" while asleep. */
  clock: string;
  steps: WakeStep[];
  /** Asleep: the button that sends `wake`, an arrival that wakes the fleet. */
  wake: { label: string; disabled: boolean } | null;
}

/** The median of the coordinator's measured wakes (`wakes`, else `last_wake`), in ms, or null. */
export function wakeMedianMs(p: FleetState["fleet"]["power"]): number | null {
  const ms = (p.wakes.length > 0 ? p.wakes : p.last_wake ? [p.last_wake] : []).map((w) => w.awake_at - w.started_at).sort((a, b) => a - b);
  if (ms.length === 0) return null;
  const m = Math.floor(ms.length / 2);
  return ms.length % 2 === 1 ? ms[m]! : (ms[m - 1]! + ms[m]!) / 2;
}

/**
 * Asleep or waking, for the wall and phones mode alike. Asleep for the day's spend ceiling
 * (`power.reason` `budget`), it says so and offers no Wake button. A page that is connected and visible
 * while the fleet sleeps sees it because nobody new arrived for an hour (a visible page wakes
 * a fleet that slept for want of viewers), so the card offers the Wake button.
 * `waking`: a `wake` this page sent has no receipt yet.
 */
/**
 * What a mode's page says when the coordinator lists none of its machines. The coordinator
 * learns a fleet's phones, sandboxes and servers from the GPU hosts that run them, so while no
 * host is connected (asleep, waking, or a host still booting or refused) none are listed and
 * that says nothing about the fleet. Only a fleet with a host up and still none listed runs none.
 */
export function noneListedText(st: FleetState, runsNone: string, what: string): string {
  const power = st.fleet.power.state;
  if (power === "asleep") return `The ${what} start when the fleet wakes.`;
  if (power === "waking") return `The fleet is waking. The ${what} start when a GPU host is up.`;
  if (st.fleet.hosts.length === 0) return `No GPU host is up yet. The ${what} start when one is.`;
  return runsNone;
}

export function sleepView(st: FleetState, srvNow: number, online: boolean, waking: boolean): SleepView | null {
  const p = st.fleet.power;
  if (p.state === "awake") return null;
  const gpus = p.last_wake?.gpus ?? p.wakes.at(-1)?.gpus ?? 0;
  // The day's GPU budget is spent: nothing a viewer does wakes it before 00:00 UTC.
  if (p.state === "asleep" && p.reason === "budget") {
    return { state: "asleep", title: "Resting until 00:00 UTC", line: "Today's GPU budget is spent.", clock: "", steps: [], wake: null };
  }
  if (p.state === "asleep") {
    const median = wakeMedianMs(p);
    return {
      state: "asleep",
      title: "Asleep.",
      line:
        median === null || gpus === 0
          ? "The GPUs start when you press Wake."
          : `${fmt.count(gpus, "GPU", "GPUs")} wake in about ${fmt.minSec(median)} once you press Wake.`,
      clock: "",
      steps: [],
      wake: { label: "Wake", disabled: !online || waking },
    };
  }
  const start = p.woke_at ?? srvNow;
  return {
    state: "waking",
    title: gpus > 0 ? `WAKING ${fmt.count(gpus, "GPU", "GPUs")}` : "WAKING THE GPUs",
    line: "The fleet scaled to zero while nobody was watching. Each step is reported by the hosts as it completes.",
    clock: fmt.raceClock(srvNow - start),
    steps: wakeSteps(p, start),
    wake: null,
  };
}

/** Each phase of the wake that began at `start`, as far as its hosts have reached it. */
function wakeSteps(p: FleetState["fleet"]["power"], start: number): WakeStep[] {
  const hosts = p.hosts.length;
  return WAKE_PHASES.map((phase) => {
    const reached = p.hosts.map((h) => h.phases.find((x) => x.phase === phase)?.at ?? null);
    const done = reached.filter((x): x is number => x !== null);
    const all = hosts > 0 && done.length === hosts;
    return {
      phase,
      label: WAKE_LABEL[phase] ?? phase.replace(/_/g, " "),
      state: all ? "done" : done.length > 0 ? "partial" : "waiting",
      value: all ? fmt.raceClock(Math.max(...done) - start) : done.length > 0 ? `${done.length} of ${fmt.count(hosts, "host", "hosts")}` : "",
    };
  });
}

/**
 * How long after a wake the Starts page goes on counting for a board that no host serves yet.
 * A host makes the board's first VM once its agent runs, so the board comes after the wall.
 * Past this, and with no Starts machine on its way, nothing says one will come.
 */
export const STARTS_BOARD_WAIT_MS = 240_000;

/**
 * `sleepView` for the Starts page, whose wait ends with a board to show and not with the wall:
 * one more step, and the same card and clock until a host serves the board. `blocked`: this page
 * may not stream (the check, or no place), and once the fleet is awake its overlay says that.
 */
export function startsSleepView(st: FleetState, srvNow: number, online: boolean, waking: boolean, blocked: boolean): SleepView | null {
  const base = sleepView(st, srvNow, online, waking);
  if (base?.state === "asleep" || st.starts !== null) return base;
  const boot = st.fleet.starts_boot;
  const board: WakeStep = { phase: "starts_board", label: "board serving", state: "waiting", value: boot === null ? "" : (STARTS_BOOT_STEPS[boot.step] ?? "") };
  if (base !== null) return { ...base, steps: [...base.steps, board] };
  if (blocked) return null;
  const p = st.fleet.power;
  const awake = Math.max(p.woke_at ?? 0, p.last_wake?.awake_at ?? 0);
  // A Starts machine that began to start in the wake's time is still that wake's, however long it takes.
  const woke = p.woke_at !== null && Math.min(srvNow, boot?.since ?? srvNow) - awake < STARTS_BOARD_WAIT_MS ? p.woke_at : null;
  const since = woke ?? boot?.since ?? null;
  if (since === null) return null;
  return {
    state: "waking",
    title: "STARTING THE BOARD",
    line: "The board starts here by itself as soon as a host serves it.",
    clock: fmt.raceClock(srvNow - since),
    steps: woke === null ? [board] : [...wakeSteps(p, woke), board],
    wake: null,
  };
}

// ---- the Play drawer -----------------------------------------------------------

export const WORD_MAX = 28;

/** How a viewer's message is drawn in the sky. The wire values are the coordinator's `text_style`. */
export type TextStyle = "lockup" | "skywriting" | "landmark";

export const TEXT_STYLES: readonly { value: TextStyle; label: string; thumb: string; alt: string }[] = [
  { value: "lockup", label: "Lockup", thumb: "/text-styles/lockup.jpg", alt: "The message set as type above the clock, upper left" },
  { value: "skywriting", label: "Skywriting", thumb: "/text-styles/skywriting.jpg", alt: "The message written in smoke in the sky" },
  { value: "landmark", label: "Landmark", thumb: "/text-styles/landmark.jpg", alt: "The message in big letters standing on a ridge" },
];

/** The arguments of a word intent: the text and the style its sender picked. */
export function wordArgs(text: string, style: TextStyle): { text: string; text_style: TextStyle } {
  return { text, text_style: style };
}

export interface PlayView {
  title: string;
  close: string;
  nudge: {
    title: string;
    note: string;
    options: { id: string; label: string; votes: string; holding: boolean; chosen: boolean }[];
    disabled: boolean;
  } | null;
  word: {
    label: string;
    placeholder: string;
    submit: string;
    maxLength: number;
    status: string;
    statusKind: "idle" | "pending" | "applied" | "refused";
    /** The three ways to draw it, one picked (Lockup unless the viewer chose another). */
    style: { legend: string; options: { value: TextStyle; label: string; thumb: string; alt: string; selected: boolean }[] };
  };
  light: { label: string; on: boolean };
  streams: { label: string; on: boolean; note: string; disabled: boolean };
  /** The broadcast switch: null when the fleet runs no broadcast. Forced on and disabled for a late viewer. */
  broadcast: BroadcastToggle | null;
  /** `family`: the stats drawer's line on the address family every tile streams over. */
  stats: { label: string; on: boolean; family: string };
  verify: VerifyView;
  disabled: boolean;
}

/** The Turnstile check (PROTOCOL.md, "verify"). */
export interface VerifyView {
  /** The connection has not passed it. */
  needed: boolean;
  /**
   * Shown now, without waiting for an action: the coordinator seats this connection, and lets
   * it wake the fleet, only once it has passed.
   */
  prompt: boolean;
  /**
   * The widget may show. False while the day's GPU budget holds the fleet asleep
   * (`power.reason` `budget`): nothing a viewer does wakes it then, so there is nothing to check for.
   */
  widget: boolean;
  title: string;
  text: string;
  /** After a failed check (refused, or siteverify unreachable): `COULD_NOT_VERIFY`, else "". */
  error: string;
  /** The button that starts the widget again after a failed check; null without one. */
  retry: string | null;
}

/** What a failed check says, whether Cloudflare refused it or could not be reached. */
export const COULD_NOT_VERIFY = "Couldn't verify — retry";

function playView(s: ClientState, st: FleetState, srvNow: number, pend: IntentMsg[], plan: DrawPlan, input: WallInput, online: boolean): PlayView {
  const pendingWord = pend.find((i) => i.name === "word");
  const lastWordNotice = [...s.notices].reverse().find((n) => n.intent === "word");
  let wordStatus = "";
  let statusKind: PlayView["word"]["statusKind"] = "idle";
  if (pendingWord) {
    wordStatus = `Checking “${String(pendingWord.args["text"] ?? "")}”`;
    statusKind = "pending";
  } else if (lastWordNotice) {
    const text = String(lastWordNotice.args["text"] ?? "");
    if (lastWordNotice.kind === "applied") {
      wordStatus = `“${text}” is in the world`;
      statusKind = "applied";
    } else {
      wordStatus = `“${text}” was not added${lastWordNotice.reason ? `: ${lastWordNotice.reason}` : ""}`;
      statusKind = "refused";
    }
  }

  let nudge: PlayView["nudge"] = null;
  const nd = st.nudges;
  if (nd) {
    // This viewer's pick in the open vote (a pick before it opened was counted in an earlier one).
    const mine = lastMine(st, s.you, "nudge", nd.opened_at);
    const pendingNudge = [...pend].reverse().find((i) => i.name === "nudge");
    const chosen = pendingNudge ? String(pendingNudge.args["target"] ?? "") : mine ? String(mine.args?.["target"] ?? "") : null;
    const holding = nd.holding_label ?? nd.targets.find((x) => x.id === nd.holding)?.label ?? null;
    const next = nd.next_hold_at === null ? "" : `next stop in ${fmt.countdown(nd.next_hold_at - srvNow)}`;
    nudge = {
      title: nd.next !== null && nd.next_label !== null ? `Where the camera stops after ${nd.next_label}` : "Where the camera stops next",
      note: [holding !== null ? `holding on ${holding}` : "flying", next].filter(Boolean).join(" · "),
      options: nd.targets.map((x) => ({
        id: x.id,
        label: x.label,
        votes: fmt.count(x.votes, "vote", "votes"),
        holding: x.id === nd.holding,
        chosen: chosen === x.id,
      })),
      disabled: !online,
    };
  }

  const hasAgg = aggregatedAvailable(st.aggregates, s.net.family);
  const sug = suggestMode({
    aggregators: st.aggregates.length,
    downlinkMbps: input.downlinkMbps ?? null,
    directBps: plan.estimatedBps,
    lateShare: input.lateShare ?? null,
  });
  const direct = !hasAgg || s.ui.mode === "direct";
  let streamsNote = direct
    ? `${fmt.count(plan.direct.length, "stream", "streams")} straight from the VMs, about ${fmt.mbps(plan.estimatedBps)}`
    : `${fmt.count(plan.aggregated.length, "stream", "streams")}, one per host, each joining its VMs' frames`;
  if (direct && hasAgg && sug.mode === "aggregated") streamsNote += `. ${sug.reason}`;
  // Switching while the worker draws another mode than the plan's. The saved choice is not the
  // plan: "aggregated" on a fleet with no aggregates, or under the broadcast, plans direct.
  if (plan.mode !== s.ui.shownMode) streamsNote = `switching. ${streamsNote}`;

  return {
    title: "Direct the scene",
    close: "Close",
    nudge,
    word: {
      label: "Write a word into the world",
      placeholder: "a word",
      submit: "Write",
      maxLength: WORD_MAX,
      status: wordStatus,
      statusKind,
      style: { legend: "How it is drawn", options: TEXT_STYLES.map((o) => ({ ...o, selected: o.value === s.ui.textStyle })) },
    },
    light: { label: s.ui.lightMode ? "Click the picture to drop it" : "Drop a light", on: s.ui.lightMode },
    streams: { label: "See every VM's own stream", on: direct, note: streamsNote, disabled: !hasAgg || watchesBroadcast(s) },
    broadcast: broadcastToggle(s),
    stats: { label: "Show stream stats", on: s.ui.stats, family: familyLine(s.net) },
    verify: verifyView(s),
    disabled: !online,
  };
}

/**
 * The one check before a seat, a wake or a first action: whether it is needed, whether it shows
 * now, and what it says.
 */
export function verifyView(s: ClientState): VerifyView {
  const ts = s.turnstile;
  const needed = ts.sitekey !== null && !ts.verified;
  // The coordinator holds this connection's seat, and its arrival, until it passes.
  const seat = needed && s.admission?.verify === true;
  const asleep = s.accepted !== null && s.accepted.fleet.power.state === "asleep";
  const budget = asleep && s.accepted!.fleet.power.reason === "budget";
  const text = ts.verifying
    ? "Checking"
    : seat
      ? asleep
        ? "One check, then the GPUs wake."
        : "One check, then every VM's own stream and a say in the scene."
      : "One check before your first action, so the fleet stays for people.";
  return {
    needed,
    prompt: needed && !budget && (seat || ts.queued.length > 0),
    widget: needed && !budget,
    title: "One check first",
    text,
    error: ts.error === null ? "" : COULD_NOT_VERIFY,
    retry: ts.error === null ? null : "Retry",
  };
}

/** This viewer's latest committed action of a kind at or after a time. */
function lastMine(st: FleetState, you: string | null, name: string, since: number | null): Action | null {
  let best: Action | null = null;
  for (const a of st.actions) {
    if (a.name !== name || a.outcome === "refused" || !sameViewer(a.viewer, you)) continue;
    if (since !== null && a.at < since) continue;
    if (best === null || a.at >= best.at) best = a;
  }
  return best;
}

// ---- activity feed -------------------------------------------------------------

function actionText(a: Action, st: FleetState, you: string | null): string | null {
  if (a.outcome === "refused") return null;
  const who = viewerName(a.viewer, you);
  const args = a.args ?? {};
  switch (a.name) {
    case "restart_now":
      return `${who} restarted every GPU`;
    case "relaunch": {
      const t = st.tiles.find((x) => x.id === args["tile"] || x.slot === args["tile"]);
      return `${who} restarted ${t ? tileName(t) : "a VM"}`;
    }
    case "word":
      return typeof args["text"] === "string" ? `${who} wrote “${args["text"]}”` : `${who} wrote a word`;
    case "light":
      return `${who} dropped a light`;
    case "nudge": {
      const target = st.nudges?.targets.find((x) => x.id === args["target"]);
      return `${who} chose ${target ? target.label : "a stop"} for the camera`;
    }
    case "claim_gpu":
      return `${who} got ${who === "you" ? "your" : "their"} own GPU`;
    case "wake":
      return `${who} woke the GPUs`;
    default:
      return null;
  }
}

export interface FeedItem {
  key: string;
  text: string;
  when: string;
}

/** How long the newest action stays on screen as a toast. */
export const TOAST_MS = 4000;

/** The newest action, for TOAST_MS after it happened, or null. */
function toastView(st: FleetState, srvNow: number, you: string | null): FeedItem | null {
  const newest = feedView(st, srvNow, you, 1)[0];
  if (!newest) return null;
  const age = srvNow - newest.at;
  return age >= -1000 && age < TOAST_MS ? { key: newest.key, text: newest.text, when: newest.when } : null;
}

function feedView(st: FleetState, srvNow: number, you: string | null, n: number): (FeedItem & { at: number })[] {
  const items: { at: number; key: string; text: string }[] = [];
  for (const a of st.actions) {
    const text = actionText(a, st, you);
    if (text !== null) items.push({ at: a.at, key: a.id ?? `${a.at}-${items.length}`, text });
  }
  // The owner's cadence is not an intent, so it is not in `actions`: the race says who started it.
  const ra = st.relaunch_all;
  if (ra !== null && ra.by === "schedule") items.push({ at: ra.started_at, key: `race-${ra.started_at}`, text: "the scheduled restart of every GPU began" });
  return items
    .sort((a, b) => b.at - a.at)
    .slice(0, n)
    .map((x) => ({ key: x.key, text: x.text, at: x.at, when: fmt.ago(srvNow - x.at) }));
}

// ---- one VM opened -------------------------------------------------------------

export interface TimelineStep {
  label: string;
  value: string;
  /** Start and length as fractions of the whole restart. */
  start: number;
  fraction: number;
  shade: number;
  hatch: boolean;
}

export interface Reading {
  label: string;
  value: string;
  /** SVG polyline points in a 100 x 24 box, oldest left. */
  points: string;
}

export interface FocusView {
  id: string;
  accent: string;
  title: string;
  kind: string;
  state: string;
  back: string;
  streamTag: string;
  rows: { term: string; value: string }[];
  restart: { label: string; disabled: boolean };
  timelineTitle: string;
  timelineTotal: string;
  timelineNote: string;
  timeline: TimelineStep[];
  /** While it restarts: where it is now. */
  now: string;
  readingsTitle: string;
  readings: Reading[];
  /** Where the VM is drawn at this step of the zoom, and the height its stream is asked for. */
  placed: { box: Box; streamHeight: number } | null;
  /** Where it ends once zoomed (a phone's bottom sheet starts under it). */
  target: Box | null;
  /** Broadcast mode, for a viewer without direct streams: the one line saying the picture is the broadcast's. */
  broadcastNote: string | null;
}

/** The renderer's own resolution for one tile: what the viewer's own GPU asks for. */
export const NATIVE_TILE_HEIGHT = 720;

/** How dark the picture around an opened VM is: next to it, and at the far corners. */
export const ZOOM_DIM_NEAR = 0.55;
export const ZOOM_DIM_FAR = 0.82;
/** The side sheet's width on a wide screen, CSS pixels. */
export const ZOOM_SHEET_W = 380;

/**
 * Room an opened VM leaves around it. On a phone it is full width, at the top under a bar, with at
 * least 240 px below it for the bottom sheet; elsewhere a margin all round wide enough to show the tiles next to it,
 * with the bar over the top, and clear of a side sheet `sheet` wide when that costs no size.
 */
export function zoomInsetsFor(phone: boolean, sheet: number): ZoomInsets {
  return phone ? { top: 56, right: 0, bottom: 240, left: 0, sheet: 0, align: "top" } : { top: 72, right: 56, bottom: 48, left: 56, sheet };
}

function sparkline(samples: readonly GpuSample[], key: "temp_c" | "power_w" | "util_pct"): string {
  const vals = samples.map((x) => x[key]).filter((v): v is number => v !== null);
  if (vals.length < 2) return "";
  const lo = Math.min(...vals);
  const hi = Math.max(...vals);
  const span = hi - lo || 1;
  return vals.map((v, i) => `${((i / (vals.length - 1)) * 100).toFixed(1)},${(22 - ((v - lo) / span) * 20).toFixed(1)}`).join(" ");
}

export function timelineOf(phases: Record<string, number>): { steps: TimelineStep[]; total: number } {
  const parts = relaunchParts(phases);
  const total = parts.reduce((a, [, , ms]) => a + ms, 0);
  let at = 0;
  const steps = parts.map(([k, label, ms], i) => {
    const step = {
      label,
      value: ms < 10_000 ? `${(ms / 1000).toFixed(2)} s` : fmt.seconds(ms),
      start: total > 0 ? at / total : 0,
      fraction: total > 0 ? ms / total : 0,
      shade: i,
      hatch: k === "capacity_wait_ms",
    };
    at += ms;
    return step;
  });
  return { steps, total };
}

function focusView(
  s: ClientState,
  tv: TileView,
  t: Tile,
  input: WallInput,
  srvNow: number,
  online: boolean,
  placed: { box: Box; streamHeight: number } | null,
  target: Box | null,
  broadcast: "seated" | "late" | null,
): FocusView {
  const fs = s.frames?.tiles[`d:${t.id}`];
  const lr = t.last_relaunch;
  const { steps, total } = lr ? timelineOf(lr.phases) : { steps: [], total: 0 };
  const rms = relaunchMs(t);
  const history = s.gpuHistory[t.id] ?? [];
  const g = t.gpu;
  const readings: Reading[] = g
    ? [
        { label: "Temperature", value: g.temp_c === null ? "--" : `${Math.round(g.temp_c)} °C`, points: sparkline(history, "temp_c") },
        { label: "Power", value: g.power_w === null ? "--" : `${Math.round(g.power_w)} W`, points: sparkline(history, "power_w") },
        { label: "GPU busy", value: g.util_pct === null ? "--" : `${Math.round(g.util_pct)}%`, points: sparkline(history, "util_pct") },
      ]
    : [];
  // In broadcast mode the broadcast is zoomed until the VM's own stream has a frame; a late viewer
  // has no direct streams, so it keeps the broadcast's picture.
  let streamTag = broadcast === "late" ? "the broadcast" : broadcast === "seated" ? "the broadcast, until its own stream arrives" : "no frames yet";
  if (broadcast !== "late" && fs && fs.newestT !== null && placed) {
    const scale = (placed.box.h * input.dpr) / fs.height;
    streamTag = `${fs.height}p · ${Math.round(fs.fps)} fps · ${Math.abs(scale - 1) < 0.005 ? "native size" : `shown at ${Math.round(scale * 100)}%`}`;
  }
  const restarting = tv.dark && lr !== null && lr.first_frame_at === null;
  const up = lr?.first_frame_at ?? null;
  return {
    id: t.id,
    accent: tv.accent,
    title: tv.name,
    kind: `${KIND_TAG[t.half]}: ${CAPTIONS[t.half]}`,
    state: tv.dark ? [tv.phase, tv.detail].filter(Boolean).join(", ") : "streaming",
    back: "Back to the wall",
    streamTag,
    rows: [
      { term: "GPU", value: g?.name ?? "none yet" },
      { term: "Host", value: t.place ?? "none yet" },
      { term: "VM", value: t.vm ?? "none yet" },
      { term: "Started", value: t.generation === null ? "--" : fmt.count(t.generation, "time", "times") },
      { term: "Up for", value: up === null || tv.dark ? "--" : fmt.span(srvNow - up) },
      ...(t.error ? [{ term: "Error", value: t.error }] : []),
    ],
    restart: { label: "Restart this VM", disabled: !online || t.gpu === null || tv.dark },
    timelineTitle: restarting ? "This restart" : "Last restart",
    timelineTotal: rms === null ? (restarting && lr ? fmt.raceClock(srvNow - lr.clicked_at) : "--") : fmt.seconds(rms),
    timelineNote: "From the click to its first frame, measured by the coordinator.",
    timeline: steps.map((x) => ({ ...x, fraction: total > 0 ? x.fraction : 0 })),
    now: restarting ? `now: ${tv.phase}` : "",
    readingsTitle: "GPU, live",
    readings,
    placed,
    target,
    broadcastNote: broadcast === "late" ? "Direct streams are full, so this is the broadcast, scaled up." : null,
  };
}

// ---- your own GPU --------------------------------------------------------------

/** A camera button on the viewer's own GPU: a turn (fractions of the image) or a move along the view. */
export interface CameraMove {
  label: string;
  symbol: string;
  dx: number;
  dy: number;
  dive: number;
}

/** One press turns the camera this far, as a fraction of the image. */
export const CAMERA_KEY_STEP = 0.08;

export const CAMERA_MOVES: readonly CameraMove[] = [
  { label: "Turn left", symbol: "←", dx: -CAMERA_KEY_STEP, dy: 0, dive: 0 },
  { label: "Turn right", symbol: "→", dx: CAMERA_KEY_STEP, dy: 0, dive: 0 },
  { label: "Tilt up", symbol: "↑", dx: 0, dy: -CAMERA_KEY_STEP, dive: 0 },
  { label: "Tilt down", symbol: "↓", dx: 0, dy: CAMERA_KEY_STEP, dive: 0 },
  { label: "Move closer", symbol: "+", dx: 0, dy: 0, dive: 1 },
  { label: "Move back", symbol: "−", dx: 0, dy: 0, dive: -1 },
];

/** Keys that move the camera on the viewer's own GPU, by CAMERA_MOVES index. */
export const CAMERA_KEYS: Record<string, number> = { ArrowLeft: 0, ArrowRight: 1, ArrowUp: 2, ArrowDown: 3, "+": 4, "=": 4, "-": 5 };

export interface OwnView {
  title: string;
  cameraLabel: string;
  moves: readonly CameraMove[];
  status: string;
  timerLabel: string;
  timer: string;
  timerRunning: boolean;
  countdownLabel: string;
  countdown: string;
  ended: boolean;
  back: string;
  help: string;
  latency: string;
  gpu: string;
  steps: TimelineStep[];
  placed: { box: Box; streamHeight: number } | null;
  /** The autopilot control, or null before a claim arrives and after it ends. */
  autopilot: OwnAutopilot | null;
}

/** The pause and play control of the viewer's own camera. */
export interface OwnAutopilot {
  on: boolean;
  /** The button's text and accessible name: what pressing it does. */
  button: string;
  /** The state shown next to it. */
  state: string;
  /** The key that toggles it. */
  key: string;
}

/** Toggles the autopilot on the viewer's own GPU. */
export const AUTOPILOT_KEY = " ";

function ownAutopilotView(on: boolean | null): OwnAutopilot | null {
  if (on === null) return null;
  return on
    ? { on, button: "Pause", state: "Autopilot", key: "Space" }
    : { on, button: "Play", state: "Paused", key: "Space" };
}

export interface OwnButton {
  label: string;
  note: string;
  disabled: boolean;
}

export const OWN_GPU_SECONDS = 60;

/** The button to borrow a GPU, or null: this fleet lends none, so there is nothing to offer. */
function ownButton(st: FleetState, srvNow: number, online: boolean, busy: boolean): OwnButton | null {
  const b = st.borrow;
  const label = "Get your own GPU";
  if (b === null || b.cap === 0) return null;
  if (st.fleet.power.state !== "awake") return { label, note: NOT_AWAKE_NOTE, disabled: true };
  if (b.lent >= b.cap) {
    const when = b.next_return_at === null ? "soon" : `in ${fmt.countdown(b.next_return_at - srvNow)}`;
    const out = b.cap === 1 ? "the one GPU we lend is out" : `all ${b.cap} GPUs we lend are out`;
    return { label, note: `${out}; try again ${when}`, disabled: true };
  }
  return { label, note: `borrow one of the wall's GPUs for a minute (${b.cap - b.lent} of ${b.cap} free)`, disabled: !online || busy };
}

function ownView(s: ClientState, st: FleetState, srvNow: number, input: WallInput): OwnView | null {
  const own = s.own;
  if (own.requestId === null && own.claim === null) return null;
  const c = own.claim;
  const clickedAt = c?.clicked_at ?? (own.requestedAt !== null ? serverNow(s.clock, own.requestedAt) : srvNow);
  const first = c?.first_frame_at ?? null;
  const ended = c?.phase === "ended";
  const placed = input.ownArea && c && !ended ? (() => {
    const box = fitContain(input.ownArea!, st.image_aspect);
    const b = { x: snap(box.x, input.dpr), y: snap(box.y, input.dpr), w: snap(box.x + box.w, input.dpr) - snap(box.x, input.dpr), h: snap(box.y + box.h, input.dpr) - snap(box.y, input.dpr) };
    return { box: b, streamHeight: Math.min(NATIVE_TILE_HEIGHT, streamHeightFor(b.h * input.dpr, st.image_aspect)) };
  })() : null;
  const left = c?.expires_at != null ? c.expires_at - srvNow : null;
  const autopilot = ownAutopilot(s);
  const status = ended
    ? c?.ended ?? "Your minute is up. The GPU went back to the pool."
    : first === null
      ? c ? "Restoring a VM for you" : "Asking for a GPU"
      : "Your GPU is streaming";
  return {
    title: "Your own GPU",
    cameraLabel: "Camera",
    moves: CAMERA_MOVES,
    status,
    timerLabel: "Click to first frame",
    timer: first === null ? fmt.raceClock(srvNow - clickedAt) : fmt.seconds(first - clickedAt),
    timerRunning: first === null && !ended,
    countdownLabel: ended ? "" : "Back to the pool in",
    countdown: ended ? "" : left === null ? fmt.countdown(OWN_GPU_SECONDS * 1000) : fmt.countdown(left),
    ended,
    back: "Back to the wall",
    help:
      autopilot === true
        ? "Flying on autopilot. Drag, scroll, an arrow key or plus or minus takes the camera; Space pauses."
        : "Drag to turn the camera, scroll to move closer. Arrow keys and plus or minus work too; Space flies again.",
    latency: s.lastInputLatencyMs === null ? "move the camera to measure input to pixels" : `input to pixels: ${fmt.millis(s.lastInputLatencyMs)}`,
    gpu: c?.gpu ?? "",
    steps: c ? timelineOf(c.phases).steps : [],
    placed,
    autopilot: ended ? null : ownAutopilotView(autopilot),
  };
}

// ---- what the frame drawer gets -------------------------------------------------

/** One frame stream the drawer may open: a tile's renderer, an aggregator, or the viewer's own GPU. */
export interface DrawSource {
  /** `d:<tile id>`, `a:<aggregate id>`, or `o:<claim id>`. */
  id: string;
  /** Frame socket URL with h (and q), or null: do not connect. */
  url: string | null;
  baseUrl: string | null;
  height: number;
  /** Where it is drawn, or null: keep streaming, do not draw. */
  box: Box | null;
  /** The direct token its socket sends first (net.ts `admitMessage`), or null: none. */
  admit: string | null;
}

/** What the drawer adds to the mosaic while a VM is opened. */
export interface ZoomDraw {
  /** The opened VM's box; it is not dimmed. */
  box: Box | null;
  /** Its own stream, drawn over the mosaic in that box (in Aggregated mode, over its aggregate). */
  source: DrawSource | null;
  /** Black over the rest of the image: `near` at the opened box's edge, rising to `far` at the stage's corners. */
  near: number;
  far: number;
  /**
   * Broadcast mode: the page shows the broadcast zoomed under the canvas, and the canvas only over
   * the opened VM's box once its own stream has a frame there, so that first frame is drawn at once,
   * with no fade.
   */
  overBroadcast: boolean;
}

/** A tile's own state, drawn the same way whatever stream its pixels came from. */
export interface DrawTile {
  id: string;
  half: Backing;
  box: Box | null;
  /** Drawn dark over any frame (a restart, no GPU, a failure). */
  dark: boolean;
  /** Outline of a dark tile. */
  outline: string;
  /** Its dark-out fades over at least BORROW_FADE_MS. */
  slowFade: boolean;
}

export interface DrawPlan {
  /** The mode this viewer wants; the drawer switches to it when it can do so without a gap. */
  mode: StreamMode;
  direct: DrawSource[];
  aggregated: DrawSource[];
  tiles: DrawTile[];
  /** The viewer's own GPU: that stream, drawn alone. */
  focus: DrawSource | null;
  /** A VM opened: the image is zoomed so it fills the stage, and the rest is dimmed around it. */
  zoom: ZoomDraw | null;
  image: Box | null;
  dpr: number;
  darkFill: string;
  /** What the direct streams cost at the renderer's bit rate, bits per second. */
  estimatedBps: number;
  /** What they would cost with every stream at its best, where the page fits them to the link in steps (the phones). */
  bestBps?: number;
  /** The tiles are separate pictures, each drawing its own newest frame (core/separate.ts). */
  separate?: boolean;
  /** One picture at a common t, a tile dimmed only when its stream has stopped (core/separate.ts). */
  dimByArrival?: boolean;
  /** Draw frames on an even schedule, a little later than they arrive (core/pace.ts). */
  paced?: boolean;
  /** The poster drawn where no stream has shown a frame yet. */
  poster: string | null;
  /** Hold the picture still. */
  paused: boolean;
  /** A tile going dark fades over this long (0: at once). */
  darkFadeMs: number;
  /** The tab has been hidden long enough: close every frame stream, keep the last picture. */
  suspended: boolean;
  /** The fleet is asleep or waking: the poster fills the image again, under tiles as they arrive. */
  posterFull: boolean;
  /** The poster is a file that does not change (the video's first frame), not the coordinator's latest picture. */
  posterFixed: boolean;
  /**
   * The layout generation this plan is, and the scene t from which its tiles are
   * drawn. A plan of a newer generation is drawn once every one of its regions has
   * a frame at or after `atT`; until then the drawer keeps drawing the previous one.
   */
  gen: number;
  atT: number;
}

/** The source a tile's pixels come from in a mode: its own stream, or the aggregate holding it. */
export function sourceIdFor(t: Tile, mode: StreamMode, aggregates: readonly { id: string; rect: Rect; tiles?: string[] }[]): string {
  if (mode === "direct") return `d:${t.id}`;
  const listed = aggregates.find((g) => g.tiles?.includes(t.id));
  if (listed) return `a:${listed.id}`;
  const cx = t.rect.x + t.rect.w / 2;
  const cy = t.rect.y + t.rect.h / 2;
  const a = aggregates.find((g) => cx >= g.rect.x && cx < g.rect.x + g.rect.w && cy >= g.rect.y && cy < g.rect.y + g.rect.h);
  return a ? `a:${a.id}` : `d:${t.id}`;
}

// ---- seams, labels, captions ------------------------------------------------------

export interface SeamView {
  /** Fade every boundary in (the pointer is over the image, or a press or key focus). */
  visible: boolean;
  segments: Segment[];
  /** One device pixel, in CSS pixels. */
  lineWidth: number;
  outline: { box: Box; color: string } | null;
  /** The label's top-left corner, placed off the boxes to avoid and inside the image's area. */
  label: (HoverLabel & { accent: string; x: number; y: number }) | null;
}

function overlaps(a: Box, b: Box): boolean {
  return a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
}

/**
 * The tallest full-width band of `box` that none of `cover` overlaps, or null when they
 * cover all of it: a dark tile under the bottom strip (or the top row of controls) puts
 * its glyph and phase there, never behind a control.
 */
export function clearBand(box: Box, cover: readonly Box[]): Box | null {
  let free: [number, number][] = [[box.y, box.y + box.h]];
  for (const c of cover) {
    if (!overlaps(c, box)) continue;
    free = free.flatMap(([a, b]): [number, number][] =>
      c.y >= b || c.y + c.h <= a ? [[a, b]] : ([[a, Math.max(a, c.y)], [Math.min(b, c.y + c.h), b]] as [number, number][]).filter(([x, y]) => y > x),
    );
  }
  const best = free.reduce<[number, number] | null>((m, iv) => (m === null || iv[1] - iv[0] > m[1] - m[0] ? iv : m), null);
  return best === null ? null : { x: box.x, y: best[0], w: box.w, h: best[1] - best[0] };
}

/**
 * Where the hover label goes: the first of above, below, beside and inside the
 * tile that stays inside the area and covers none of the boxes to avoid.
 * Failing all, the same places pushed past what they hit, then the one covering
 * the least.
 */
export function placeLabel(tile: Box, size: { w: number; h: number }, area: Box, avoid: readonly Box[]): { x: number; y: number } {
  const gap = 6;
  const { w, h } = size;
  const candidates: { x: number; y: number }[] = [
    { x: tile.x, y: tile.y - h - gap },
    { x: tile.x + tile.w - w, y: tile.y - h - gap },
    { x: tile.x, y: tile.y + tile.h + gap },
    { x: tile.x + tile.w - w, y: tile.y + tile.h + gap },
    { x: tile.x + tile.w + gap, y: tile.y },
    { x: tile.x - w - gap, y: tile.y },
    { x: tile.x + gap, y: tile.y + gap },
    { x: tile.x + tile.w - w - gap, y: tile.y + tile.h - h - gap },
  ];
  const inside = (c: { x: number; y: number }) => c.x >= area.x && c.y >= area.y && c.x + w <= area.x + area.w && c.y + h <= area.y + area.h;
  const cover = (c: { x: number; y: number }) => {
    const b = { x: c.x, y: c.y, w, h };
    let n = 0;
    for (const a of avoid) {
      if (!overlaps(a, b)) continue;
      n += (Math.min(a.x + a.w, b.x + b.w) - Math.max(a.x, b.x)) * (Math.min(a.y + a.h, b.y + b.h) - Math.max(a.y, b.y));
    }
    return n;
  };
  const clean = candidates.find((c) => inside(c) && cover(c) === 0);
  if (clean) return clean;
  const pushed: { x: number; y: number }[] = [];
  for (const c of candidates) {
    for (const a of avoid) {
      if (!overlaps(a, { x: c.x, y: c.y, w, h })) continue;
      pushed.push({ x: c.x, y: a.y + a.h + gap }, { x: a.x + a.w + gap, y: c.y }, { x: c.x, y: a.y - h - gap }, { x: a.x - w - gap, y: c.y });
    }
  }
  const moved = pushed.find((c) => inside(c) && cover(c) === 0);
  if (moved) return moved;
  const fits = candidates.filter(inside);
  const pool = fits.length > 0 ? fits : candidates;
  return pool.reduce((best, c) => (cover(c) < cover(best) ? c : best));
}

/** How long the returning label stays after the borrowed tile's first frame. */
export const RETURNING_HOLD_MS = 4000;

const RESTORING_PHASES = new Set(["borrowed", "relaunching", "stopping", "restoring", "starting", "pending"]);

/** Whether this viewer's borrowed tile is still coming back (not yet streaming for RETURNING_HOLD_MS). */
export function stillReturning(st: FleetState, id: string | null, srvNow: number): boolean {
  if (id === null) return false;
  const t = st.tiles.find((x) => x.id === id);
  if (!t) return false;
  // Still lent, or restoring back in; a tile that is not on its way back (its host reclaimed, failed) drops the label.
  if (t.borrowed !== null || RESTORING_PHASES.has(t.phase)) return true;
  if (t.phase !== "running") return false;
  const ff = t.last_relaunch?.first_frame_at ?? null;
  return ff !== null && srvNow - ff < RETURNING_HOLD_MS;
}

/** Seams show for this long after the pointer last moved over the image. */
export const SEAM_HOLD_MS = 1500;

function seamView(s: ClientState, layout: MosaicLayout | null, tiles: TileView[], input: WallInput, returning: boolean): SeamView {
  const dpr = input.dpr;
  // Full-bleed, the pointer is always over the image: the seams and the hovered tile's
  // outline show only while it moves (or for a long press, or the keyboard).
  const moving = s.ui.pointerOverImage && (s.ui.longPress || (s.ui.pointerMovedAt !== null && input.now - s.ui.pointerMovedAt < SEAM_HOLD_MS));
  const visible = moving || s.ui.keyId !== null;
  const hovered = s.ui.keyId ?? (moving ? s.ui.hoverId : null);
  const target = hovered ?? (returning ? s.ui.returning : null);
  const back = hovered === null && returning;
  const found = target === null ? null : tiles.find((t) => t.id === target) ?? null;
  const tv = found && back ? { ...found, hover: { ...found.hover, last: found.dark ? "your borrowed GPU, coming back" : "your borrowed GPU is back" } } : found;
  const segments = layout ? seamSegments(layout.tiles, layout.image, dpr) : [];
  let label: SeamView["label"] = null;
  if (tv && tv.box && layout) {
    const area = input.mosaicArea ?? layout.image;
    const at = placeLabel(tv.box, input.labelSize ?? { w: 230, h: 92 }, area, input.avoid ?? []);
    label = { ...tv.hover, accent: tv.accent, x: at.x, y: at.y };
  }
  return {
    visible,
    segments,
    lineWidth: 1 / dpr,
    outline: tv && tv.box ? { box: tv.box, color: tv.accent } : null,
    label,
  };
}

export interface SideTag {
  half: Half;
  tag: string;
  text: string;
  x: number;
  y: number;
  align: "right" | "left";
}

export interface StageLabels {
  /** Each half's tag, drawn on the image at its top: beside the line between the halves, or at the image's edge. */
  sides: SideTag[];
  /** A side with no GPUs live: a small label where it would be, or null. */
  empty: { half: Half; text: string; x: number; y: number; align: "right" | "left" } | null;
}

/**
 * A half narrower than this is tagged with its name alone: the longer tag, 14 px uppercase,
 * is about 290 px wide, and it must fit between the divider and the image's edge.
 */
export const SIDE_TAG_FULL_W = 320;

/** Room for a side tag's line (14 px text) and a gap: what is drawn below the tags starts this far under them. */
export const SIDE_TAG_H = 28;

/** The desktop's top row (56 px) and the gap under it; labels drawn on the image start below. */
export const HUD_BAND = 64;

/** The side tags' top, as a share of the picture's height: under the history line and the clock the
 *  renderer writes into the picture, which end at 0.202 of it (scene.cpp text_layout). */
export const SIDE_TAG_TOP = 0.22;

export const EMPTY_SIDE: Record<Half, string> = {
  fcvm: "fcvm: no GPUs live right now",
  ec2: "EC2: no GPUs live right now",
};

/**
 * `awake`: a side with no GPUs is only "empty" once the fleet is up; asleep or waking it is still
 * to come. Without an AWS half there are no sides to tag: only an fcvm wall with no GPU says so.
 */
function stageLabels(layout: MosaicLayout | null, awake: boolean, phone: boolean, aws: boolean): StageLabels {
  if (!layout) return { sides: [], empty: null };
  const img = layout.image;
  const mid = layout.halfLineX;
  const under = img.y + Math.ceil(img.h * SIDE_TAG_TOP);
  const y = phone ? under : Math.max(under, HUD_BAND);
  if (!aws) {
    const none = awake && layout.tiles.length === 0;
    return { sides: [], empty: none ? { half: "fcvm", text: EMPTY_SIDE.fcvm, x: img.x + 12, y: y + 32, align: "left" } : null };
  }
  // A half too narrow for its whole tag (a phone held upright, or a side with few GPUs) says only whose half it is.
  const widthOf = (half: Half) => (mid === null ? img.w : half === "fcvm" ? mid - img.x : img.x + img.w - mid);
  const side = (half: Half, x: number, align: "left" | "right"): SideTag => ({
    half,
    tag: SIDE_TAGS[half].tag,
    text: widthOf(half) < SIDE_TAG_FULL_W ? "" : SIDE_TAGS[half].text,
    x,
    y,
    align,
  });
  if (mid === null) {
    // One side has every GPU: it takes the whole width, and the other says it is empty.
    const present: Half = layout.split >= 1 ? "fcvm" : "ec2";
    const absent: Half = present === "fcvm" ? "ec2" : "fcvm";
    const ey = y + 32;
    return {
      sides: [present === "fcvm" ? side("fcvm", img.x + 12, "left") : side("ec2", img.x + img.w - 12, "right")],
      empty: !awake
        ? null
        : absent === "ec2"
          ? { half: "ec2", text: EMPTY_SIDE.ec2, x: img.x + img.w - 12, y: ey, align: "right" }
          : { half: "fcvm", text: EMPTY_SIDE.fcvm, x: img.x + 12, y: ey, align: "left" },
    };
  }
  return { sides: [side("fcvm", mid - 12, "right"), side("ec2", mid + 12, "left")], empty: null };
}

// ---- the whole page ------------------------------------------------------------

export interface Banner {
  kind: "decode" | "connecting" | "offline" | "reclaimed";
  text: string;
}

export interface WallView {
  title: string;
  site: string;
  landing: LandingView;
  ready: boolean;
  version: number;
  online: boolean;
  banners: Banner[];
  layout: MosaicLayout | null;
  tiles: TileView[];
  score: ScoreView | null;
  labels: StageLabels;
  play: PlayView | null;
  /** The phone's way into the Play drawer: a text link under its one button. */
  playButton: { label: string; open: boolean; phoneLabel: string };
  pause: { label: string; on: boolean };
  /** The newest action, briefly. */
  toast: FeedItem | null;
  /** The last few actions, newest first, for the drawer's About section. */
  feed: FeedItem[];
  counter: CounterView | null;
  isolation: IsolationView;
  /** Asleep or waking: the poster full size and a card instead of tiles. */
  sleep: SleepView | null;
  /** The video, while asleep or waking and until the live image replaces it. */
  reel: ReelView | null;
  focus: FocusView | null;
  /** The image zoomed around an opened VM (also while it zooms back out), or null. */
  zoom: ZoomLayout | null;
  own: OwnView | null;
  /** Null when this fleet lends no GPUs: the button is not shown. */
  ownButton: OwnButton | null;
  /** Shown when this viewer's claim was refused. */
  ownRefusal: { text: string; dismiss: string } | null;
  viewers: string;
  /** A one-time hint the first time the pointer is over the image. */
  hint: string;
  rotateHint: string;
  /** The live image is whole and the fleet awake. */
  live: boolean;
  /** How this viewer's picture arrives (broadcast, direct or combined streams), for the Direct the scene panel; null before the first state. */
  streamMode: string | null;
  /** "2560×1440 · 15 × NVIDIA T4 · 30 fps · path traced", or "". */
  spec: string;
  /** The last race in one line, or "". */
  lastRace: string;
  /** The fcvm GPUs out of rotation, each with its address and why (outOfRotationLine), or "". */
  outOfRotation: string;
  /** The race drawn on the image: a clock per half while it runs, then the result. */
  race: RaceOnImage | null;
  plan: DrawPlan;
  seams: SeamView;
  /** This viewer's borrowed tile is coming back into the image (labelled until it streams). */
  returning: boolean;
  gridLabel: string;
  notices: { key: string; text: string }[];
  /** What the streams cost, for the stats switch. */
  bandwidth: string;
  /** Broadcast mode: the player's URL (with its token) and the latency line; null otherwise. */
  broadcast: { url: string; latency: string; paused: boolean } | null;
  /** The stream stats' line on the wall's rate and the renderer holding it back (wallRateLine). */
  wallRate: string;
}

/**
 * How this viewer's picture arrives, over the switches that change it: a saved broadcast choice
 * is otherwise invisible until a tile is opened. Outside the broadcast it names the mode the
 * worker draws (`shownMode`), which keeps the old streams until every new one is ready (the
 * switch's note says a change is pending). Before the first draw it names `planned`.
 */
export function streamModeLabel(s: ClientState, broadcast: boolean, planned: DrawPlan["mode"]): string {
  if (broadcast) return "Broadcast";
  const drawn = s.frames === null ? planned : s.ui.shownMode;
  return drawn === "aggregated" ? "Combined streams" : "Direct streams";
}

/**
 * The tiles the overlays follow: the drawn generation while a newer one waits for its
 * streams. A browser that cannot decode draws no frames, so it follows the newest.
 */
export function shownTilesOf(s: ClientState, canDecode: boolean): Tile[] {
  return canDecode ? drawnTiles(s) : s.accepted?.tiles ?? [];
}

/**
 * The live image is whole: the drawer says every region it draws has shown a frame, and
 * its report covers every region of the newest plan. The drawer reports every 500 ms, and
 * a wake's last snapshot both says "awake" and opens the last region's stream, so the
 * report alone would let the recording leave over a region with no frame yet.
 */
export function imageWhole(plan: DrawPlan, frames: FrameStats | null): boolean {
  if (!frames?.allLive) return false;
  const live = new Set(frames.live);
  const drawn = (frames.mode === "direct" ? plan.direct : plan.aggregated).filter((x) => x.box !== null && x.url !== null);
  return drawn.length > 0 && drawn.every((x) => live.has(`${x.id} ${x.baseUrl ?? ""}`));
}

/** The tile under an image point, as the pointer targets it: the one drawn there. */
export function pointerTile(s: ClientState, canDecode: boolean, u: number, v: number): Tile | null {
  return tileAt(shownTilesOf(s, canDecode), u, v);
}

/**
 * The tiles the canvas draws now: the shown generation's places and rectangles,
 * each with its latest state when the newest snapshot still has it.
 */
export function drawnTiles(s: ClientState): Tile[] {
  const st = s.accepted;
  if (!st) return [];
  const shown = s.shownLayout;
  if (!shown || shown.gen === st.layout.generation) return st.tiles;
  const now = new Map(st.tiles.map((t) => [t.id, t]));
  return shown.tiles.map((old) => {
    const cur = now.get(old.id);
    return cur ? { ...cur, rect: old.rect } : old;
  });
}

export function pendingIntents(s: ClientState): IntentMsg[] {
  return s.pending.map((p) => p.intent);
}

/**
 * The image's area: the whole stage. The image is contain-fitted in it, and the bands a
 * different aspect leaves (top and bottom, or the sides) hold the controls; nothing is
 * reserved under the image any more.
 */
export function imageArea(stage: Box): Box {
  return stage;
}

/** The line under the image that says what is drawing it: "2560×1440 · 15 × NVIDIA T4 · 30 fps · path traced". */
export function specLine(st: FleetState, s: ClientState, image: Box | null, dpr: number): string {
  if (!image || st.fleet.power.state !== "awake") return "";
  const live = st.tiles.filter(isLive);
  if (live.length === 0) return "";
  const names = new Map<string, number>();
  for (const t of live) if (t.gpu) names.set(t.gpu.name, (names.get(t.gpu.name) ?? 0) + 1);
  const gpu = [...names.entries()].sort((a, b) => b[1] - a[1])[0]?.[0] ?? "GPU";
  // The renderers' own rate where they report it; else what this page receives.
  const reported = live.map((t) => t.fps).filter((x): x is number => x !== null && x > 0);
  const fps = (reported.length > 0 ? reported : Object.values(s.frames?.tiles ?? {}).filter((x) => x.newestT !== null && x.fps > 0).map((x) => x.fps)).sort((a, b) => a - b);
  const parts = [`${Math.round(image.w * dpr)}×${Math.round(image.h * dpr)}`, `${live.length} × ${gpu}`];
  if (fps.length > 0) parts.push(`${Math.round(fps[Math.floor(fps.length / 2)]!)} fps`);
  parts.push("path traced");
  return parts.join(" · ");
}

/**
 * The `fault_message` of the first JSON object in `text` that has one as a string (Firecracker's
 * API error body inside fcvm's output), parsed as JSON; null when none parses. Each candidate is
 * the object around a `"fault_message"` key, so the scan is linear in the text per key found.
 */
function faultMessage(text: string): string | null {
  for (let k = text.indexOf('"fault_message"'); k !== -1; k = text.indexOf('"fault_message"', k + 1)) {
    const i = text.lastIndexOf("{", k);
    if (i === -1) continue;
    // The object that opens at i ends at its matching brace, strings skipped.
    let depth = 0;
    let inString = false;
    let end = -1;
    for (let j = i; j < text.length && end === -1; j++) {
      const c = text[j];
      if (inString) {
        if (c === "\\") j++;
        else if (c === '"') inString = false;
      } else if (c === '"') inString = true;
      else if (c === "{") depth++;
      else if (c === "}" && --depth === 0) end = j;
    }
    if (end === -1) continue;
    try {
      const v: unknown = JSON.parse(text.slice(i, end + 1));
      const m = typeof v === "object" && v !== null ? (v as Record<string, unknown>)["fault_message"] : undefined;
      if (typeof m === "string") return m;
    } catch {
      // Not JSON: look at the next key.
    }
  }
  return null;
}

/**
 * Why a quarantined GPU is out, in a short phrase: the innermost clause of Firecracker's
 * fault message when the error carries one ("VFIO error: Device does not provide MSIx
 * irq"), else the agent's own text before fcvm's output.
 */
export function quarantineReason(error: string | null): string {
  if (!error) return "no reason given";
  const fault = faultMessage(error);
  const text = fault ? fault.split(": ").slice(-2).join(": ") : error.split("; fcvm said: ")[0]!;
  const max = 120;
  return text.length > max ? `${text.slice(0, max - 3)}...` : text;
}

/**
 * The fcvm GPUs that are out of rotation (`gpu_quarantined`), for the strip: the wall is
 * tiled onto the GPUs left, so this line is where a lost GPU and its reason show. "" when none.
 */
export function outOfRotationLine(st: FleetState): string {
  const q = st.failures.filter((f) => f.kind === "gpu_quarantined");
  if (q.length === 0) return "";
  const each = q.map((f) => `${f.sbdf ?? "a GPU"}, ${quarantineReason(f.error)}`).join("; ");
  return `${q.length === 1 ? "1 fcvm GPU" : `${q.length} fcvm GPUs`} out of rotation: ${each}`;
}

/**
 * The last race in one line, so the strip never shows dashes: the newest kept race that timed
 * fcvm and an AWS half, else the scoreboard (whose halves can come from different races), else
 * the newest race with any time, else each half's newest single restart, else "". Asleep or
 * waking, dated.
 */
export function lastRaceLine(fleet: FleetState): string {
  // Without an AWS half, what earlier races timed on one is left out.
  const aws = hasAwsHalf(fleet);
  const st: FleetState = aws
    ? fleet
    : { ...fleet, scoreboard: { fcvm: fleet.scoreboard.fcvm, ec2: null }, races: fleet.races.map((r) => ({ ...r, ec2: null, lambda: null })) };
  const asleep = st.fleet.power.state !== "awake";
  const line = (f: number | null, e: number | null, l: number | null, at: number | null): string =>
    `Last ${aws ? "race" : "restart"}: ${resultLine(f, e, l) ?? ""}${asleep && at !== null ? ` · measured ${fmt.utcDate(at)}` : ""}`;
  const of = (r: RaceRecord): string => line(r.fcvm?.time_ms ?? null, r.ec2?.time_ms ?? null, r.lambda?.time_ms ?? null, r.started_at);
  const newest = [...st.races].reverse();
  const both = newest.find((r) => r.fcvm?.time_ms != null && (r.ec2?.time_ms != null || r.lambda?.time_ms != null));
  if (both) return of(both);
  const { fcvm, ec2, lambda } = st.scoreboard;
  if (fcvm !== null || ec2 !== null || lambda != null) return line(fcvm?.last_ms ?? null, ec2?.last_ms ?? null, lambda?.last_ms ?? null, st.relaunch_all?.started_at ?? null);
  const race = newest.find((r) => r.fcvm?.time_ms != null || r.ec2?.time_ms != null || r.lambda?.time_ms != null);
  if (race) return of(race);
  const single = (h: Backing): string | null => {
    let best: Tile | null = null;
    for (const t of st.tiles) {
      if (t.half !== h || relaunchMs(t) === null) continue;
      if (best === null || t.last_relaunch!.first_frame_at! > best.last_relaunch!.first_frame_at!) best = t;
    }
    return best === null ? null : `${tileName(best)} back in ${fmt.seconds(relaunchMs(best)!)}`;
  };
  const singles = [single("fcvm"), single("ec2"), single("lambda")].filter((x): x is string => x !== null);
  return singles.length > 0 ? `Last single restarts: ${singles.join(" · ")}` : "";
}

export function wallView(input: WallInput): WallView {
  const s = input.state;
  const st = s.accepted;
  const srvNow = serverNow(s.clock, input.now);
  const online = s.connection === "open";
  const banners: Banner[] = [];
  if (!input.canDecode) {
    banners.push({ kind: "decode", text: "This browser cannot decode H.264 with WebCodecs, so the picture stays still. Chrome, Edge and Safari 16.4 or later can." });
  }
  if (!st) {
    banners.push({ kind: "connecting", text: s.connection === "closed" ? "Cannot reach the fleet yet. Trying again." : "Connecting to the fleet." });
  } else if (!online) {
    // The broadcast is the coordinator's own push, so its viewers see nothing until it is back.
    const meanwhile = watchesBroadcast(s)
      ? "The broadcast comes through it, so the picture and the controls come back when it does."
      : "The picture still streams straight from the VMs; the controls are paused until it is back.";
    banners.push({ kind: "offline", text: `Reconnecting to the coordinator. ${meanwhile}` });
  }
  if (st) {
    // A reclaimed host's tiles leave the tiling at once; `failures` keeps it for a minute.
    // A host replaced for a dead GPU drains too, and AWS did not take it.
    const replacing = new Set(st.failures.filter((f) => f.kind === "host_replacing").map((f) => f.host));
    const reclaimed = new Set([
      ...st.failures.filter((f) => f.kind === "host_reclaimed").map((f, i) => f.host ?? `#${i}`),
      ...st.fleet.hosts.filter((h) => h.draining && !replacing.has(h.name)).map((h) => h.name),
    ]);
    if (reclaimed.size > 0) {
      banners.push({
        kind: "reclaimed",
        text: `AWS reclaimed ${reclaimed.size === 1 ? "an fcvm host" : `${reclaimed.size} fcvm hosts`}. The image is re-tiled onto the GPUs left.`,
      });
    }
  }
  const poster = input.poster ?? null;
  const emptyPlan: DrawPlan = {
    mode: s.ui.mode,
    direct: [],
    aggregated: [],
    tiles: [],
    focus: null,
    zoom: null,
    image: null,
    dpr: input.dpr,
    darkFill: "#06080B",
    estimatedBps: 0,
    poster,
    paused: s.ui.paused,
    darkFadeMs: input.reducedMotion ? REDUCED_MOTION_DARK_FADE_MS : 0,
    suspended: s.ui.suspended,
    posterFull: false,
    posterFixed: false,
    gen: s.accepted?.layout.generation ?? 0,
    atT: 0,
  };
  const area = input.mosaicArea
    ? imageArea(input.mosaicArea)
    : null;
  const common = {
    title: TITLE,
    site: SITE,
    landing: landingView("wall", {
      lambda: s.accepted?.tiles.some((t) => t.half === "lambda") === true,
      // Before the first state the switch says (landingView's default).
      ...(s.accepted ? { comparison: hasAwsHalf(s.accepted) } : {}),
    }),
    version: s.version,
    online,
    banners,
    playButton: { label: "Direct the scene", open: s.ui.drawer, phoneLabel: "Direct the scene: write a word in the sky, drop a light" },
    pause: { label: s.ui.paused ? "Resume" : "Pause", on: s.ui.paused },
    hint: watchesBroadcast(s) ? "This is the broadcast: click a square to look at its VM, or write a word or drop a light from Direct the scene." : "Click a square to look at its VM.",
    rotateHint: "Turn sideways for full screen",
  };
  if (!st) {
    // Before the first snapshot the poster still goes where the image will be.
    const image = area ? fitContain(area, 16 / 9) : null;
    return {
      ...common,
      ready: false,
      layout: null,
      tiles: [],
      score: null,
      labels: { sides: [], empty: null },
      play: null,
      toast: null,
      feed: [],
      counter: null,
      isolation: isolationView(null),
      sleep: null,
      reel: null,
      focus: null,
      zoom: null,
      own: null,
      ownButton: null,
      ownRefusal: null,
      viewers: "",
      live: false,
      streamMode: null,
      spec: "",
      lastRace: "",
      outOfRotation: "",
      race: null,
      plan: { ...emptyPlan, image },
      seams: { visible: false, segments: [], lineWidth: 1 / input.dpr, outline: null, label: null },
      returning: false,
      gridLabel: "",
      notices: [],
      bandwidth: "",
      wallRate: "",
      broadcast: null,
    };
  }
  const pend = pendingIntents(s);
  const sleep = sleepView(st, srvNow, online, pend.some((i) => i.name === "wake"));
  // Two tilings while a re-tile settles: the plan is the newest generation (its
  // streams open now), and the overlays follow the one the canvas still draws.
  const shownTiles = shownTilesOf(s, input.canDecode);
  const planLayout = area ? layoutMosaic(area, st.tiles, input.dpr, st.image_aspect) : null;
  const placedLayout = shownTiles === st.tiles ? planLayout : area ? layoutMosaic(area, shownTiles, input.dpr, st.image_aspect) : null;
  // Without an AWS half the picture is one side: no line divides it, even with nothing placed.
  const aws = hasAwsHalf(st);
  const layout = placedLayout && !aws ? { ...placedLayout, halfLineX: null, split: 1 } : placedLayout;
  const placedById = new Map<string, PlacedTile>(layout?.tiles.map((p) => [p.id, p]) ?? []);
  const placedPlan = new Map<string, PlacedTile>(planLayout?.tiles.map((p) => [p.id, p]) ?? []);
  // Asleep or waking, a tile that is not rendering yet shows the poster, not a dark square.
  // A dark tile's glyph and phase sit in the part of it the controls over the image leave clear.
  const hud = input.phone ? [] : input.hud ?? [];
  const finish = (tv: TileView) =>
    sleep && tv.dark ? { ...tv, dark: false, hatch: false, content: null } : tv.content ? { ...tv, content: clearBand(tv.content, hud) } : tv;
  const tiles = shownTiles.map((t) => finish(tileView(t, s, st, placedById.get(t.id)?.box ?? null, srvNow, pend)));
  const planViews = shownTiles === st.tiles ? tiles : st.tiles.map((t) => finish(tileView(t, s, st, placedPlan.get(t.id)?.box ?? null, srvNow, pend)));
  // Broadcast mode: one video of the whole wall; no GPU of one's own. An opened VM zooms the
  // broadcast at once, and a viewer holding a direct token also opens that VM's own stream (and
  // only that one); a late viewer has none, so its zoom stays on the broadcast.
  const broadcast = watchesBroadcast(s);
  const admit = s.admission?.direct?.value ?? null;
  const focusTile = s.ui.focusId === null ? null : st.tiles.find((t) => t.id === s.ui.focusId) ?? null;
  const own = broadcast ? null : ownView(s, st, srvNow, input);

  // A VM opened: the whole image zooms until that VM fills the stage, and the tiles around it
  // stay in place, dimmed. The page animates `zoom`; without it an opened VM is fully zoomed.
  const insets = input.zoomInsets ?? zoomInsetsFor(input.phone, 0);
  const step: ZoomStep | null = input.zoom !== undefined && input.zoom !== null ? input.zoom : focusTile ? { from: null, to: focusTile.id, progress: 1 } : null;
  const zArea = input.zoomArea ?? area;
  const zoom = !own && zArea && planLayout && step ? layoutZoom(planLayout.image, zArea, st.tiles, step, input.dpr, st.image_aspect, insets) : null;
  // Where the zoom ends while it opens: what the streams are asked for (a height change keeps each
  // stream and its frames, so they can follow the target and not every step of the animation).
  const opening = zoom && focusTile && zoom.focus?.id === focusTile.id ? focusTile : null;
  const target = opening && zArea && planLayout ? layoutZoom(planLayout.image, zArea, st.tiles, { from: opening.id, to: opening.id, progress: 1 }, input.dpr, st.image_aspect, insets) : null;
  const detailHeight = opening && zArea ? streamHeightFor(zoomTarget(zArea, opening.rect, st.image_aspect, insets).h * input.dpr, tileAspectOf(opening.rect, st.image_aspect), DETAIL_TILE_PX) : null;
  const zoomBox = (id: string): Box | null => {
    const b = zoom?.layout.tiles.find((p) => p.id === id)?.box ?? null;
    return b && zArea && boxesMeet(b, zArea) ? b : null;
  };
  const focusPlaced = zoom?.focus && focusTile && zoom.focus.id === focusTile.id ? { box: zoom.focus.box, streamHeight: detailHeight ?? zoom.focus.streamHeight } : null;
  const focusBroadcast = broadcast ? (admit === null ? "late" : "seated") : null;
  const focus = focusTile
    ? focusView(s, tiles.find((x) => x.id === focusTile.id)!, focusTile, input, srvNow, online, focusPlaced, opening && zArea ? zoomTarget(zArea, opening.rect, st.image_aspect, insets) : null, focusBroadcast)
    : null;
  const covered = focus !== null || own !== null || zoom !== null;

  // Direct: each tile asks for the device pixels it covers. With the viewer's own GPU on screen
  // the others (still streaming, not drawn) ask for the smallest. While a VM opens it asks for its
  // detail height and is kept out of the budget; the tiles still on screen around it keep their
  // wall height and start at q=lo (they are dimmed), and the ones the zoom pushed off screen ask
  // for the smallest. Then everything but the kept one drops to q=mid, then q=lo, and steps down
  // until the streams fit the bandwidth budget.
  const asks: StreamAsk[] = st.tiles.filter(isLive).map((t) => {
    const wall = placedPlan.get(t.id)?.streamHeight ?? 144;
    if (own) return { id: t.id, rect: t.rect, height: STREAM_HEIGHTS[0], keep: false };
    if (opening && target) {
      if (t.id === opening.id) return { id: t.id, rect: t.rect, height: detailHeight!, keep: true };
      const b = target.layout.tiles.find((p) => p.id === t.id)?.box;
      return b && zArea && boxesMeet(b, zArea) ? { id: t.id, rect: t.rect, height: wall, keep: false, dim: true } : { id: t.id, rect: t.rect, height: STREAM_HEIGHTS[0], keep: false };
    }
    return { id: t.id, rect: t.rect, height: wall, keep: false };
  });
  const fitted = fitBandwidth(asks, st.image_aspect, input.budgetBps);
  // Every tile streams over the one family the probe chose; until it answers, none does.
  const family = s.net.family;
  const zoomed = zoom?.focus ?? null;
  const direct: DrawSource[] = st.tiles.filter((t) => isLive(t) && streamUrl(t, family) !== null).map((t) => {
    const height = fitted.heights.get(t.id) ?? 144;
    const q = fitted.quality.get(t.id) ?? "std";
    const base = streamUrl(t, family)!;
    // Zoomed, the opened VM is drawn on its own over the mosaic (plan.zoom.source), so its entry here keeps streaming undrawn.
    const box = own ? null : zoom ? (zoomed?.id === t.id ? null : zoomBox(t.id)) : placedPlan.get(t.id)?.box ?? null;
    return { id: `d:${t.id}`, url: frameSocketUrl(base, height, q), baseUrl: base, height, box, admit };
  });
  // Aggregated: each region is one big tile; it asks for the height it covers on the wall. Only the
  // aggregates with a URL in this viewer's family stream.
  const aggregated: DrawSource[] = st.aggregates
    .filter((g) => streamUrl(g, family) !== null)
    .map((g) => {
      const box = planLayout ? rectOnScreen(planLayout.image, g.rect, input.dpr) : null;
      const height = own || !box ? STREAM_HEIGHTS[0] : streamHeightFor(box.h * input.dpr);
      const base = streamUrl(g, family)!;
      const zb = zoom ? rectOnScreen(zoom.layout.image, g.rect, input.dpr) : null;
      const drawn = own ? null : zoom ? (zb && zArea && boxesMeet(zb, zArea) ? zb : null) : box;
      return { id: `a:${g.id}`, url: frameSocketUrl(base, height, "std"), baseUrl: base, height, box: drawn, admit };
    });
  let focusSource: DrawSource | null = null;
  const claimUrl = s.own.claim ? streamUrl(s.own.claim, family) : null;
  if (own && own.placed && s.own.claim && claimUrl) {
    const c = s.own.claim;
    focusSource = { id: `o:${c.id}`, url: frameSocketUrl(claimUrl, own.placed.streamHeight, "std"), baseUrl: claimUrl, height: own.placed.streamHeight, box: own.placed.box, admit };
  }
  // Broadcast mode streams only the opened VM, and only while it is open and this viewer holds a direct token.
  // A connection that has not passed Turnstile holds no token and, without a broadcast, streams nothing.
  const unseated = !broadcast && s.admission?.verify === true;
  const shownDirect = broadcast ? direct.filter((d) => admit !== null && focusTile !== null && d.id === `d:${focusTile.id}`) : unseated ? [] : direct;
  let zoomDraw: ZoomDraw | null = null;
  if (zoom) {
    const src = zoomed ? shownDirect.find((d) => d.id === `d:${zoomed.id}`) : undefined;
    zoomDraw = {
      box: zoomed?.box ?? null,
      source: src && zoomed ? { ...src, box: zoomed.box } : null,
      near: ZOOM_DIM_NEAR * zoom.dim,
      far: ZOOM_DIM_FAR * zoom.dim,
      overBroadcast: broadcast,
    };
  }
  const plan: DrawPlan = {
    ...emptyPlan,
    // Aggregated only where the serving aggregates serve this viewer's family; otherwise direct.
    // Broadcast mode streams nothing to the canvas but an opened VM's own stream: the video plays over it.
    mode: !broadcast && aggregatedAvailable(st.aggregates, family) && s.ui.mode === "aggregated" ? "aggregated" : "direct",
    direct: shownDirect,
    aggregated: broadcast || unseated ? [] : aggregated,
    suspended: s.ui.suspended || unseated || (broadcast && shownDirect.length === 0),
    focus: focusSource,
    zoom: zoomDraw,
    estimatedBps: fitted.bps,
    image: own ? null : zoom ? zoom.layout.image : planLayout?.image ?? null,
    posterFull: sleep !== null || unseated,
    // Until the live image has replaced the video, the still under it is the video's own first frame.
    ...((sleep !== null || s.ui.reelOn) && input.media?.meta ? { poster: reelStill(input.media.base, input.media.meta), posterFixed: true } : {}),
    gen: st.layout.generation,
    atT: st.layout.from_frame / FRAME_RATE,
    tiles: st.tiles.map((t, i) => {
      const tv = planViews[i]!;
      const box = own ? null : zoom ? zoomBox(t.id) : placedPlan.get(t.id)?.box ?? null;
      return { id: t.id, half: t.half, box, dark: tv.dark, outline: tv.darkOutline, slowFade: tv.slowFade };
    }),
  };

  const play = playView(s, st, srvNow, pend, plan, input, online);
  // The live picture is whole: every stream has a frame at one t, or in broadcast mode the
  // player has presented one (the canvas streams nothing then).
  const pictureWhole = broadcast ? input.broadcastLatencyMs !== undefined && input.broadcastLatencyMs !== null : imageWhole(plan, s.frames);
  const returning = stillReturning(st, s.ui.returning, srvNow);
  const latestNudge = [...s.notices].reverse().find((n) => n.intent === "nudge")?.id ?? null;
  const labels = stageLabels(covered ? null : layout, st.fleet.power.state === "awake", input.phone, aws);
  return {
    ...common,
    ready: true,
    layout,
    tiles,
    score: scoreView({ st, now: srvNow, pending: pend, online }),
    labels,
    play,
    toast: toastView(st, srvNow, s.you),
    feed: feedView(st, srvNow, s.you, 5),
    counter: counterView(st),
    isolation: isolationView(st),
    sleep,
    reel: input.media
      ? reelView({
          base: input.media.base,
          meta: input.media.meta,
          power: st.fleet.power.state,
          reelOn: s.ui.reelOn,
          allLive: pictureWhole,
          reducedMotion: input.reducedMotion ?? false,
          saveData: input.saveData ?? false,
          // A phone held upright may be turned: the picture is then as high as the phone is wide.
          boxHeight: (input.phone ? planLayout?.image.w : planLayout?.image.h) ?? 0,
          dpr: input.dpr,
          downlinkMbps: input.downlinkMbps ?? null,
        })
      : null,
    focus,
    zoom,
    own,
    ownButton: broadcast ? null : ownButton(st, srvNow, online, s.own.requestId !== null || (s.own.claim !== null && s.own.claim.phase !== "ended")),
    ownRefusal: s.own.refused === null ? null : { text: `No GPU is free right now: ${s.own.refused}. Try again in a minute.`, dismiss: "OK" },
    viewers: fmt.count(st.viewers.active, "person watching", "people watching"),
    live: st.fleet.power.state === "awake" && pictureWhole,
    streamMode: streamModeLabel(s, broadcast, plan.mode),
    spec: specLine(st, s, planLayout?.image ?? null, input.dpr),
    lastRace: lastRaceLine(st),
    outOfRotation: outOfRotationLine(st),
    race: covered ? null : raceOnImage(st, srvNow, layout?.image ?? null, layout?.split ?? 0.5, labels.sides[0] ? labels.sides[0].y + SIDE_TAG_H : 0),
    plan,
    seams: seamView(s, covered ? null : layout, tiles, input, returning),
    returning,
    bandwidth: `${fmt.count(plan.direct.length, "direct stream", "direct streams")}, about ${fmt.mbps(plan.estimatedBps)} at the renderer's bit rate`,
    wallRate: wallRateLine(s.frames, st.tiles),
    // Asleep there is nothing to broadcast: the video shows, over its first frame.
    broadcast:
      broadcast && s.admission?.broadcast && st.fleet.power.state !== "asleep"
        ? {
            url: s.admission.broadcast.value,
            // The page's Pause, and a tab hidden long enough to close its streams.
            paused: s.ui.paused || s.ui.suspended,
            latency:
              input.broadcastLatencyMs === undefined || input.broadcastLatencyMs === null
                ? "broadcast, waiting for its first frame"
                : `broadcast, ${(input.broadcastLatencyMs / 1000).toFixed(1)} s behind the fleet`,
          }
        : null,
    notices: s.notices.flatMap((n) => {
      // Only the latest stop choice speaks: a later pick replaced the earlier one's vote.
      if (n.intent === "nudge" && n.id !== latestNudge) return [];
      // A pick is dated by when the coordinator applied it, which says which vote it was in.
      const applied = st.actions.find((a) => a.id === n.id && a.name === n.intent);
      const text = noticeText(n, { nudges: st.nudges, srvNow, srvAt: applied?.at ?? serverNow(s.clock, n.at) });
      return text === null ? [] : [{ key: n.id, text }];
    }),
    gridLabel: `The image, ${fmt.count(st.tiles.length, "square", "squares")}${aws ? ": fcvm on the left, EC2 on the right" : ""}. Arrow keys move between squares, Enter opens one.`,
  };
}

/** Notices older than this are dropped. */
export const NOTICE_MS = 8000;

const INTENT_LABEL: Record<string, string> = {
  restart_now: "The restart",
  relaunch: "The restart",
  light: "The light",
  nudge: "Your choice of stop",
  wake: "The wake",
};

/** What a notice needs from the fleet: the directed camera, the server time now and at the notice. */
export interface NoticeContext {
  nudges: Nudges | null;
  srvNow: number;
  srvAt: number;
}

/**
 * A notice, as the page says it: a refused action, and what a stop choice will do. Words and
 * claims have their own lines.
 */
export function noticeText(n: Notice, ctx: NoticeContext | null = null): string | null {
  if (n.intent === "nudge" && ctx?.nudges) return stopChoiceText(n, ctx.nudges, ctx.srvNow, ctx.srvAt);
  if (n.kind !== "refused" || n.intent === "word" || n.intent === "claim_gpu" || n.intent === "claim_camera" || n.intent === "release_gpu" || n.intent === "resume_claim") return null;
  const what = INTENT_LABEL[n.intent] ?? n.intent;
  return `${what} was not applied${n.reason ? `: ${n.reason}` : ""}`;
}

/**
 * What a viewer's stop choice will do, from the open vote now: the vote is always open, for
 * the first hold not yet decided, so a counted pick is next up, comes after the hold already
 * decided, or trails the leader until the vote closes.
 */
function stopChoiceText(n: Notice, nd: Nudges, srvNow: number, srvAt: number): string {
  const target = String(n.args["target"] ?? "");
  const label = (id: string | null) => nd.targets.find((x) => x.id === id)?.label ?? null;
  const inT = (at: number | null) => (at === null ? "" : `, in ${fmt.countdown(at - srvNow)}`);
  const leader = nd.targets.find((x) => x.id === nd.leading) ?? null;
  const nextUp =
    nd.next !== null
      ? `Next up: ${nd.next_label ?? "the next stop"}${inT(nd.arrive_next_at)}`
      : leader
        ? `Next up: ${leader.label}${inT(leader.arrive_at)}`
        : "";
  const mine = nd.targets.find((x) => x.id === target) ?? null;
  if (n.kind === "refused") {
    const why = mine === null && target !== nd.next ? "That stop is not offered now." : `Your pick did not count${n.reason ? `: ${n.reason}` : ""}.`;
    return [why, nextUp].filter(Boolean).join(" ");
  }
  if (target === nd.next) return nextUp;
  // Reached, unless the open vote offers it again (a return after the hold already decided).
  if (target === nd.holding && mine === null) return `Your pick, ${nd.holding_label ?? "this stop"}: the camera is there now`;
  // The vote this pick was in has closed and chose another stop.
  if (mine === null || (nd.opened_at !== null && srvAt < nd.opened_at)) {
    return `The vote went to ${nd.next_label ?? label(nd.leading) ?? "another stop"}. Pick again for the stop after it.`;
  }
  if (target === nd.leading) {
    return nd.next === null
      ? `Next up: your pick, ${mine.label}${inT(mine.arrive_at)}`
      : `Your pick, ${mine.label}, comes after ${nd.next_label ?? "the next stop"}${inT(mine.arrive_at)}`;
  }
  const closes = nd.closes_at === null ? "" : ` The vote closes in ${fmt.countdown(nd.closes_at - srvNow)}.`;
  return `Your vote for ${mine.label} is in; ${leader ? `${leader.label} leads ${leader.votes} to ${mine.votes}` : "another stop leads"}.${closes}`;
}

/** Whether the page must verify the viewer before sending an action. */
export function needsVerify(s: ClientState): boolean {
  return s.turnstile.sitekey !== null && !s.turnstile.verified;
}


/**
 * Aggregated mode is available to a viewer when an aggregate serves its family and every
 * aggregate that is serving at all (a URL in either family) serves its family: otherwise a
 * half drawn only by an aggregate the viewer cannot open would stay dark. An aggregate not
 * serving yet (no URL, as during a wake) does not count against it.
 */
export function aggregatedAvailable(aggregates: readonly Aggregate[], family: Family | null): boolean {
  const serving = aggregates.filter((a) => a.frame_url !== null || a.frame_url_v4 !== null);
  return serving.length > 0 && serving.every((a) => streamUrl(a, family) !== null);
}

/** The stats drawer's line on the address family the tiles stream over. */
export function familyLine(net: ClientState["net"]): string {
  if (net.family === null) return "Address family: checking";
  const name = net.family === "v6" ? "IPv6" : "IPv4";
  if (net.via === "race" && net.probeMs !== null)
    return `Address family: ${name} for every tile (connected first, in ${Math.round(net.probeMs)} ms)`;
  if (net.via === "no-answer")
    return `Address family: IPv4 for every tile (neither family connected in ${FAMILY_PROBE_ATTEMPTS} tries of ${(FAMILY_PROBE_MS / 1000).toFixed(1)} s)`;
  return `Address family: ${name} for every tile (the tiles have no ${net.family === "v6" ? "IPv4" : "IPv6"} address)`;
}
