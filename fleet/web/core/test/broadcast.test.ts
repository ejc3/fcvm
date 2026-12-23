import { describe, expect, it } from "vitest";
import {
  addHistory,
  FrameMatcher,
  currentFrame,
  inputScene,
  memoUntilFailure,
  broadcastShown,
  broadcastToggle,
  broadcastNote,
  BROADCAST_UNAVAILABLE_AFTER,
  failedStatus,
  frameWallMs,
  HISTORY_MS,
  SHOWN_ADVANCE_MAX_MS,
  snapshotAt,
  tokenUsed,
  watchesBroadcast,
  type HistoryEntry,
} from "../broadcast.ts";
import { serverNow } from "../clock.ts";
import { readFileSync } from "node:fs";
import { admitMessage, frameSocketUrl, sameStreamAtAnyHeight } from "../net.ts";
import { seatMessage } from "../protocol.ts";
import type { Admission, FleetState } from "../protocol.ts";
import { initialState, reduce, type ClientState } from "../store.ts";
import { streamModeLabel, wallView } from "../view.ts";
import { EPOCH, fleet, snapshotText } from "./fixtures.ts";

const PLAYBACK = "https://playback.example/channel.m3u8?token=jwt";

function admission(over: Partial<Admission> = {}): Admission {
  return {
    seat: "ticket-1",
    locked: false,
    reason: null,
    direct: { value: "v1.9999999999.v-1.mac", expires_at: 9_999_999_999_000 },
    broadcast: { value: PLAYBACK, expires_at: 9_999_999_999_000 },
    seat_free: false,
    movable: false,
    capacity: 500,
    verify: false,
    ...over,
  };
}

const LATE: Partial<Admission> = {
  seat: null,
  locked: true,
  reason: "All 500 places for live video are taken.",
  direct: null,
};

function msg(s: ClientState, m: unknown, at = EPOCH): ClientState {
  return reduce(s, { type: "message", text: JSON.stringify(m), at });
}

/** A connection that got `adm`, then snapshots v1..vN, each `stepMs` apart. */
function withSnapshots(adm: Admission, states: FleetState[], stepMs = 1000): ClientState {
  let s = reduce(initialState(), { type: "socket", status: "open", at: EPOCH });
  s = reduce(s, { type: "family", family: "v6", probeMs: 100, via: "race" });
  s = msg(s, { type: "admission", ...adm });
  states.forEach((st, i) => {
    s = reduce(s, { type: "message", text: snapshotText(i + 1, st), at: EPOCH + i * stepMs });
  });
  return s;
}

function entry(at: number, version: number): HistoryEntry {
  return { at, version, state: fleet() };
}

describe("the snapshot history", () => {
  it("keeps HISTORY_MS of snapshots, newest versions only", () => {
    let h: HistoryEntry[] = [];
    h = addHistory(h, entry(0, 1));
    h = addHistory(h, entry(1000, 2));
    h = addHistory(h, entry(HISTORY_MS + 500, 3));
    expect(h.map((x) => x.version)).toEqual([2, 3]);
    // An older or repeated version replaces nothing newer.
    h = addHistory(h, entry(HISTORY_MS + 600, 2));
    expect(h.map((x) => x.version)).toEqual([2]);
  });

  it("names the snapshot in effect at a frame's wall time", () => {
    const h = [entry(1000, 1), entry(2000, 2), entry(3000, 3)];
    expect(snapshotAt(h, 2500)?.version).toBe(2);
    expect(snapshotAt(h, 3000)?.version).toBe(3);
    // Before the oldest kept: the oldest.
    expect(snapshotAt(h, 10)?.version).toBe(1);
    expect(snapshotAt([], 10)).toBeNull();
  });

  it("is kept only when there is a broadcast", () => {
    const states = [fleet(), fleet(), fleet()];
    expect(withSnapshots(admission(), states).history.map((h) => h.version)).toEqual([1, 2, 3]);
    expect(withSnapshots(admission({ broadcast: null }), states).history).toEqual([]);
  });
});

describe("the frame on screen", () => {
  it("advances with the time since it was presented, up to a stall's limit", () => {
    const f = { t: 100, e: EPOCH, at: 5000 };
    expect(frameWallMs(f, 5000)).toBe(EPOCH + 100_000);
    expect(frameWallMs(f, 5100)).toBe(EPOCH + 100_100);
    expect(frameWallMs(f, 9000)).toBe(EPOCH + 100_000 + SHOWN_ADVANCE_MAX_MS);
  });

  it("draws the overlay from the state that was current when the shown frame was drawn", () => {
    // Three snapshots a second apart; the second has a tile dark that the third has back.
    const a = fleet();
    const b = fleet();
    b.tiles[0] = { ...b.tiles[0]!, phase: "restoring" };
    const c = fleet();
    const s = withSnapshots(admission(LATE), [a, b, c]);
    // The frame on screen was drawn 1.5 s after the first snapshot: the second is in effect.
    const local = EPOCH + 2500;
    const wall = serverNow(s.clock, EPOCH) + 1500;
    const frame = { t: (wall - EPOCH) / 1000, e: EPOCH, at: local };
    const { state, now } = broadcastShown(s, frame, local);
    expect(state.version).toBe(2);
    expect(state.accepted!.tiles[0]!.phase).toBe("restoring");
    expect(state.shownLayout!.tiles[0]!.phase).toBe("restoring");
    // "Now" for the overlay is the frame's own time.
    expect(serverNow(s.clock, now)).toBeCloseTo(wall, 6);
    // The live state is untouched.
    expect(s.accepted!.tiles[0]!.phase).not.toBe("restoring");
  });

  it("is the live state until a frame has been presented", () => {
    const s = withSnapshots(admission(LATE), [fleet()]);
    expect(broadcastShown(s, null, EPOCH + 10)).toEqual({ state: s, now: EPOCH + 10, entry: null });
  });
});

describe("who watches the broadcast", () => {
  it("is forced for a late viewer, chosen by a seated one, impossible without a broadcast", () => {
    const late = withSnapshots(admission(LATE), [fleet()]);
    expect(watchesBroadcast(late)).toBe(true);
    expect(watchesBroadcast({ ...late, ui: { ...late.ui, mode: "direct" } })).toBe(true);
    const seated = withSnapshots(admission(), [fleet()]);
    expect(watchesBroadcast(seated)).toBe(false);
    expect(watchesBroadcast({ ...seated, ui: { ...seated.ui, mode: "broadcast" } })).toBe(true);
    const none = withSnapshots(admission({ broadcast: null }), [fleet()]);
    expect(watchesBroadcast({ ...none, ui: { ...none.ui, mode: "broadcast" } })).toBe(false);
  });

  it("shows the switch locked on, with its reason, to a late viewer", () => {
    const t = broadcastToggle(withSnapshots(admission(LATE), [fleet()]))!;
    expect(t).toMatchObject({ on: true, disabled: true });
    // The coordinator's reason names no broadcast (modes without one share it): the wall says what it shows.
    expect(t.note).toBe("All 500 places for live video are taken. You are watching the broadcast.");
    const free = broadcastToggle(withSnapshots(admission({ ...LATE, seat_free: true }), [fleet()]))!;
    expect(free.note).toContain("reload the page");
    const seated = broadcastToggle(withSnapshots(admission(), [fleet()]))!;
    expect(seated).toMatchObject({ on: false, disabled: false });
    expect(broadcastToggle(withSnapshots(admission({ broadcast: null }), [fleet()]))).toBeNull();
  });
});

function view(s: ClientState) {
  return wallView({ state: s, now: EPOCH, dpr: 1, mosaicArea: { x: 0, y: 0, w: 1600, h: 930 }, canDecode: true, phone: false });
}

describe("the page in broadcast mode", () => {
  it("opens no direct stream for a late viewer, whatever its mode says, and plays the broadcast", () => {
    const late = withSnapshots(admission(LATE), [fleet()]);
    for (const mode of ["direct", "aggregated", "broadcast"] as const) {
      const v = view({ ...late, ui: { ...late.ui, mode } });
      expect(v.plan.direct).toEqual([]);
      expect(v.plan.aggregated).toEqual([]);
      expect(v.plan.suspended).toBe(true);
      expect(v.broadcast?.url).toBe(PLAYBACK);
      expect(v.ownButton).toBeNull();
      expect(v.play!.broadcast).toMatchObject({ on: true, disabled: true });
      expect(v.play!.streams.disabled).toBe(true);
    }
  });

  it("keeps the scene's inputs", () => {
    const late = withSnapshots(admission(LATE), [fleet()]);
    const v = view(late);
    expect(v.play!.word.label).not.toBe("");
    expect(v.play!.light.label).not.toBe("");
    expect(v.play!.disabled).toBe(false);
  });

  it("opens a VM for a late viewer from the broadcast alone, and says so", () => {
    const late = withSnapshots(admission(LATE), [fleet()]);
    const id = late.accepted!.tiles[0]!.id;
    const v = view({ ...late, ui: { ...late.ui, focusId: id } });
    expect(v.focus?.id).toBe(id);
    expect(v.focus!.broadcastNote).toContain("Direct streams are full");
    expect(v.focus!.streamTag).toBe("the broadcast");
    expect(v.zoom?.focus?.id).toBe(id);
    expect(v.plan.zoom).toMatchObject({ overBroadcast: true, source: null });
    expect(v.plan.direct).toEqual([]);
    expect(v.plan.suspended).toBe(true);
    expect(v.broadcast?.url).toBe(PLAYBACK);
  });

  it("opens a VM for a seated viewer over the broadcast with that VM's own stream, and only that one", () => {
    const seated = withSnapshots(admission(), [fleet()]);
    const ui = { ...seated.ui, mode: "broadcast" as const };
    const closed = view({ ...seated, ui });
    expect(closed.plan.direct).toEqual([]);
    expect(closed.plan.suspended).toBe(true);
    const id = seated.accepted!.tiles[0]!.id;
    const v = view({ ...seated, ui: { ...ui, focusId: id } });
    expect(v.broadcast?.url).toBe(PLAYBACK);
    expect(v.plan.direct.map((d) => d.id)).toEqual([`d:${id}`]);
    expect(v.plan.direct[0]!.admit).toBe("v1.9999999999.v-1.mac");
    expect(v.plan.suspended).toBe(false);
    expect(v.plan.zoom).toMatchObject({ overBroadcast: true, source: { id: `d:${id}` } });
    expect(v.plan.zoom!.source!.box).toEqual(v.plan.zoom!.box);
    expect(v.focus!.broadcastNote).toBeNull();
    expect(v.focus!.streamTag).toBe("the broadcast, until its own stream arrives");
  });

  it("gives a seated viewer's direct streams its token", () => {
    const seated = withSnapshots(admission(), [fleet()]);
    const v = view({ ...seated, ui: { ...seated.ui, mode: "direct" } });
    expect(v.plan.direct.length).toBeGreaterThan(0);
    for (const d of v.plan.direct) {
      expect(d.admit).toBe("v1.9999999999.v-1.mac");
      expect(d.url).not.toContain("admit");
    }
    expect(v.broadcast).toBeNull();
    expect(v.play!.broadcast).toMatchObject({ on: false, disabled: false });
  });
});

describe("frame URLs and the direct token", () => {
  it("keeps the token out of the URL and sends it as the first message", () => {
    const a = frameSocketUrl("wss://slot-1.example/frames", 270, "std");
    expect(a).toBe("wss://slot-1.example/frames?h=270");
    expect(sameStreamAtAnyHeight(a, frameSocketUrl(a, 360, "std"))).toBe(true);
    expect(JSON.parse(admitMessage("tok-1"))).toEqual({ admit: "tok-1" });
  });

  it("has every socket send its token before anything else", () => {
    // The app glue opens the sockets; a renderer or coordinator reads only the first message.
    const worker = readFileSync(new URL("../../app/_wall/frames.worker.ts", import.meta.url), "utf8");
    const open = worker.slice(worker.indexOf("ws.onopen = () => {"));
    expect(open.indexOf("ws.send(admitMessage(this.admit))")).toBeGreaterThan(0);
    expect(open.indexOf("ws.send(admitMessage(this.admit))")).toBeLessThan(open.indexOf("this.syncHeight()"));
    const client = readFileSync(new URL("../../app/_wall/wall-client.ts", import.meta.url), "utf8");
    const live = client.slice(client.indexOf("const ws = new WebSocket(this.url);"));
    expect(live.indexOf("ws.send(seatMessage(savedSeat(), this.opened, this.browser, this.waits))")).toBeGreaterThan(0);
    expect(live.indexOf("ws.send(seatMessage(savedSeat(), this.opened, this.browser, this.waits))")).toBeLessThan(live.indexOf("ws.send(", live.indexOf("seatMessage") + 1));
    expect(client).not.toContain("seat=");
  });

  it("makes the browser's id in the one step IndexedDB runs once for all tabs", () => {
    // Two tabs opened together: a read and then a write (localStorage) gave each its own id.
    const client = readFileSync(new URL("../../app/_wall/wall-client.ts", import.meta.url), "utf8");
    const body = client.slice(client.indexOf("function browserId("), client.indexOf("\n}\n", client.indexOf("function browserId(")));
    expect(body.match(/newId\(\)/g)).toHaveLength(1);
    expect(body).toMatch(/onupgradeneeded = \(\) => [^;]*newId\(\)/);
    expect(body).not.toContain("localStorage");
  });

  it("sends the seat ticket as the first /live message, and whether the page connected before", () => {
    expect(JSON.parse(seatMessage("t-1", false, "b-1", true))).toEqual({ type: "seat", ticket: "t-1", returning: false, browser: "b-1", waits: true, patches: true });
    expect(JSON.parse(seatMessage(null, true, null, false))).toEqual({ type: "seat", ticket: null, returning: true, browser: null, waits: false, patches: true });
  });
});

describe("the broadcast's own state on the page", () => {
  const media = { base: "/media", meta: null };
  function asleepThenAwake(s: ClientState): ClientState {
    // The recording went on while the fleet slept; the snapshot now says awake.
    return { ...s, ui: { ...s.ui, reelOn: true } };
  }

  it("lets the recording go once the broadcast presents a frame", () => {
    const late = asleepThenAwake(withSnapshots(admission(LATE), [fleet()]));
    const waiting = wallView({ state: late, now: EPOCH, dpr: 1, mosaicArea: { x: 0, y: 0, w: 1600, h: 930 }, canDecode: true, phone: false, media });
    expect(waiting.reel?.leaving).toBe(false);
    expect(waiting.live).toBe(false);
    const playing = wallView({
      state: late,
      now: EPOCH,
      dpr: 1,
      mosaicArea: { x: 0, y: 0, w: 1600, h: 930 },
      canDecode: true,
      phone: false,
      media,
      broadcastLatencyMs: 1800,
    });
    expect(playing.reel?.leaving).toBe(true);
    expect(playing.live).toBe(true);
  });

  it("tells the player the page is paused", () => {
    const late = withSnapshots(admission(LATE), [fleet()]);
    expect(view(late).broadcast?.paused).toBe(false);
    expect(view({ ...late, ui: { ...late.ui, paused: true } }).broadcast?.paused).toBe(true);
  });
});

describe("matching presented frames to their SEI", () => {
  it("matches in either order: the SEI first, or the frame first", () => {
    const m = new FrameMatcher();
    // SEI first, then the frame.
    expect(m.sei(1000, { t: 10, e: EPOCH })).toEqual([]);
    expect(m.presented(1000, 5)).toEqual({ t: 10, e: EPOCH, at: 5 });
    // The frame first, then its SEI.
    expect(m.presented(1033, 6)).toBeNull();
    expect(m.sei(1033, { t: 10.033, e: EPOCH })).toEqual([{ t: 10.033, e: EPOCH, at: 6 }]);
  });

  it("forgets a frame whose SEI never comes", () => {
    const m = new FrameMatcher();
    for (let i = 0; i < 1000; i++) m.presented(i * 33, i);
    expect(m.pendingCount()).toBeLessThanOrEqual(FrameMatcher.PENDING_KEPT);
  });
});

describe("a frozen picture keeps its overlay", () => {
  it("draws the pinned snapshot when the history no longer holds the shown frame's", () => {
    const a = fleet();
    const b = fleet();
    b.tiles[0] = { ...b.tiles[0]!, phase: "restoring" };
    // The shown frame was drawn under a; a then left the history (paused past HISTORY_MS),
    // and only b is kept.
    let s = withSnapshots(admission(LATE), [a]);
    const frame = { t: (serverNow(s.clock, EPOCH) - EPOCH) / 1000, e: EPOCH, at: EPOCH };
    const first = broadcastShown(s, frame, EPOCH);
    expect(first.entry?.version).toBe(1);
    s = reduce(s, { type: "message", text: snapshotText(2, b), at: EPOCH + HISTORY_MS + 31_000 });
    expect(s.history.map((h) => h.version)).toEqual([2]);
    const later = broadcastShown(s, frame, EPOCH + HISTORY_MS + 31_000, first.entry);
    expect(later.state.accepted!.tiles[0]!.phase).not.toBe("restoring");
    expect(later.entry?.version).toBe(1);
  });
});

describe("input placed on the broadcast", () => {
  it("uses the state of the frame on screen, not the live one", () => {
    const shownState = fleet();
    const live = fleet();
    const late = withSnapshots(admission(LATE), [live]);
    const pinned = { at: EPOCH, version: 1, state: shownState };
    expect(inputScene(late, pinned)).toBe(shownState);
    // Before a frame is shown, and outside broadcast mode, it is the live state.
    expect(inputScene(late, null)).toBe(late.accepted);
    const seated = withSnapshots(admission(), [live]);
    expect(inputScene(seated, pinned)).toBe(seated.accepted);
  });
});

describe("the broadcast's lifecycle", () => {
  it("follows the live power state while the picture shows an older frame", () => {
    const awake = fleet();
    const asleep = fleet(2, 2, { fleet: { ...awake.fleet, power: { ...awake.fleet.power, state: "asleep" } } });
    let s = withSnapshots(admission(LATE), [awake]);
    const frame = { t: (serverNow(s.clock, EPOCH) - EPOCH) / 1000, e: EPOCH, at: EPOCH };
    // The page pins what it drew for the last frame; no later frame comes once the fleet sleeps.
    const pinned = broadcastShown(s, frame, EPOCH).entry;
    s = reduce(s, { type: "message", text: snapshotText(2, asleep), at: EPOCH + 62_000 });
    const shown = broadcastShown({ ...s, ui: { ...s.ui, reelOn: true } }, frame, EPOCH + 62_000, pinned);
    expect(shown.state.accepted!.fleet.power.state).toBe("asleep");
    const v = wallView({ state: shown.state, now: shown.now, dpr: 1, mosaicArea: { x: 0, y: 0, w: 1600, h: 930 }, canDecode: true, phone: false, media: { base: "/media", meta: null }, broadcastLatencyMs: 1800 });
    expect(v.sleep).not.toBeNull();
    expect(v.reel?.show).toBe(true);
    expect(v.live).toBe(false);
  });

  it("pauses the player while the tab's streams are suspended", () => {
    const late = withSnapshots(admission(LATE), [fleet()]);
    expect(view({ ...late, ui: { ...late.ui, suspended: true } }).broadcast?.paused).toBe(true);
  });

  it("says the broadcast is unavailable after failed loads in a row, and reconnecting before that", () => {
    // IVS down: every load fails. The player keeps trying, and after a few says so.
    expect(BROADCAST_UNAVAILABLE_AFTER).toBe(3);
    expect([1, 2, 3, 4].map(failedStatus)).toEqual(["reconnecting", "reconnecting", "unavailable", "unavailable"]);
    expect(broadcastNote("unavailable")).toBe("The broadcast is unavailable right now. Trying again.");
    expect(broadcastNote("reconnecting")).toBe("The broadcast is reconnecting.");
    expect(broadcastNote("playing")).toBeNull();
    expect(broadcastNote("loading")).toBeNull();
  });

  it("loads the player again after a failed load", async () => {
    let calls = 0;
    const load = memoUntilFailure(async () => {
      calls++;
      if (calls === 1) throw new Error("no IVSPlayer");
      return "player";
    });
    await expect(load()).rejects.toThrow("no IVSPlayer");
    await expect(load()).resolves.toBe("player");
    await expect(load()).resolves.toBe("player");
    expect(calls).toBe(2);
  });
});

describe("a frame from before the fleet slept", () => {
  function wokeAt(at: number, state: "awake" | "waking"): FleetState {
    const st = fleet();
    return { ...st, fleet: { ...st.fleet, power: { ...st.fleet.power, state, woke_at: at } } };
  }
  const old = { t: 10, e: EPOCH, at: EPOCH };

  it("is no frame once the fleet has slept and woken: the recording stays until a new one", () => {
    const s = withSnapshots(admission(LATE), [wokeAt(EPOCH + 60_000, "awake")]);
    expect(currentFrame(s, old)).toBeNull();
    const fresh = { t: 70, e: EPOCH, at: EPOCH + 70_000 };
    expect(currentFrame(s, fresh)).toEqual(fresh);
  });

  it("is no frame while the fleet wakes, so the wake clock runs on live time", () => {
    const s = withSnapshots(admission(LATE), [wokeAt(EPOCH + 60_000, "waking")]);
    expect(currentFrame(s, old)).toBeNull();
    const shown = broadcastShown(s, currentFrame(s, old), EPOCH + 65_000);
    expect(shown.now).toBe(EPOCH + 65_000);
  });
});

describe("the stream mode over the stream switches", () => {
  const base = (): ClientState => initialState();
  // Only whether the worker has reported a draw matters here.
  const drawn = {} as NonNullable<ClientState["frames"]>;
  it("names the mode the worker draws, not the one a switch is waiting for", () => {
    const s = base();
    s.frames = drawn;
    s.ui = { ...s.ui, mode: "direct", shownMode: "aggregated" };
    expect(streamModeLabel(s, false, "direct")).toBe("Combined streams");
    s.ui = { ...s.ui, shownMode: "direct" };
    expect(streamModeLabel(s, false, "direct")).toBe("Direct streams");
    expect(streamModeLabel(s, true, "direct")).toBe("Broadcast");
  });
  it("before the worker has drawn anything, names the planned mode", () => {
    const s = base();
    s.frames = null;
    expect(streamModeLabel(s, false, "direct")).toBe("Direct streams");
  });
});

describe("tokenUsed", () => {
  const signed = "https://p.example/x.m3u8?token=aaa.bbb.ccc";
  it("is true only for the signed URL the player last loaded", () => {
    expect(tokenUsed(signed, null)).toBe(false);
    expect(tokenUsed(signed, signed)).toBe(true);
    expect(tokenUsed("https://p.example/x.m3u8?token=ddd.eee.fff", signed)).toBe(false);
  });
  it("lets an open channel's URL load again", () => {
    const open = "https://p.example/x.m3u8";
    expect(tokenUsed(open, open)).toBe(false);
  });
});
