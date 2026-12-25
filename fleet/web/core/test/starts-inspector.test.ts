import { describe, expect, it } from "vitest";
import { advancePlayout, buildHudSnapshot, createStartsState, ingestStreamFrame, pinSpecificReceipt, pinTileSelection, rebaseStartsClock, type StartsEngineState } from "../starts.ts";
import { REC_FLAG_VERIFIED_MAC, type VmRecord } from "../starts-proto.ts";

// The VM panel stays on the VM that was clicked, and says whether the flap has had another since.

const HOST_A = "ws://host-a.test/starts/v1";
const HOST_B = "ws://host-b.test/starts/v1";

function record(vmSeq: number): VmRecord {
  return { tile: 7, r: 1, g: 2, b: 3, glyph: 65, hostIdx: 0, flags: REC_FLAG_VERIFIED_MAC, vmSeq, gen: 1, tStartDu: 0, dReadyUs: 35_000, dPingUs: 0, dPongUs: 250, dGoneUs: 100, macTag: 1, nonceLo: 1 };
}

let seq = 0;
/** VM `vmSeq` of the host at `origin` flips flap 7 at `atMs` of the board's clock. */
function flip(state: StartsEngineState, vmSeq: number, atMs: number, origin = HOST_A): void {
  state.auditOrigin = origin;
  ingestStreamFrame(state, { kind: "tick", mode: "show", flags: 0, seq: (seq += 1), baseUs: atMs * 1000, records: [record(vmSeq)] });
  advancePlayout(state, atMs + 1000);
}

function view(state: StartsEngineState) {
  const hud = buildHudSnapshot(state) as unknown as { selectedReceipt: { vmSeq: number } | null; selectedIsLatest?: boolean; newerVmSeq?: number | null };
  return { shown: hud.selectedReceipt?.vmSeq, latest: hud.selectedIsLatest, newer: hud.newerVmSeq };
}

describe("the VM panel", () => {
  it("stays on the clicked VM, and offers the latest once the flap has flipped again", () => {
    const state = createStartsState();
    flip(state, 100, 1_000);
    pinTileSelection(state, 7);
    expect(view(state)).toEqual({ shown: 100, latest: true, newer: null });
    flip(state, 101, 2_000);
    expect(view(state)).toEqual({ shown: 100, latest: false, newer: 101 });
    pinTileSelection(state, 7);
    expect(view(state)).toEqual({ shown: 101, latest: true, newer: null });
  });

  it("stays on the first VM of a flap that had none when it was selected", () => {
    const state = createStartsState();
    pinTileSelection(state, 7);
    expect(view(state)).toEqual({ shown: undefined, latest: false, newer: null });
    flip(state, 100, 1_000);
    flip(state, 101, 2_000);
    expect(view(state)).toEqual({ shown: 100, latest: false, newer: 101 });
  });

  it("counts another host's VM as another even with the same number", () => {
    const state = createStartsState();
    flip(state, 100, 1_000);
    pinTileSelection(state, 7);
    flip(state, 100, 2_000, HOST_B);
    expect(view(state)).toEqual({ shown: 100, latest: false, newer: 100 });
  });

  it("offers the latest after a hand-over to a host whose clock is behind", () => {
    const state = createStartsState();
    flip(state, 100, 100_000);
    pinTileSelection(state, 7);
    rebaseStartsClock(state);
    flip(state, 5, 2_000, HOST_B);
    expect(view(state)).toEqual({ shown: 100, latest: false, newer: 5 });
  });

  it("does not call an older VM newer than the one shown", () => {
    const state = createStartsState();
    flip(state, 100, 1_000);
    const first = state.tiles[7]!.lastReceipt!;
    flip(state, 101, 2_000);
    pinSpecificReceipt(state, first);
    expect(view(state)).toEqual({ shown: 100, latest: false, newer: 101 });
    pinSpecificReceipt(state, state.tiles[7]!.lastReceipt!);
    state.tiles[7]!.lastReceipt = first;
    expect(view(state)).toEqual({ shown: 101, latest: false, newer: null });
  });

  it("keeps the shown VM's lineage with it when the flap moves on", () => {
    const state = createStartsState();
    state.auditOrigin = HOST_A;
    flip(state, 100, 1_000);
    state.lineages.set(7, { tile: 7, gen: 1 } as never);
    pinTileSelection(state, 7);
    flip(state, 101, 2_000);
    state.lineages.set(7, { tile: 7, gen: 2 } as never);
    expect(buildHudSnapshot(state).selectedLineage).toEqual({ tile: 7, gen: 1 });
    // A receipt whose flap has moved on, with no lineage saved for it, is given none.
    const state2 = createStartsState();
    state2.auditOrigin = HOST_A;
    flip(state2, 100, 1_000);
    pinTileSelection(state2, 7);
    flip(state2, 101, 2_000);
    state2.lineages.set(7, { tile: 7, gen: 2 } as never);
    expect(buildHudSnapshot(state2).selectedLineage).toBeNull();
  });
});
