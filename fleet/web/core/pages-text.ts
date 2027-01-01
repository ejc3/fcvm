// Pages mode ("One VM per page"): every word the page shows, and nothing else. The source is the
// owner's text for the mode (TEXT.md of the render council, 2026-11-24, with its amendments of
// 2026-11-25 in force: renders in flight per side, the hold line, the transforms as measured, one
// table under the wall). Curly braces in TEXT.md are the arguments here. core/test/pages-text.test.ts
// pins each one; `isPageText` is how the tests check that a string on the page is one of them.
//
// Source notes behind the Setup lists (the owner's ruling: notes, not page text). The campaign
// is renders-20261231: one boot, kernel 7.3.8-fcvm-bb92aa3e308c, summary in
// bench/chromium/results/renders-20261231-summary.json. Kitesurf's bundle is
// //packages/engine:dist in Bazel's default mode, which is what the repository's deploy builds;
// against -c opt (regimes bundle-*) it measured the same at its limit and at one in flight.
// The campaign's host records give the kernel command line as kvm-arm.mode=nested arm64.nv2.

import { CHECK_TILE, NO_VIDEO_TILE } from "./novideo.ts";

export const TITLE = "One VM per page";
export const SWITCH = "Pages";

/** Under the title: one line on a wide screen, the shorter one on a phone. */
export const LANDING = "Left: every render restores a new VM running Chromium, then discards it. Right: Cloudflare's Kitesurf engine renders the same pages on the same host.";
export const LANDING_PHONE = "A new VM per render on the left; Cloudflare's Kitesurf engine on the right.";

/** The halves' names, as TEXT.md's tables name them. */
export const SIDE_NAMES = { fcvm: "fcvm", kitesurf: "Kitesurf" } as const;

export const fcvmHeader = (vcpus: string) => `Our Chromium build in a new ${vcpus}-vCPU microVM per render.`;
export const KITESURF_HEADER = "Release build on workerd, kept warm.";
export const SETUP = "Setup";
/** Kitesurf's header while a Chromium-only transform is set. */
export const notApplied = (transform: string) => `${transform}: not applied here.`;

// ---- a tile --------------------------------------------------------------------------------

export const tileName = (page: string) => `${page} ↗`;
export const tileAria = (page: string) => `${page}: open the live site`;
export const vmCount = (n: string) => `VM ${n}`;
export const renderCount = (n: string) => `render ${n}`;
export const msText = (ms: string) => `${ms} ms`;
export const failedCount = (n: string) => `${n} failed`;
export const KEY_FCVM = "One mark, one VM. Length is render time; the tall start is the restore.";
export const KEY_KITESURF = "One mark, one render. No restore.";

// A tile zoomed in on.
export const zoomIn = (page: string, side: string) => `${page} on ${side}: zoom in`;
export const ZOOM_VM = "VMs so far";
export const ZOOM_RENDER = "Renders so far";
export const ZOOM_RESTORED = "Restored in";
export const ZOOM_DRAWN = "Page drawn in";
export const ZOOM_TOTAL = "Total";
export const zoomOther = (side: string) => `Same page on ${side}`;
export const ZOOM_FCVM = "Each picture comes from a new VM, which is discarded once the page is drawn.";
export const ZOOM_KITESURF = "Each picture is a new render in an engine that is kept running.";
export const ZOOM_CLOSE = "Close";

// Tile states.
export const WAITING = "Waiting for the first render";
export const stoppedFor = (s: string) => `No screenshot for ${s} s. Trying again.`;
export const UNREACHABLE = "Cannot reach this tile. Trying again.";
export const unsupported = (feature: string) => `Kitesurf doesn't support ${feature} (Cloudflare's post)`;

// ---- the centre ------------------------------------------------------------------------------

export const live = (k: string) => `Live. ${k} CPUs a side. Each side adds renders in flight until its CPUs are full or render time spikes.`;
export const SOONER_ON = "Sooner on";
export const ofPages = (n: string) => `of ${n} pages`;
export const IN_FLIGHT = "In flight";
export const limitFound = (x: string) => `limit found at ${x}`;
export const ADDING = "adding";
export const holdingAt = (n: string) => `holding at ${n}`;
export const backedOffTime = (n: string, p: string) => `backed off from ${n}: render time rose ${p}%`;
export const backedOffCpus = (n: string) => `backed off from ${n}: its CPUs were full`;
export const holdLine = (n: string, next: string, m: string) => `holding at ${n}; tries ${next} in ${m} min`;
export const CPU_PER_RENDER = "CPU per render, mean";
export const RENDERS_A_SECOND = "Renders a second";
export const microVms = (n: string) => `${n} microVMs restored and discarded`;
export const engines = (n: string) => `${n} engines, one per render in flight`;
export const failedLine = (a: string, b: string, c: string, d: string) => `Failed: ${a} of ${b} · ${c} of ${d}`;
export const CURVE_CAPTION = "Renders a second and render time against renders in flight.";
export const LEGEND_TIME = "The time on a tile: how long its last render took.";
export const legendFilled = (t: string) => `Filled time: faster on that page by more than ${t}%.`;
export const LEGEND_STRIP = "Strip: one mark per render.";

// ---- the overlay and the transforms -------------------------------------------------------------

export const PLACEHOLDER = "Write on every page";
export const ADD = "Add";
export const CLEAR = "Clear";
export const GROUP_BOTH = "Both";
export const GROUP_CHROMIUM = "Chromium only";
/** A transform's button, by the name the coordinator lists. A name not here is not shown. */
export const TRANSFORM_LABELS: Readonly<Record<string, string>> = {
  mirror: "Mirror",
  flip: "Flip",
  rotate: "Rotate",
  scale: "Scale",
  zoom: "Zoom",
  skew: "Skew",
  invert: "Invert",
  tilt: "Tilt",
  blur: "Blur",
};
/** The band while an overlay is set; the parts that are not set are left out with their separator. */
export function band(text: string | null, transform: string | null, s: string): string {
  const parts = [...(text !== null ? [`"${text}"`] : []), ...(transform !== null ? [transform] : []), `${s} s left`];
  return `On every page: ${parts.join(" · ")}`;
}
export const notShown = (reason: string) => `Not shown: ${reason}.`;
export const oneChangeEvery = (n: string) => `One change per visitor every ${n} s.`;
export const lockedNote = (n: string, s: string) => `${oneChangeEvery(n)} You can change the pages again in ${s} s.`;
export const JUST_CHANGED = "Another visitor just changed the pages. Try again in a few seconds.";

// ---- Setup lists ----------------------------------------------------------------------------------

export const setupVcpu = (n: string) => `${n} vCPU`;
export const setupMem = (mem: string) => `${mem} MiB`;
export const setupPageSize = (size: string) => `${size} pages`;
export const setupOneSnapshot = (n: string) => `one snapshot for all ${n} pages`;
export const setupKernel = (k: string) => `kernel ${k}`;
export const setupFcvm = (commit: string) => `fcvm ${commit}`;
export const setupCommit = (c: string) => `commit ${c}`;
export const SETUP_RELEASE = "release build";
export const setupWorkerd = (v: string) => `workerd ${v}`;
export const setupEngines = (n: number) => `${n} ${n === 1 ? "engine" : "engines"}`;
export const setupReplay = (protocol: string) => `replay over ${protocol}`;
export const setupWarmed = (n: string) => `warmed ${n} renders`;
export const setupRecycled = (n: string) => `engines recycled at ${n} GiB`;
export const setupInFlight = (n: string) => `${n} renders in flight`;
export const setupPinned = (k: string) => `${k} pinned CPUs a side`;

/** What was done to make the fcvm side fast, under its Setup list. The gain is the recorded run's `alone-fcvm` against `alone-stock`. */
export const FAST = "What makes it fast";
export const FAST_ITEMS = [
  "Chromium's code is laid out in the order a render uses it.",
  "The parts of Chromium a render reads are loaded before the snapshot.",
  "It writes the screenshot straight to shared memory.",
  "VMs share the snapshot's memory until they write to it.",
  "Each VM's network is ready before the VM starts.",
] as const;
export const FAST_GAIN: Linked = { before: "Running alone, 43.6 renders a second with ", link: "our Chromium build", after: ", 29.6 with the stock one (December 31, 2026)." };

// ---- What is this? ---------------------------------------------------------------------------

export const WHAT_IS = "What is this?";
export const whatIs1 = (n: string) => `The ${n} pages are the ones Cloudflare published Kitesurf figures for, captured once and replayed from this host. Each name links to the live site.`;
export const WHAT_IS_2 = "Left: each render restores a Firecracker microVM from a snapshot of our running Chromium build. The restore is inside every time shown.";
export const WHAT_IS_3 = "Right: Kitesurf from Cloudflare's public repository, a release build on workerd, warmed before the first render. It is not Cloudflare's hosted Browser Run, whose isolate limits are not public.";
export const whatIs4 = (k: string, m: string) =>
  `Each side has the same ${k} pinned CPUs and raises its renders in flight until they are full or render time spikes, then backs off. After a back-off a side holds for ${m} minutes, then tries one more.`;
export const WHAT_IS_OVERLAY = "Text or a transform you add is put into the pages before they are rendered. Tilt is applied on the left only: Kitesurf doesn't render it.";

// ---- under the wall ----------------------------------------------------------------------------

export const REPORT_URL = "https://ejc3.github.io/fcvm/shared-nothing-renders.html";
/** Text with a link on part of it: `before` + link + `after`. */
export interface Linked {
  before: string;
  link: string;
  after: string;
}
export const RECORDED_RUNS = "Recorded runs";
export const NOT_LIVE: Linked = { before: "Not live. From the ", link: "benchmark report", after: "." };
export const TABLE_CAPTION = "This setup, on the replay";
export const tableSub = (campaign: string, date: string, instance: string, kernel: string) => `${campaign}, ${date}, ${instance}, kernel ${kernel}; both sides running at their limit.`;
export const NO_RECORDED_RUN = "No recorded run of this setup yet.";
export const HOSTED_LINE: Linked = { before: "Cloudflare's hosted Browser Run on the live sites: see the ", link: "benchmark report", after: "." };
/** Which Chromium the left side runs, with its patches and build scripts. */
export const BUILD_URL = "https://github.com/ejc3/fcvm/tree/main/bench/chromium-min";
export const BUILD_LINE: Linked = { before: "fcvm runs ", link: "our Chromium build", after: "." };
export const linkedText = (l: Linked) => `${l.before}${l.link}${l.after}`;

// ---- strings TEXT.md does not give ---------------------------------------------------------------

/**
 * What the page needs and TEXT.md does not say, each kept to the fewest words and listed here so a
 * test pins it. The page's pull request names each one for the owner's word.
 */
export const NOT_IN_TEXT = {
  /** A report's age, where the page shows the last report and not the live one. */
  ago: (span: string) => `${span} ago`,
  /** The same, under a second. */
  justNow: "just now",
  /** No host runs the mode, and the page has never had its pages: the coordinator's own refusal reason. */
  noHost: "No host runs the pages now.",
  /** The coordinator's socket, as every other mode says it. */
  connecting: "Connecting to the fleet.",
  cannotReachFleet: "Cannot reach the fleet yet. Trying again.",
  /** The recorded table's rows TEXT.md does not name: the mean of the pages' medians, and the failures. */
  oneOfEachPage: "One of each page",
  failedRow: "Failed",
  /** A side's curve before its search has measured two levels. */
  curveWaiting: "Waiting for two levels to be measured.",
  /** A host that runs the mode and lists no pages yet. */
  noPages: "Waiting for the host's list of pages.",
  /** How long a tile's render has been out (#2160). */
  renderingFor: (s: string) => `rendering ${s} s`,
} as const;

/** The table's row labels: the centre's labels for the same figures, and two TEXT.md does not give. */
export const ROW_RATE = RENDERS_A_SECOND;
export const ROW_ONE_OF_EACH = NOT_IN_TEXT.oneOfEachPage;
export const ROW_CPU = CPU_PER_RENDER;
export const ROW_IN_FLIGHT = IN_FLIGHT;
export const ROW_FAILED = NOT_IN_TEXT.failedRow;
export const ofCount = (a: string, b: string) => `${a} of ${b}`;

// ---- matching ------------------------------------------------------------------------------------

/**
 * What a template's argument may be: a number (digits, grouping commas, a decimal part), one word
 * with no space (a page id, a commit, a kernel), a transform's button label or a side's name, or any text (the host's
 * reason, a page size). Numeric arguments are numbers only, so a sentence a template does not give
 * fails the check.
 */
const KINDS = {
  n: "\\d[\\d,]*(?:\\.\\d+)?",
  w: "\\S+",
  l: `(?:${[...Object.values(TRANSFORM_LABELS), SIDE_NAMES.fcvm, SIDE_NAMES.kitesurf].join("|")})`,
  t: "[^\\s]+(?: [^\\s]+)*",
} as const;
type Kind = keyof typeof KINDS;
const esc = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
/** A template as a pattern, each argument of its kind. */
function pattern(fn: (...a: string[]) => string, kinds: Kind[]): RegExp {
  const marks = kinds.map((_, i) => `\u0000${i}\u0000`);
  let out = esc(fn(...marks));
  kinds.forEach((k, i) => (out = out.replace(esc(marks[i]!), `(${KINDS[k]})`)));
  return new RegExp(`^${out}$`);
}

const LITERALS: string[] = [
  TITLE,
  SWITCH,
  LANDING,
  LANDING_PHONE,
  SIDE_NAMES.fcvm,
  SIDE_NAMES.kitesurf,
  KITESURF_HEADER,
  SETUP,
  KEY_FCVM,
  KEY_KITESURF,
  WAITING,
  JUST_CHANGED,
  UNREACHABLE,
  NO_VIDEO_TILE,
  CHECK_TILE,
  SOONER_ON,
  IN_FLIGHT,
  ADDING,
  CPU_PER_RENDER,
  RENDERS_A_SECOND,
  CURVE_CAPTION,
  LEGEND_TIME,
  LEGEND_STRIP,
  ZOOM_VM,
  ZOOM_RENDER,
  ZOOM_RESTORED,
  ZOOM_DRAWN,
  ZOOM_TOTAL,
  ZOOM_FCVM,
  ZOOM_KITESURF,
  ZOOM_CLOSE,
  PLACEHOLDER,
  ADD,
  CLEAR,
  GROUP_BOTH,
  GROUP_CHROMIUM,
  ...Object.values(TRANSFORM_LABELS),
  SETUP_RELEASE,
  FAST,
  ...FAST_ITEMS,
  linkedText(FAST_GAIN),
  WHAT_IS,
  WHAT_IS_2,
  WHAT_IS_3,
  WHAT_IS_OVERLAY,
  RECORDED_RUNS,
  linkedText(NOT_LIVE),
  NOT_LIVE.link,
  TABLE_CAPTION,
  NO_RECORDED_RUN,
  linkedText(HOSTED_LINE),
  linkedText(BUILD_LINE),
  BUILD_LINE.link,
  NOT_IN_TEXT.oneOfEachPage,
  NOT_IN_TEXT.failedRow,
  NOT_IN_TEXT.justNow,
  NOT_IN_TEXT.noHost,
  NOT_IN_TEXT.connecting,
  NOT_IN_TEXT.cannotReachFleet,
  NOT_IN_TEXT.curveWaiting,
  NOT_IN_TEXT.noPages,
];

const TEMPLATES: RegExp[] = [
  pattern(fcvmHeader, ["n"]),
  pattern(notApplied, ["l"]),
  pattern(tileName, ["w"]),
  pattern(tileAria, ["w"]),
  pattern(vmCount, ["n"]),
  pattern(zoomIn, ["w", "l"]),
  pattern(zoomOther, ["l"]),
  pattern(renderCount, ["n"]),
  pattern(msText, ["n"]),
  pattern(NOT_IN_TEXT.renderingFor, ["n"]),
  pattern(failedCount, ["n"]),
  pattern(stoppedFor, ["n"]),
  pattern(unsupported, ["t"]),
  pattern(live, ["n"]),
  pattern(ofPages, ["n"]),
  pattern(limitFound, ["n"]),
  pattern(holdingAt, ["n"]),
  pattern(backedOffTime, ["n", "n"]),
  pattern(backedOffCpus, ["n"]),
  pattern(holdLine, ["n", "n", "n"]),
  pattern(microVms, ["n"]),
  pattern(engines, ["n"]),
  pattern(failedLine, ["n", "n", "n", "n"]),
  pattern(legendFilled, ["n"]),
  pattern(notShown, ["t"]),
  pattern(oneChangeEvery, ["n"]),
  pattern(lockedNote, ["n", "n"]),
  pattern(setupVcpu, ["n"]),
  pattern(setupMem, ["n"]),
  pattern(setupPageSize, ["t"]),
  pattern(setupOneSnapshot, ["n"]),
  pattern(setupKernel, ["w"]),
  pattern(setupFcvm, ["w"]),
  pattern(setupCommit, ["w"]),
  pattern(setupWorkerd, ["w"]),
  /^\d[\d,]* engines?$/,
  pattern(setupReplay, ["w"]),
  pattern(setupWarmed, ["n"]),
  pattern(setupRecycled, ["n"]),
  pattern(setupInFlight, ["n"]),
  pattern(setupPinned, ["n"]),
  pattern(whatIs1, ["n"]),
  pattern(whatIs4, ["n", "n"]),
  pattern(tableSub, ["w", "w", "w", "w"]),
  pattern(ofCount, ["n", "n"]),
  /^\d+ (?:s|min|h) ago$/,
  // The band: its text, its transform, or both, then the time left.
  new RegExp(`^On every page: (?:".+" · )?(?:${KINDS.l} · )?\\d+ s left$`),
];

/** A bare value the page shows beside a label: a number with or without a unit, a clock. */
const BARE_VALUE = /^(?:\d[\d,]*(?:\.\d+)?(?: (?:ms|s))?|\d+:\d\d)$/;

/**
 * Whether `s` (trimmed) is one of the mode's strings: a literal, a template filled in with
 * arguments of their kinds, or a bare value. Data the page shows as it came (an instance type in
 * the Setup list, the host's withheld reason) is checked by its caller, not here.
 */
export function isPageText(s: string): boolean {
  const t = s.trim();
  if (t === "") return true;
  return LITERALS.includes(t) || BARE_VALUE.test(t) || TEMPLATES.some((r) => r.test(t));
}
