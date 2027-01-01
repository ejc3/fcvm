// The line beside each page's title and what its "What is this?" control adds. One source for
// the five pages (wall, phones, potato, windows, minecraft); the views carry the result and
// one component draws it.

import { EC2_COMPARISON } from "./flags.ts";

export type LandingPage = "wall" | "phones" | "potato" | "windows" | "minecraft";

export const SHARED_LINE = "fcvm starts virtual machines from saved snapshots instead of booting them.";

/** What the Wall's two halves are, for its panel and About; the halves' own labels say it on the picture. */
const HALVES = "About half are restored by fcvm; the rest are EC2 GPUs started normally.";
/** The same while the view lists a Lambda tile: the AWS half is no longer EC2 alone. */
const HALVES_LAMBDA = "About half are restored by fcvm; the rest are started on AWS the usual way.";

const LINES: Record<LandingPage, string> = {
  wall: "Each square is a virtual machine with its own NVIDIA GPU.",
  phones: "Each phone is an Android emulator in its own virtual machine, drawing on its own NVIDIA GPU.",
  potato: "Each player is a virtual machine. After it throws, it is saved as a snapshot and stopped, and must be restored before the ball comes round.",
  windows: "Each tile is a Windows desktop in its own virtual machine, restored from one snapshot.",
  minecraft: "Each tile is a Minecraft server in its own virtual machine, restored from one snapshot with its world loaded.",
};

/** The Wall's sentence in the same place while it compares the two halves. */
const COMPARE = "Press Restart all and compare how long each side takes to come back.";

/** What the Minecraft page draws from the servers' data, and what it fills in. */
export const MC_DRAWN_NOTE = "The 3D view is drawn from the blocks each server sends, down to a little below the ground; where a server sends only the top one of each column, the rest is filled in.";

/** The panel's sentences after the shared line. Only what the line and the labelled controls on the page do not say. */
const ADDED: Record<LandingPage, string[]> = {
  wall: ["Press Restart all to see how long the GPUs take to come back."],
  phones: ["Together they draw one scene. Open a phone to see how long its restore took, or take it over for a short time."],
  potato: ["The hold gets a tenth shorter each lap, until a player is still waking when the ball arrives."],
  windows: ["Click a tile to reset it, or take one over for a fixed set of actions."],
  minecraft: ["Fork copies a running server's world into the next server on its host. A Java Edition client can join one: Join has the address.", MC_DRAWN_NOTE, "With more servers than fit as tiles, each square is one server's world from above, read about once a minute."],
};

/** What a legend entry draws: a tile in a phase (with the ball when it holds it), or one of the Hold card's marks. */
export type LegendMark =
  | { kind: "tile"; phase: "awake" | "sleeping" | "asleep" | "waking"; wake?: number; holder?: boolean };

export interface LegendEntry {
  key: string;
  mark: LegendMark;
  /** One or two words, drawn under the mark; null for a mark the picture already says. */
  label: string | null;
  /** Spoken in place of a missing label. */
  sr?: string;
  /** A second, smaller line, only where a visitor cannot see the meaning. */
  detail?: string;
}

/** The Potato legend: a strip cut from the ring, in the order the ball meets the players. */
export const POTATO_LEGEND_TITLE = "Legend";
export const POTATO_STRIP: readonly LegendEntry[] = [
  { key: "asleep-done", mark: { kind: "tile", phase: "asleep" }, label: "asleep", detail: "saved as a snapshot; uses no CPU" },
  { key: "sleeping", mark: { kind: "tile", phase: "sleeping" }, label: "going to sleep" },
  { key: "holder", mark: { kind: "tile", phase: "awake", holder: true }, label: null, sr: "has the ball" },
  { key: "awake", mark: { kind: "tile", phase: "awake" }, label: "awake" },
  { key: "waking", mark: { kind: "tile", phase: "waking", wake: 0.6 }, label: "waking" },
  { key: "asleep-next", mark: { kind: "tile", phase: "asleep" }, label: "asleep" },
];
export const POTATO_CATCH_NOTE = "Colour steps on each catch: proof its memory survived.";

export interface LandingView {
  page: LandingPage;
  /** Beside the title, always visible. */
  line: string;
  /** The "What is this?" control's label. */
  button: string;
  shared: string;
  /** Sentences the panel adds after the page's line. */
  added: string[];
  legend: { title: string; strip: readonly LegendEntry[]; catchNote: string } | null;
}

export function landingView(page: LandingPage, opts: { lambda?: boolean; comparison?: boolean } = {}): LandingView {
  const comparison = opts.comparison ?? EC2_COMPARISON;
  return {
    page,
    line: LINES[page],
    button: "What is this?",
    shared: SHARED_LINE,
    added: page === "wall" && comparison ? [opts.lambda === true ? HALVES_LAMBDA : HALVES, COMPARE] : ADDED[page],
    legend: page === "potato" ? { title: POTATO_LEGEND_TITLE, strip: POTATO_STRIP, catchNote: POTATO_CATCH_NOTE } : null,
  };
}

/** The panel's paragraphs in order: the shared line, the page's line, the added sentences. */
export function landingPanelText(v: LandingView): string[] {
  return [v.shared, v.line, ...v.added];
}
