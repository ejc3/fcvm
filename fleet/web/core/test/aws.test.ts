// The Wall with no AWS half (no EC2 or Lambda tile and no `layout.ec2`): fcvm's GPUs alone, and
// nothing on the page names the comparison. core/flags.ts switches off the text written into it.

import { describe, expect, it } from "vitest";
import { hasAwsHalf } from "../aws.ts";
import { wallExplainer, EXPLAINERS } from "../explainer.ts";
import { EC2_COMPARISON } from "../flags.ts";
import { landingPanelText, landingView } from "../landing.ts";
import { parseServerMsg, type FleetState, type RelaunchAll } from "../protocol.ts";
import { initialState, reduce } from "../store.ts";
import { wallView } from "../view.ts";
import { EPOCH, fleetSplit, snapshotText } from "./fixtures.ts";

const NAMES = /EC2|AWS|Lambda|faster|both sides|left|right/;

const view = (st: FleetState, now = EPOCH) => {
  let s = reduce(initialState(), { type: "socket", status: "open", at: EPOCH });
  s = reduce(s, { type: "message", text: snapshotText(1, st), at: EPOCH });
  return wallView({ state: s, now, dpr: 1, mosaicArea: { x: 0, y: 0, w: 1600, h: 930 }, phone: false, canDecode: true });
};

/** Scores and a race kept from when the fleet had EC2 GPUs. */
const HISTORY = {
  fcvm: { median_ms: 3000, last_ms: 2900, races: 12, measured_on: 8, last_capacity_wait_ms: 0 },
  ec2: { median_ms: 50_000, last_ms: 49_000, races: 12, measured_on: 7, last_capacity_wait_ms: 21_000 },
};

/** A restart of eight fcvm GPUs and no other: the coordinator calls the empty half done at its start. */
function restart(start: number, over: Partial<RelaunchAll> = {}): RelaunchAll {
  return {
    started_at: start, by: "v-3",
    fcvm_done_at: null, ec2_done_at: start,
    fcvm_pending: 8, ec2_pending: 0,
    fcvm_gpus: 8, ec2_gpus: 0,
    ec2_capacity_wait_ms: 0, ec2_waiting_since: null,
    fcvm_ms: null, ec2_ms: null,
    ...over,
  };
}

const asleep = (st: FleetState): FleetState => {
  st.fleet.power = { state: "asleep", asleep_since: EPOCH - 5000, woke_at: null, last_arrival_at: null, sleep_without_arrival_at: null, hosts: [], last_wake: null, wakes: [] };
  return st;
};

describe("whether there is an AWS half", () => {
  it("is read from the live state: an AWS tile or the coordinator's rectangle for that half", () => {
    expect(hasAwsHalf(fleetSplit(8, 0, 1), false)).toBe(false);
    expect(hasAwsHalf(fleetSplit(8, 7, 1), false)).toBe(true);
    const wire = fleetSplit(8, 0, 1);
    const msg = parseServerMsg(snapshotText(1, { ...wire, layout: { generation: 1, from_frame: 0, ec2: { x: 0.5, y: 0, w: 0.5, h: 1 } } } as unknown as FleetState));
    expect(msg.type === "snapshot" && hasAwsHalf(msg.state, false)).toBe(true);
    const none = parseServerMsg(snapshotText(1, { ...wire, layout: { generation: 1, from_frame: 0, ec2: null } } as unknown as FleetState));
    expect(none.type === "snapshot" && hasAwsHalf(none.state, false)).toBe(false);
  });

  it("while asleep, when nothing is placed, is what the switch says", () => {
    expect(hasAwsHalf(asleep(fleetSplit(0, 0, 1)), true)).toBe(true);
    expect(hasAwsHalf(asleep(fleetSplit(0, 0, 1)), false)).toBe(false);
    expect(EC2_COMPARISON).toBe(false);
  });
});

describe("the Wall with fcvm's GPUs alone", () => {
  it("has no side tags, half line, empty-side label or EC2 row, and the picture takes the width", () => {
    const v = view(fleetSplit(8, 0, 1, { scoreboard: HISTORY }));
    expect(v.labels).toEqual({ sides: [], empty: null });
    expect(v.layout!.halfLineX).toBeNull();
    expect(v.layout!.split).toBe(1);
    expect(v.score!.ec2).toBeNull();
    expect(v.score!.lambda).toBeNull();
    expect(v.score!.countdown.note).not.toMatch(NAMES);
    expect(v.gridLabel).toBe("The image, 8 squares. Arrow keys move between squares, Enter opens one.");
    expect(v.lastRace).toBe("Last restart: fcvm back in 2.9 s");
  });

  it("asleep, keeps what earlier races timed on EC2 out of the last race", () => {
    const v = view(asleep(fleetSplit(0, 0, 1, { scoreboard: HISTORY })));
    expect(v.labels).toEqual({ sides: [], empty: null });
    expect(v.lastRace).toMatch(/^Last restart: fcvm back in 2\.9 s( · measured .*)?$/);
  });

  it("times a restart on fcvm's GPUs: one clock, then fcvm's own time and no ratio", () => {
    const start = EPOCH + 10_000;
    const st = fleetSplit(8, 0, 1, { scoreboard: HISTORY, relaunch_all: restart(start) });
    for (const t of st.tiles) {
      t.phase = "restoring";
      t.last_relaunch = { clicked_at: start, first_frame_at: null, phases: {} };
    }
    // Two rows of four, as the coordinator lays out a host's eight GPUs.
    st.tiles.forEach((t, i) => (t.rect = { x: (i % 4) / 4, y: i < 4 ? 0 : 0.5, w: 0.25, h: 0.5 }));
    const mid = view(st, start + 1500);
    expect(mid.race!.clocks.map((c) => c.half)).toEqual(["fcvm"]);
    expect(mid.score!.ec2).toBeNull();
    // The large clock sits on the line between two rows, clear of each tile's own clock.
    const card = mid.race!.clocks[0]!;
    const rows = new Set(mid.tiles.map((t) => t.box!.y));
    expect(rows.size).toBeGreaterThan(1);
    expect([...rows].some((y) => Math.abs(y - card.y) < 1)).toBe(true);
    for (const t of mid.tiles) expect(Math.abs(t.box!.y + t.box!.h / 2 - card.y)).toBeGreaterThan(card.height / 2);

    const done = fleetSplit(8, 0, 1, { scoreboard: HISTORY, relaunch_all: restart(start, { fcvm_done_at: start + 2800, fcvm_pending: 0, fcvm_ms: 2800 }) });
    for (const t of done.tiles) t.last_relaunch = { clicked_at: start, first_frame_at: start + 2800, phases: {} };
    const after = view(done, start + 3000);
    expect(after.race!.end).toBe("fcvm back in 2.8 s");
    expect(after.score!.announce).toContain("fcvm: all 8 GPUs streaming again 2.8 s after the restart.");
    expect(JSON.stringify([after.race, after.score, after.labels])).not.toMatch(/EC2|AWS|Lambda|faster/);
  });
});

describe("the text written into the page while the switch is off", () => {
  it("says nothing of EC2, AWS or Lambda beyond where the fcvm VMs run", () => {
    expect(landingPanelText(landingView("wall")).join(" ")).not.toMatch(NAMES);
    const card = [...EXPLAINERS.wall.body, ...EXPLAINERS.wall.list].join(" ");
    expect(card.replace("bare-metal EC2", "")).not.toMatch(/EC2|AWS|Lambda|Left:|Right:|each half/);
  });

  it("comes back with the switch", () => {
    expect(landingPanelText(landingView("wall", { comparison: true })).join(" ")).toContain("EC2");
    expect(wallExplainer(true).body.join(" ")).toContain("EC2 machines");
  });
});
