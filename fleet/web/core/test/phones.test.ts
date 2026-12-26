import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import * as fmt from "../format.ts";
import { layoutMosaic, ZOOM_MS } from "../layout.ts";
import {
  ACTION_LABELS,
  BEZEL,
  layoutPhones,
  mirrorBanded,
  mirrorLeadMs,
  openedArea,
  PANEL_W,
  phoneLabel,
  phoneNotice,
  phonesView,
  PHONE_ASPECT,
  restoreText,
  screenAspect,
  screenYScale,
  statsOf,
  STATS_STALE_MS,
  tapPoint,
  askTap,
  RECONNECTING_NOTE,
  tapAsked,
  TAP_BROWSER_NOTE,
  TAP_TAKE_OVER_NOTE,
  zoomProgressAt,
  type PhoneLayout,
  type PhonesInput,
} from "../phones.ts";
import { INTENT_NAMES, parseServerMsg, type PhoneTile, type Phones, type Tile } from "../protocol.ts";
import { initialState, reduce, type ClientState, type Notice } from "../store.ts";
import { EPOCH, fleet, snapshotText } from "./fixtures.ts";

const ACTIONS = ["switch_screen", "rotate", "dark_mode", "dance", "wave", "gpu_benchmark", "restart_app", "open_browser", "open_app", "reboot_phone"];

/** `n` phones in the coordinator's layout: one row up to six, then rows of equal length. */
function phonesOf(n: number, over: Partial<Phones> = {}): Phones {
  const cols = n <= 6 ? n : Math.ceil(n / 2);
  const rows = Math.ceil(n / cols);
  const proto = fleet(1, 1).tiles[0]!;
  const tiles: PhoneTile[] = [];
  for (let i = 0; i < n; i++) {
    tiles.push({
      ...structuredClone(proto),
      id: `phone:${i + 1}`,
      half: "fcvm",
      slot: `phone-${i + 1}`,
      vm: `fleet-phone-${i + 1}`,
      place: null,
      rect: { x: (i % cols) / cols, y: Math.floor(i / cols) / rows, w: 1 / cols, h: 1 / rows },
      frame_url: `ws://example-host:1/frames/phone-${i + 1}`,
      frame_url_v4: `ws://example-host-v4:1/frames/phone-${i + 1}`,
      last_relaunch: { clicked_at: EPOCH, first_frame_at: EPOCH + 22_300, phases: { restore_ms: 4600, total_ms: 22_300 } },
      actions: ACTIONS,
      front: "app",
    });
  }
  return {
    image_aspect: (cols * 720) / (rows * 1280),
    claim_secs: 120,
    borrow: { cap: 2, lent: 0, next_return_at: null },
    zoomed_out: false,
    zoom_at: null,
    tiles,
    ...over,
  };
}

function stateWith(phones: Phones | null, you = "v-1"): ClientState {
  let s = reduce(initialState(), { type: "socket", status: "open", at: EPOCH });
  s = reduce(s, { type: "family", family: "v6", probeMs: 100, via: "race" });
  s = reduce(s, { type: "message", text: JSON.stringify({ type: "hello", viewer: you, turnstile: null }), at: EPOCH });
  return reduce(s, { type: "message", text: snapshotText(1, { ...fleet(), phones }), at: EPOCH });
}

const STAGE = { x: 0, y: 60, w: 1200, h: 700 };
const input = (s: ClientState, over: Partial<PhonesInput> = {}): PhonesInput => ({
  state: s,
  now: EPOCH + 30_000,
  dpr: 1,
  stage: STAGE,
  progress: 0,
  narrow: false,
  reducedMotion: false,
  openId: null,
  canDecode: true,
  ...over,
});

const layoutOf = (p: Phones, progress: number, over: Partial<Parameters<typeof layoutPhones>[0]> = {}): PhoneLayout =>
  layoutPhones({ area: STAGE, imageAspect: p.image_aspect, tiles: p.tiles, progress, dpr: 1, ...over });

const overlap = (a: { x: number; y: number; w: number; h: number }, b: { x: number; y: number; w: number; h: number }) =>
  a.x < b.x + b.w - 1e-6 && b.x < a.x + a.w - 1e-6 && a.y < b.y + b.h - 1e-6 && b.y < a.y + a.h - 1e-6;

describe("phones in the snapshot", () => {
  const raw = JSON.parse(readFileSync(new URL("./fixtures/coordinator.json", import.meta.url), "utf8")) as { views: Record<string, Record<string, unknown>> };

  it("reads the coordinator's phones", () => {
    const m = parseServerMsg(JSON.stringify({ type: "snapshot", version: 1, state: raw.views["29_phones"] }));
    if (m.type !== "snapshot") throw new Error("not a snapshot");
    const p = m.state.phones!;
    expect(p.image_aspect).toBe(1.125);
    expect(p.claim_secs).toBe(30);
    expect(p.tiles.map((t) => t.actions)).toEqual([ACTIONS, ACTIONS]);
    expect(p.borrow).toEqual({ cap: 1, lent: 0, next_return_at: null });
    expect(p.tiles.map((t) => [t.id, t.slot, t.phase])).toEqual([["phone:1", "phone-1", "relaunching"], ["phone:2", "phone-2", "running"]]);
    expect(p.tiles[1]!.last_relaunch).toEqual({ clicked_at: 40_000, first_frame_at: 50_000, phases: { restore_ms: 4600, total_ms: 22_500 } });
    // The vector zoomed out at 53 s and back in at 54.5 s.
    expect(p.zoomed_out).toBe(false);
    expect(p.zoom_at).toBe(54_500);
  });

  it("reads the shared zoom and the borrow a phone names", () => {
    const state = structuredClone(raw.views["29_phones"]!) as { phones: Record<string, unknown> & { tiles: Record<string, unknown>[] } };
    state.phones["zoomed_out"] = true;
    state.phones["zoom_at"] = 123_456;
    state.phones.tiles[1]!["borrowed"] = { session: "phone-claim-3", viewer: "v-12", since: 1000, until: 31_000 };
    const m = parseServerMsg(JSON.stringify({ type: "snapshot", version: 1, state }));
    if (m.type !== "snapshot") throw new Error("not a snapshot");
    expect(m.state.phones!.zoomed_out).toBe(true);
    expect(m.state.phones!.zoom_at).toBe(123_456);
    expect(m.state.phones!.tiles[1]!.borrowed).toEqual({ session: "phone-claim-3", viewer: "v-12", since: 1000, until: 31_000 });
  });

  it("reads GPU memory and the sample time from gpu_stats", () => {
    const state = structuredClone(raw.views["29_phones"]!) as { phones: { tiles: Record<string, unknown>[] } };
    state.phones.tiles[1]!["vm_stats"] = undefined;
    state.phones.tiles[1]!["gpu_stats"] = { temp_c: 50, power_w: 40, util_pct: 30, mem_used_mb: 600, mem_total_mb: 15360, at: 1234 };
    const m = parseServerMsg(JSON.stringify({ type: "snapshot", version: 1, state }));
    if (m.type !== "snapshot") throw new Error("not a snapshot");
    expect(m.state.phones!.tiles[1]!.gpu).toMatchObject({ util_pct: 30, mem_used_mb: 600, mem_total_mb: 15360, at: 1234 });
    expect(m.state.phones!.tiles[1]!.vm_stats).toBeNull();
    state.phones.tiles[1]!["vm_stats"] = { cpu_pct: 12.5, vcpus: 6, at: 1234 };
    const withVm = parseServerMsg(JSON.stringify({ type: "snapshot", version: 1, state }));
    if (withVm.type !== "snapshot") throw new Error("not a snapshot");
    expect(withVm.state.phones!.tiles[1]!.vm_stats).toEqual({ cpu_pct: 12.5, vcpus: 6, at: 1234 });
    state.phones.tiles[1]!["vm_stats"] = { cpu_pct: 12.5, vcpus: 0 };
    const bad = parseServerMsg(JSON.stringify({ type: "snapshot", version: 1, state }));
    if (bad.type !== "snapshot") throw new Error("not a snapshot");
    expect(bad.state.phones!.tiles[1]!.vm_stats).toBeNull();
    state.phones.tiles[1]!["gpu_stats"] = { util_pct: 30 };
    const old = parseServerMsg(JSON.stringify({ type: "snapshot", version: 1, state }));
    if (old.type !== "snapshot") throw new Error("not a snapshot");
    expect(old.state.phones!.tiles[1]!.gpu).toMatchObject({ mem_used_mb: null, mem_total_mb: null, at: null });
  });

  it("has no phones when the coordinator sends none", () => {
    const m = parseServerMsg(JSON.stringify({ type: "snapshot", version: 1, state: raw.views["01_intent_idempotency"] }));
    if (m.type !== "snapshot") throw new Error("not a snapshot");
    expect(m.state.phones).toBeNull();
  });

  it("sends the phone intents by the coordinator's names", () => {
    for (const n of ["claim_phone", "release_phone", "phone_action", "phones_zoom"]) expect(INTENT_NAMES).toContain(n);
  });
});

describe("layout", () => {
  it.each([1, 2, 4, 6])("seamless, %s phones are the stitched picture: shared edges and the image as their union", (n) => {
    const p = phonesOf(n);
    const L = layoutOf(p, 0);
    const mosaic = layoutMosaic(STAGE, p.tiles, 1, p.image_aspect);
    for (const ph of L.phones) {
      expect(ph.box).toEqual(mosaic.tiles.find((t) => t.id === ph.id)!.box);
      expect(ph.bezelOpacity).toBe(0);
      expect(ph.bezel).toEqual(ph.box);
    }
    const boxes = L.phones.map((x) => x.box!);
    for (let i = 0; i < boxes.length; i++) for (let j = i + 1; j < boxes.length; j++) expect(overlap(boxes[i]!, boxes[j]!)).toBe(false);
    const area = boxes.reduce((a, b) => a + b.w * b.h, 0);
    expect(area).toBeCloseTo(L.image.w * L.image.h, 3);
    const sorted = [...boxes].sort((a, b) => a.x - b.x);
    for (let i = 1; i < sorted.length; i++) expect(sorted[i]!.x).toBe(sorted[i - 1]!.x + sorted[i - 1]!.w);
    expect(Math.min(...boxes.map((b) => b.x))).toBe(mosaic.image.x);
    expect(Math.max(...boxes.map((b) => b.x + b.w))).toBe(mosaic.image.x + mosaic.image.w);
  });

  it.each([1, 2, 4, 6, 7, 9, 12])("apart, %s phones sit in bodies that do not touch, with upright screens inside the area", (n) => {
    const p = phonesOf(n);
    const L = layoutOf(p, 1);
    expect(L.phones.every((x) => x.bezelOpacity === 1)).toBe(true);
    for (const ph of L.phones) {
      const b = ph.box!;
      expect(b.w / b.h).toBeCloseTo(PHONE_ASPECT, 6);
      // The screen sits inside its body, by the pads.
      expect(ph.bezel!.x + ph.pad.left).toBeCloseTo(b.x, 6);
      expect(ph.bezel!.y + ph.pad.top).toBeCloseTo(b.y, 6);
      expect(ph.pad.top).toBeCloseTo(b.w * BEZEL.end, 6);
      expect(ph.bezel!.x).toBeGreaterThanOrEqual(STAGE.x - 1e-6);
      expect(ph.bezel!.x + ph.bezel!.w).toBeLessThanOrEqual(STAGE.x + STAGE.w + 1e-6);
      expect(ph.bezel!.y).toBeGreaterThanOrEqual(STAGE.y - 1e-6);
      expect(ph.label!.y + ph.label!.h).toBeLessThanOrEqual(STAGE.y + STAGE.h + 1e-6);
    }
    const bodies = L.phones.map((x) => x.bezel!);
    for (let i = 0; i < bodies.length; i++) for (let j = i + 1; j < bodies.length; j++) expect(overlap(bodies[i]!, bodies[j]!)).toBe(false);
    // The rows are the rectangles' rows: one up to six phones, then two.
    expect(new Set(L.phones.map((x) => Math.round(x.box!.y))).size).toBe(n <= 6 ? 1 : 2);
  });

  it("moves the boxes between the two ends and keeps them apart on the way", () => {
    const p = phonesOf(4);
    const a = layoutOf(p, 0);
    const mid = layoutOf(p, 0.5);
    const z = layoutOf(p, 1);
    const first = (l: PhoneLayout) => l.phones[0]!.box!;
    expect(first(mid).x).toBeGreaterThan(Math.min(first(a).x, first(z).x) - 1e-6);
    expect(mid.phones[0]!.bezelOpacity).toBeGreaterThan(0);
    expect(mid.phones[0]!.bezelOpacity).toBeLessThan(1);
    const bodies = mid.phones.map((x) => x.bezel!);
    for (let i = 0; i < bodies.length; i++) for (let j = i + 1; j < bodies.length; j++) expect(overlap(bodies[i]!, bodies[j]!)).toBe(false);
  });

  it("opens one phone apart, in the room beside the panel, and places no other", () => {
    const p = phonesOf(4);
    const area = openedArea(STAGE, false);
    expect(area.w).toBe(STAGE.w - PANEL_W - 32);
    const L = layoutOf(p, 0, { area, open: "phone:3" });
    const open = L.phones.find((x) => x.id === "phone:3")!;
    expect(L.phones.filter((x) => x.box !== null).map((x) => x.id)).toEqual(["phone:3"]);
    expect(open.bezelOpacity).toBe(1);
    expect(open.box!.w / open.box!.h).toBeCloseTo(PHONE_ASPECT, 6);
    expect(open.bezel!.x + open.bezel!.w).toBeLessThanOrEqual(area.x + area.w + 1e-6);
    expect(open.bezel!.y + open.bezel!.h).toBeLessThanOrEqual(area.y + area.h + 1e-6);
    // Narrow: the top of the stage, above the sheet.
    expect(openedArea(STAGE, true)).toEqual({ x: 0, y: 60, w: 1200, h: 350 });
  });

  it("draws a turned phone at its own aspect, in a body turned with it", () => {
    const p = phonesOf(2);
    const L = layoutOf(p, 1, { aspects: { "phone:1": 16 / 9 } });
    const turned = L.phones[0]!;
    expect(turned.box!.w / turned.box!.h).toBeCloseTo(16 / 9, 6);
    expect(turned.pad.left).toBeGreaterThan(turned.pad.top);
    const bodies = L.phones.map((x) => x.bezel!);
    expect(overlap(bodies[0]!, bodies[1]!)).toBe(false);
  });

  it("keeps a turned phone's aspect in the seamless view, inside its part of the picture", () => {
    const p = phonesOf(2);
    const seamless = layoutOf(p, 0, {});
    const L = layoutOf(p, 0, { aspects: { "phone:1": 16 / 9 } });
    const turned = L.phones[0]!.box!;
    const rect = seamless.phones[0]!.box!;
    expect(turned.w / turned.h).toBeCloseTo(16 / 9, 6);
    expect(turned.x).toBeGreaterThanOrEqual(rect.x - 1e-6);
    expect(turned.x + turned.w).toBeLessThanOrEqual(rect.x + rect.w + 1e-6);
    expect(turned.y).toBeGreaterThanOrEqual(rect.y - 1e-6);
    expect(turned.y + turned.h).toBeLessThanOrEqual(rect.y + rect.h + 1e-6);
    // the upright one keeps its stitched rect
    expect(L.phones[1]!.box).toEqual(seamless.phones[1]!.box);
  });

  it("runs the zoom over the wall's zoom time", () => {
    expect(zoomProgressAt(0, 1, 1000, 1000)).toBe(0);
    expect(zoomProgressAt(0, 1, 1000, 1000 + ZOOM_MS / 2)).toBeCloseTo(0.5, 9);
    expect(zoomProgressAt(0, 1, 1000, 1000 + 5 * ZOOM_MS)).toBe(1);
    expect(zoomProgressAt(1, 0, 1000, 1000 + ZOOM_MS / 4)).toBeCloseTo(0.75, 9);
  });
});

describe("what a phone says about its restore", () => {
  const t = phonesOf(1).tiles[0]!;
  it("gives the time from the click to the first frame", () => {
    expect(restoreText(t)).toEqual({ text: "Phone restored in 22.3 s", restoring: false });
    expect(phoneLabel(t)).toBe("Phone 1 · restored in 22.3 s");
  });
  it("says Restoring while it has not drawn", () => {
    const r: Tile = { ...t, phase: "restoring", last_relaunch: { clicked_at: EPOCH, first_frame_at: null, phases: {} } };
    expect(restoreText(r)).toEqual({ text: "Restoring", restoring: true });
    expect(phoneLabel(r)).toBe("Phone 1 · Restoring");
  });
  it("says nothing for a running phone the coordinator has not timed", () => {
    expect(restoreText({ ...t, last_relaunch: null })).toBeNull();
    expect(phoneLabel({ ...t, last_relaunch: null })).toBe("Phone 1");
  });
});

describe("asleep", () => {
  it("shows the wall's sleep card with its Wake button, and none while awake", () => {
    expect(phonesView(input(stateWith(phonesOf(2)))).sleep).toBeNull();
    const s = stateWith(phonesOf(2));
    const st = s.accepted!;
    const asleep = reduce(s, {
      type: "message",
      text: snapshotText(2, { ...st, fleet: { ...st.fleet, power: { ...st.fleet.power, state: "asleep", asleep_since: EPOCH - 1000 } } }),
      at: EPOCH,
    });
    const v = phonesView(input(asleep));
    expect(v.sleep).toMatchObject({ state: "asleep", title: "Asleep.", wake: { label: "Wake", disabled: false } });
  });
});

describe("the draw plan", () => {
  it("streams each placed phone into its own box with no image, and draws the others dark", () => {
    const p = phonesOf(3);
    p.tiles[1] = { ...p.tiles[1]!, phase: "restoring", last_relaunch: { clicked_at: EPOCH, first_frame_at: null, phases: {} } };
    const v = phonesView(input(stateWith(p)));
    const plan = v.plan;
    expect(plan.image).toBeNull();
    expect(plan.mode).toBe("direct");
    expect(plan.aggregated).toEqual([]);
    expect(plan.focus).toBeNull();
    expect(plan.zoom).toBeNull();
    expect(plan.poster).toBeNull();
    expect(plan.posterFull).toBe(false);
    // A phone that is restoring has no stream to open; the other two do, in the viewer's family.
    expect(plan.direct.map((d) => d.id)).toEqual(["d:phone:1", "d:phone:3"]);
    expect(plan.direct[0]!.baseUrl).toBe("ws://example-host:1/frames/phone-1");
    expect(plan.direct[0]!.url).toMatch(/^ws:\/\/example-host:1\/frames\/phone-1\?h=\d+&q=lo$/);
    expect(plan.direct[0]!.box).toEqual(v.layout!.phones[0]!.box);
    expect(plan.tiles.map((x) => [x.id, x.dark])).toEqual([["phone:1", false], ["phone:2", true], ["phone:3", false]]);
  });

  it("draws the stitched phones at one t, and as separate pictures apart or opened", () => {
    const flags = (over: Parameters<typeof input>[1]) => {
      const { separate, dimByArrival } = phonesView(input(stateWith(phonesOf(4)), over)).plan;
      return { separate, dimByArrival };
    };
    // Stitched into one picture, they keep the common t; a standing screen is not dimmed for it.
    expect(flags({ progress: 0 })).toEqual({ separate: false, dimByArrival: true });
    for (const over of [{ progress: 0.5 }, { progress: 1 }, { openId: "phone:2" }]) {
      expect(flags(over), JSON.stringify(over)).toEqual({ separate: true, dimByArrival: false });
    }
  });

  it("opens each phone stream with the direct seat's admission token, as the wall does", () => {
    const st = stateWith(phonesOf(2));
    const admitted = {
      ...st,
      admission: { seat: "ticket-1", locked: false, reason: null, direct: { value: "v1.9999999999.v-1.mac", expires_at: 9_999_999_999_000 }, broadcast: null, seat_free: false, capacity: 500 },
    } as ClientState;
    const plan = phonesView(input(admitted)).plan;
    expect(plan.direct).toHaveLength(2);
    for (const d of plan.direct) {
      expect(d.admit).toBe("v1.9999999999.v-1.mac");
      // the token is the socket's first message, never in the URL
      expect(new URL(d.url!).searchParams.get("admit")).toBeNull();
    }
  });

  it("a viewer who came when every seat was held is told so, and opens no phone stream the streamer would refuse", () => {
    const st = stateWith(phonesOf(2));
    const late = (more: object) =>
      ({
        ...st,
        admission: { seat: null, locked: true, reason: "50 pages on your network are showing live video, the most one network may have.", direct: null, broadcast: null, seat_free: false, movable: false, capacity: 500, verify: false, ...more },
      }) as ClientState;
    const v = phonesView(input(late({})));
    expect(v.plan.direct).toEqual([]);
    expect(v.noVideo).toEqual({ text: "50 pages on your network are showing live video, the most one network may have. It starts here by itself as soon as there is room.", button: null });
    // this browser's other tab has it: one press brings it here
    expect(phonesView(input(late({ movable: true, reason: "You moved the live video to another tab." }))).noVideo).toEqual({ text: "You moved the live video to another tab.", button: "Watch here instead" });
    // the check's own card says what to do
    expect(phonesView(input(late({ verify: true }))).noVideo).toBeNull();
    // no screen is plain black: each says what it waits for
    expect(phonesView(input(late({ verify: true }))).cards.map((c) => c.note)).toEqual(["Starts after the check.", "Starts after the check."]);
    expect(v.cards.map((c) => c.note)).toEqual(["No live video in this tab.", "No live video in this tab."]);
    expect(phonesView(input(st)).cards.map((c) => c.note)).toEqual([null, null]);
    expect(phonesView(input(st)).noVideo).toBeNull();
    expect(phonesView(input(st)).banner).toBeNull();
  });

  it("says it is reconnecting while the coordinator is away, the phones still streaming", () => {
    const st = stateWith(phonesOf(2));
    const off = reduce(st, { type: "socket", status: "closed", at: EPOCH });
    expect(phonesView(input(off)).banner).toBe("Reconnecting to the coordinator. The picture still streams straight from the phones; the controls are paused until it is back.");
  });

  it("waits for the address family, as the wall does", () => {
    let s = reduce(initialState(), { type: "socket", status: "open", at: EPOCH });
    s = reduce(s, { type: "message", text: snapshotText(1, { ...fleet(), phones: phonesOf(2) }), at: EPOCH });
    expect(phonesView(input(s)).plan.direct).toEqual([]);
  });

  it("opens a phone alone: only its stream is asked for", () => {
    const v = phonesView(input(stateWith(phonesOf(4)), { openId: "phone:2" }));
    expect(v.plan.direct.map((d) => d.id)).toEqual(["d:phone:2"]);
    expect(v.plan.tiles.filter((x) => x.box !== null).map((x) => x.id)).toEqual(["phone:2"]);
  });

  it("holds nothing before the stage is measured", () => {
    const v = phonesView(input(stateWith(phonesOf(2)), { stage: null }));
    expect(v.layout).toBeNull();
    expect(v.plan.direct).toEqual([]);
  });
});

describe("the page's view", () => {
  it("says why there is nothing to show", () => {
    expect(phonesView(input(stateWith(null))).empty).toBe("This fleet runs no phones.");
    expect(phonesView(input(initialState())).empty).toBe("Connecting to the fleet.");
  });

  it("does not say the fleet runs no phones before a GPU host is up", () => {
    // The coordinator lists phones only once the host that runs them has connected: a viewer
    // who woke the fleet read "This fleet runs no phones." for about a minute (2026-11-24).
    const base = stateWith(null);
    const st = base.accepted!;
    const withFleet = (fleet: typeof st.fleet) =>
      phonesView(input(reduce(base, { type: "message", text: snapshotText(2, { ...st, fleet }), at: EPOCH }))).empty;
    const power = (state: "asleep" | "waking" | "awake") => ({ ...st.fleet.power, state, asleep_since: state === "asleep" ? EPOCH - 1000 : null, woke_at: state === "waking" ? EPOCH - 1000 : null });
    expect(withFleet({ ...st.fleet, hosts: [], power: power("asleep") })).toBe("The phones start when the fleet wakes.");
    expect(withFleet({ ...st.fleet, hosts: [], power: power("waking") })).toBe("The fleet is waking. The phones start when a GPU host is up.");
    // awake by its EC2 half, or a GPU host refused for capacity: still no host
    expect(withFleet({ ...st.fleet, hosts: [], power: power("awake") })).toBe("No GPU host is up yet. The phones start when one is.");
    expect(withFleet({ ...st.fleet, power: power("awake") })).toBe("This fleet runs no phones.");
  });

  it("follows the shared zoom in the button, not a local choice", () => {
    expect(phonesView(input(stateWith(phonesOf(2)))).zoom).toEqual({ label: "Zoom out", out: false, disabled: false });
    expect(phonesView(input(stateWith(phonesOf(2, { zoomed_out: true })))).zoom).toEqual({ label: "Zoom in", out: true, disabled: false });
  });

  it("gives each phone a card with its label", () => {
    const v = phonesView(input(stateWith(phonesOf(2)), { progress: 1 }));
    expect(v.cards.map((c) => c.label)).toEqual(["Phone 1 · restored in 22.3 s", "Phone 2 · restored in 22.3 s"]);
    // in the overview a phone is one button that opens it, whatever part of its picture is clicked
    expect(v.cards[0]!.ariaLabel).toBe("Open Phone 1: streaming.");
    expect(v.cards.map((c) => c.title)).toEqual(["Open Phone 1", "Open Phone 2"]);
  });

  it("opens no panel for a phone that is not there", () => {
    expect(phonesView(input(stateWith(phonesOf(2)), { openId: "phone:9" })).panel).toBeNull();
  });
});

describe("the panel of an opened phone", () => {
  const panelOf = (phones: Phones, you = "v-1", openId = "phone:1") => phonesView(input(stateWith(phones, you), { openId })).panel!;

  it("shows the rows, the restore and the timeline", () => {
    const p = panelOf(phonesOf(2));
    expect(p.title).toBe("Phone 1");
    expect(p.rows.map((r) => r.term)).toEqual(["GPU", "Place", "VM", "Up for", "Restored in"]);
    expect(Object.fromEntries(p.rows.map((r) => [r.term, r.value]))).toMatchObject({ VM: "fleet-phone-1", "Restored in": "22.3 s", "Up for": "7 s" });
    expect(p.restoreTotal).toBe("22.3 s");
    expect(p.timeline.map((s) => s.label)).toEqual(["snapshot restored"]);
  });

  describe("live readings", () => {
    const withGpu = (g: Partial<NonNullable<Tile["gpu"]>> | null) => {
      const ph = phonesOf(2);
      ph.tiles[0] = { ...ph.tiles[0]!, gpu: g === null ? null : { name: "Tesla T4", temp_c: null, power_w: null, util_pct: null, mem_used_mb: null, mem_total_mb: null, at: null, ...g } };
      return panelOf(ph);
    };

    it("formats each reading with fixed-width digits, units and a label", () => {
      const p = withGpu({ util_pct: 7, temp_c: 52, power_w: 48.4, mem_used_mb: 648.3, mem_total_mb: 15360 });
      expect(p.stats.map((r) => [r.key, r.text, r.fraction])).toEqual([
        ["gpu-util", "\u2007\u20077 %", 0.07],
        ["gpu-temp", "\u200752 \u00b0C", null],
        ["gpu-power", "\u200748 W", null],
        ["gpu-mem", "\u2007\u2007648 of 15360 MB", 648.3 / 15360],
      ]);
      expect(p.stats.map((r) => r.meter)).toEqual([
        { name: "GPU utilisation", valuetext: "7 percent" },
        null,
        null,
        { name: "GPU memory", valuetext: "0.6 of 15 GB" },
      ]);
    });

    it("leaves out a reading that is absent, and shows memory without a bar when the size is unknown", () => {
      const p = withGpu({ util_pct: 0, mem_used_mb: 512 });
      expect(p.stats.map((r) => r.key)).toEqual(["gpu-util", "gpu-mem"]);
      expect(p.stats[0]!.fraction).toBe(0);
      expect(p.stats[1]).toMatchObject({ text: "\u2007\u2007512 MB", fraction: null });
      expect(withGpu({}).stats).toEqual([]);
      expect(withGpu(null).stats).toEqual([]);
    });

    it("shows the VM's CPU as a percent of its vCPUs, under the GPU rows", () => {
      const ph = phonesOf(2);
      ph.tiles[0] = { ...ph.tiles[0]!, gpu: { name: "Tesla T4", temp_c: 50, power_w: null, util_pct: null, mem_used_mb: null, mem_total_mb: null, at: null }, vm_stats: { cpu_pct: 12.4, vcpus: 6, at: null } };
      const p = panelOf(ph);
      expect(p.stats.map((r) => [r.term, r.text, r.fraction, r.meter])).toEqual([
        ["Temperature", "\u200750 \u00b0C", null, null],
        ["CPU", "\u200712 %  6 vCPUs", 0.124, { name: "CPU", valuetext: "12 percent of 6 vCPUs" }],
      ]);
    });

    it("leaves out the VM rows when absent or stale, whatever the GPU says", () => {
      const srv = EPOCH + 30_000;
      const vm = (at: number | null) => ({ cpu_pct: 5, vcpus: 1, at });
      expect(statsOf(null, null, srv)).toEqual([]);
      expect(statsOf(null, vm(srv - 1000), srv).map((r) => r.term)).toEqual(["CPU"]);
      expect(statsOf(null, vm(srv - STATS_STALE_MS - 1), srv)).toEqual([]);
      expect(statsOf(null, vm(null), srv)[0]!.text).toBe("\u2007\u20075 %  1 vCPU");
    });

    it("does not drop readings on the page's own clock before the coordinator's clock is known", () => {
      const gpu = { name: "x", temp_c: 40, power_w: null, util_pct: null, mem_used_mb: null, mem_total_mb: null, at: EPOCH };
      const vm = { cpu_pct: 5, vcpus: 2, at: EPOCH };
      // The page is 5 s ahead and has no clock sample: both stay.
      expect(statsOf(gpu, vm, EPOCH + 5_000 + 1, false).map((r) => r.key)).toEqual(["gpu-temp", "vm-cpu"]);
      // A receipt time hours off (a host with a skewed clock) does not blank the list either.
      expect(statsOf({ ...gpu, at: EPOCH - 3_600_000 }, { ...vm, at: EPOCH + 3_600_000 }, EPOCH, false)).toHaveLength(2);
      // Through the panel: the state has no clock sample, the page's clock is 30 s past the receipt.
      const ph = phonesOf(2);
      ph.tiles[0] = { ...ph.tiles[0]!, gpu, vm_stats: vm };
      const p = phonesView(input(stateWith(ph), { openId: "phone:1", now: EPOCH + 30_000 })).panel!;
      expect(p.stats.map((r) => r.key)).toEqual(["gpu-temp", "vm-cpu"]);
    });

    it("drops readings older than the stale limit, and keeps fresh ones", () => {
      const srv = EPOCH + 30_000;
      expect(statsOf({ name: "x", temp_c: 40, power_w: null, util_pct: null, mem_used_mb: null, mem_total_mb: null, at: srv - STATS_STALE_MS + 1 }, null, srv)).toHaveLength(1);
      expect(statsOf({ name: "x", temp_c: 40, power_w: null, util_pct: null, mem_used_mb: null, mem_total_mb: null, at: srv - STATS_STALE_MS - 1 }, null, srv)).toEqual([]);
    });
  });

  it("offers a free phone to take over", () => {
    const p = panelOf(phonesOf(2));
    expect(p.borrow).toMatchObject({ kind: "free", button: { label: "Take over this phone", disabled: false } });
  });

  it("holds the button while the phone restores", () => {
    const ph = phonesOf(2);
    ph.tiles[0] = { ...ph.tiles[0]!, phase: "restoring", last_relaunch: { clicked_at: EPOCH, first_frame_at: null, phases: {} } };
    const p = panelOf(ph);
    expect(p.borrow).toMatchObject({ kind: "free", button: { disabled: true } });
    expect(p.state).toBe("Restoring");
    expect(p.restoreNow).toBe("now: restoring the snapshot");
  });

  it("gives the holder the ten actions, the countdown and the way back", () => {
    const ph = phonesOf(2);
    ph.tiles[0] = { ...ph.tiles[0]!, borrowed: { until: EPOCH + 30_000 + 87_400, session: "phone-claim-3", viewer: "v-1", since: EPOCH } };
    const p = panelOf(ph);
    if (p.borrow.kind !== "yours") throw new Error(p.borrow.kind);
    expect(p.borrow.session).toBe("phone-claim-3");
    expect(p.borrow.countdown).toBe("Returns in 88 s");
    expect(p.borrow.actions.map((a) => a.label)).toEqual(["Switch screen", "Rotate", "Dark mode", "Dance", "Wave", "GPU benchmark", "Restart app", "Open nvidia.com", "Robot Park", "Reboot phone"]);
    expect(p.borrow.actions.map((a) => a.name)).toEqual(ACTIONS);
    expect(p.borrow.actions.filter((a) => a.disabled).map((a) => a.name)).toEqual(["open_app"]);
    expect(p.borrow.giveBack).toBe("Give it back");
    expect(Object.keys(ACTION_LABELS)).toEqual(ACTIONS);
  });

  it("offers Robot Park only while the browser is in front: with Robot Park there it would change nothing", () => {
    const ph = phonesOf(2);
    ph.tiles[0] = { ...ph.tiles[0]!, borrowed: { until: EPOCH + 60_000, session: "s", viewer: "v-1" } };
    const app = panelOf(ph);
    if (app.borrow.kind !== "yours") throw new Error(app.borrow.kind);
    expect(app.borrow.actions.filter((a) => a.disabled).map((a) => [a.name, a.title])).toEqual([["open_app", "Robot Park is in front"]]);
    ph.tiles[0] = { ...ph.tiles[0]!, front: "browser" };
    const browser = panelOf(ph);
    if (browser.borrow.kind !== "yours") throw new Error(browser.borrow.kind);
    expect(browser.borrow.actions.every((a) => !a.disabled && a.title === undefined)).toBe(true);
    // a coordinator that does not say which app is in front: every action stays offered
    ph.tiles[0] = { ...ph.tiles[0]!, front: null };
    const unknown = panelOf(ph);
    if (unknown.borrow.kind !== "yours") throw new Error(unknown.borrow.kind);
    expect(unknown.borrow.actions.every((a) => !a.disabled)).toBe(true);
  });

  it("offers only the phone's own actions: a phone on an older host shows no browser", () => {
    const ph = phonesOf(2);
    const old = ACTIONS.filter((a) => a !== "open_browser" && a !== "open_app");
    ph.tiles[0] = { ...ph.tiles[0]!, actions: old, borrowed: { until: EPOCH + 60_000, session: "s", viewer: "v-1" } };
    const p = panelOf(ph);
    if (p.borrow.kind !== "yours") throw new Error(p.borrow.kind);
    expect(p.borrow.actions.map((a) => a.name)).toEqual(old);
    expect(p.borrow.actions.map((a) => a.label)).not.toContain("Open nvidia.com");
  });

  it("offers a browser without WebGL2 the video only, and says why", () => {
    const ph = phonesOf(2);
    ph.tiles[0] = { ...ph.tiles[0]!, borrowed: { until: EPOCH + 60_000, session: "s", viewer: "v-1" } };
    const why = "This browser has no WebGL2, so it can show the video only.";
    const p = phonesView(input(stateWith(ph), { openId: "phone:1", takeover: "video", mirrorUnavailable: why })).panel!;
    if (p.borrow.kind !== "yours") throw new Error(p.borrow.kind);
    expect(p.borrow.views.map((v) => [v.name, v.pressed, v.disabled])).toEqual([
      ["video", true, false],
      ["mirror", false, true],
      ["both", false, true],
    ]);
    expect(p.borrow.viewsNote).toBe(why);
    const able = phonesView(input(stateWith(ph), { openId: "phone:1", takeover: "video" })).panel!;
    if (able.borrow.kind !== "yours") throw new Error(able.borrow.kind);
    expect(able.borrow.views.every((v) => !v.disabled)).toBe(true);
    expect(able.borrow.viewsNote).toBeNull();
  });

  it("recognises the holder by either spelling of the viewer id", () => {
    const ph = phonesOf(1);
    ph.tiles[0] = { ...ph.tiles[0]!, borrowed: { until: EPOCH + 60_000, session: "s", viewer: "viewer:v-1" } };
    expect(panelOf(ph).borrow.kind).toBe("yours");
  });

  it("says who it is lent to, without the actions", () => {
    const ph = phonesOf(2);
    ph.tiles[0] = { ...ph.tiles[0]!, borrowed: { until: EPOCH + 3_723_000, session: "phone-claim-4", viewer: "v-9" } };
    const p = panelOf(ph);
    expect(p.borrow).toEqual({ kind: "lent", text: `Borrowed by another viewer until ${fmt.utcClock(EPOCH + 3_723_000)} UTC` });
    expect(phonesView(input(stateWith(ph), { progress: 1 })).cards[0]).toMatchObject({ lent: true, mine: false });
  });

  it("holds the button on a free phone while the viewer has another", () => {
    const ph = phonesOf(2);
    ph.tiles[1] = { ...ph.tiles[1]!, borrowed: { until: EPOCH + 60_000, session: "s", viewer: "v-1" } };
    const p = panelOf(ph, "v-1", "phone:1");
    expect(p.borrow).toMatchObject({ kind: "free", button: { disabled: true }, note: "You are using Phone 2. Give it back to take another." });
  });

  it("holds the actions while the phone reboots", () => {
    const ph = phonesOf(1);
    ph.tiles[0] = { ...ph.tiles[0]!, phase: "relaunching", borrowed: { until: EPOCH + 60_000, session: "s", viewer: "v-1" }, last_relaunch: { clicked_at: EPOCH, first_frame_at: null, phases: {} } };
    const p = panelOf(ph);
    if (p.borrow.kind !== "yours") throw new Error(p.borrow.kind);
    expect(p.borrow.actions.every((a) => a.disabled)).toBe(true);
  });
});

describe("refusals", () => {
  const n = (intent: Notice["intent"], reason: string | null, kind: Notice["kind"] = "refused"): Notice => ({ id: reason ?? "x", kind, intent, reason, args: {}, at: EPOCH });
  it("shows the newest refusal of a phone intent", () => {
    expect(phoneNotice([n("claim_phone", "one phone per client at a time"), n("phone_action", "one action a second; wait 400 ms")])).toBe("one action a second; wait 400 ms");
  });
  it("ignores other intents and applied receipts", () => {
    expect(phoneNotice([n("relaunch", "no"), n("phone_action", null, "applied")])).toBeNull();
  });
});

describe("the GPU mirror's lead over the video", () => {
  // The scene clock at a local time: scene t 1000 s at local 5,000,000 ms.
  const clock = (now: number) => ({ now, sceneAt: (local: number) => 1_000_000 + (local - 5_000_000) });

  it("is the difference of the two stamps' scene times at one moment", () => {
    // the mirror read k = 60,000 (t = 1000.000 s) at local 5,000,000; the video's newest frame
    // is t = 999.970 s, received at the same moment
    expect(mirrorLeadMs({ k: 60_000, at: 5_000_000 }, 999.97, 5_000_000, clock(5_000_100))).toBeCloseTo(30, 6);
    expect(mirrorLeadMs({ k: 60_000, at: 5_000_000 }, 1000.05, 5_000_000, clock(5_000_100))).toBeCloseTo(-50, 6);
  });

  it("is not shown for a stamp off the scene clock: a screen with no band can read as a number", () => {
    // Settings on staging read as k = 2,001,000,000 (t = 33,350,000 s) while the video was at
    // t = 1000 s, and the panel said "1261669218 ms ahead of the video"
    expect(mirrorLeadMs({ k: 2_001_000_000, at: 5_000_000 }, 1000, 5_000_000, clock(5_000_100))).toBeNull();
    // the streamer's rule (logic.cpp, stamp_plausible): within 5 s of the scene clock
    expect(mirrorLeadMs({ k: 60_000 + 6 * 60, at: 5_000_000 }, 1000, 5_000_000, clock(5_000_100))).toBeNull();
    expect(mirrorLeadMs({ k: 60_000 + 4 * 60, at: 5_000_000 }, 1000, 5_000_000, clock(5_000_100))).toBeCloseTo(4000, 6);
  });

  it("keeps a picture banded however old its reading: a still or slow mirror still shows that frame", () => {
    const { sceneAt } = clock(0);
    expect(mirrorBanded({ k: 60_000, at: 5_000_000 }, sceneAt)).toBe(true);
    expect(mirrorBanded({ k: 2_001_000_000, at: 5_000_000 }, sceneAt)).toBe(false);
    expect(mirrorBanded(null, sceneAt)).toBe(false);
  });

  it("is not shown from a stamp the mirror read more than a second ago", () => {
    expect(mirrorLeadMs({ k: 60_000, at: 5_000_000 }, 1001.5, 5_001_500, clock(5_001_500))).toBeNull();
  });
});

describe("where the GPU mirror draws", () => {
  const held = () => {
    const ph = phonesOf(2);
    ph.tiles[0] = { ...ph.tiles[0]!, borrowed: { until: EPOCH + 60_000, session: "s", viewer: "v-1" } };
    return stateWith(ph);
  };

  it("leaves Robot Park's stamp band below its box, as the video does", () => {
    // The streamer crops the bottom 8 rows (the stamp) from the video; the mirror draws the whole
    // 720x1280 surface, so its canvas is 1280/1272 of the box tall and the box clips the band.
    for (const takeover of ["both", "mirror"] as const) {
      const v = phonesView(input(held(), { openId: "phone:1", takeover, mirrorPicture: { id: "phone:1", w: 720, h: 1280, banded: true } }));
      const m = v.mirror!;
      expect(m.canvasHeight, takeover).toBeCloseTo((m.box.h * 1280) / 1272, 6);
    }
    // the mirror alone shapes the box: the picture without the band, as the video's
    const m = phonesView(input(held(), { openId: "phone:1", takeover: "mirror", mirrorPicture: { id: "phone:1", w: 720, h: 1280, banded: true } })).mirror!;
    expect(m.box.w / m.box.h).toBeCloseTo(720 / 1272, 2);
  });

  it("closes with the video when the tab stops streaming or loses its place", () => {
    const url = (s: ClientState) => phonesView(input(s, { openId: "phone:1", takeover: "both" })).mirror!.url;
    const told = (s: ClientState, msg: object) => reduce(s, { type: "message", text: JSON.stringify(msg), at: EPOCH });
    expect(url(held())).not.toBeNull();
    expect(url(told(reduce(held(), { type: "ui", patch: { hiddenSince: EPOCH } }), { type: "pause" }))).toBeNull();
    expect(url(told(held(), { type: "admission", seat: null, locked: true, reason: "You moved the live video to another tab.", direct: null, broadcast: null, seat_free: false }))).toBeNull();
  });

  it("draws a screen with no band (Settings, an app's own interface) whole, in its box", () => {
    const v = phonesView(input(held(), { openId: "phone:1", takeover: "mirror", mirrorPicture: { id: "phone:1", w: 720, h: 1280, banded: false } }));
    const m = v.mirror!;
    expect(m.canvasHeight).toBe(m.box.h);
    expect(m.box.w / m.box.h).toBeCloseTo(720 / 1280, 2);
  });
});

describe("taps on the held phone's screen", () => {
  const WITH_TAP = [...ACTIONS, "tap"];
  const held = (over: Partial<PhoneTile> = {}) => {
    const ph = phonesOf(2);
    ph.tiles[0] = { ...ph.tiles[0]!, actions: WITH_TAP, borrowed: { until: EPOCH + 60_000, session: "s", viewer: "v-1" }, ...over };
    return stateWith(ph);
  };
  const viewOf = (s: ClientState, over: Partial<PhonesInput> = {}) => phonesView(input(s, { openId: "phone:1", ...over }));

  it("maps a click to fractions of the screen, and a click on the bezel to nothing", () => {
    const t = { name: "video" as const, box: { x: 100, y: 50, w: 360, h: 640 }, yScale: 1 };
    expect(tapPoint(t, 100 + 90, 50 + 480)).toEqual({ x: 0.25, y: 0.75 });
    expect(tapPoint(t, 100, 50)).toEqual({ x: 0, y: 0 });
    expect(tapPoint(t, 460, 690)).toEqual({ x: 1, y: 1 });
    for (const [x, y] of [[99, 300], [461, 300], [200, 49], [200, 691]] as const) expect(tapPoint(t, x, y), `${x},${y}`).toBeNull();
    // four places, as the agent passes them on
    expect(tapPoint(t, 100 + 120, 50 + 1)).toEqual({ x: 0.3333, y: 0.0016 });
    // the drawn picture leaves out the stamp band: its bottom edge is the band's top
    expect(tapPoint({ ...t, yScale: 1272 / 1280 }, 200, 690)!.y).toBeCloseTo(1272 / 1280, 4);
    expect(tapPoint({ ...t, box: { ...t.box, w: 0 } }, 100, 60)).toBeNull();
  });

  it("keeps the held screen where it is when the stream's next frame comes at another size of the same shape", () => {
    const s = held();
    const box = (width: number, height: number) => {
      const frames = { at: EPOCH, tiles: { "d:phone:1": { connected: true, fps: 30, newestT: 1, width, height, fullHeight: height, behind: false, decodeMs: null, lag: null } } };
      return viewOf({ ...s, frames: frames as unknown as ClientState["frames"] }, { takeover: "video" }).taps!.targets[0]!.box;
    };
    // one phone asked at two sizes: the encoder's whole pixels put the pictures 0.564 and 0.566
    expect(box(158, 280)).toEqual(box(162, 286));
    expect(box(720, 1272)).toEqual(box(162, 286));
    // a turned phone still turns, and a picture of another shape is drawn at its own
    const turned = box(286, 162);
    expect(turned.w).toBeGreaterThan(turned.h);
    expect(screenAspect(1280, 720)).toBe(1 / PHONE_ASPECT);
    expect(screenAspect(1000, 1000)).toBe(1);
  });

  it("scales a cropped picture's height into the whole screen's", () => {
    expect(screenYScale(1272, 1280)).toBe(1272 / 1280);
    expect(screenYScale(1280, 1280)).toBe(1);
    expect(screenYScale(712, 720)).toBe(712 / 720);
    // a drawer that does not say, or says nonsense: the picture is the screen
    expect(screenYScale(1272, undefined)).toBe(1);
    expect(screenYScale(1280, 1000)).toBe(1);
    expect(screenYScale(0, 1280)).toBe(1);
  });

  it("puts the screen of the video, the mirror or both under the pointer while Robot Park is in front", () => {
    const s = held();
    const v = viewOf(s, { takeover: "video" });
    const box = v.layout!.phones.find((p) => p.id === "phone:1")!.box!;
    expect(v.taps).toEqual({ tileId: "phone:1", session: "s", targets: [{ name: "video", box, yScale: 1 }], note: null, locked: null });
    const both = viewOf(s, { takeover: "both", mirrorPicture: { id: "phone:1", w: 720, h: 1280, banded: true } });
    expect(both.taps!.targets.map((t) => t.name)).toEqual(["video", "mirror"]);
    expect(both.taps!.targets[1]!.box).toEqual(both.mirror!.box);
    expect(both.taps!.targets[1]!.yScale).toBe(1272 / 1280);
    const mirror = viewOf(s, { takeover: "mirror", mirrorPicture: { id: "phone:1", w: 720, h: 1280, banded: false } });
    expect(mirror.taps!.targets).toEqual([{ name: "mirror", box: mirror.mirror!.box, yScale: 1 }]);
  });

  it("scales the video's clicks by the stream's crop", () => {
    const s = held();
    const frames = { at: EPOCH, tiles: { "d:phone:1": { connected: true, fps: 30, newestT: null, width: 720, height: 1272, fullHeight: 1280, behind: false, decodeMs: null, lag: null } } };
    const v = viewOf({ ...s, frames: frames as unknown as ClientState["frames"] }, { takeover: "video" });
    expect(v.taps!.targets[0]!.yScale).toBe(1272 / 1280);
  });

  it("takes no tap with the browser in front, and says so under the screen", () => {
    const v = viewOf(held({ front: "browser" }));
    expect(v.taps).toEqual({ tileId: "phone:1", session: "s", targets: [], note: TAP_BROWSER_NOTE, locked: null });
    expect(TAP_BROWSER_NOTE).toBe("Taps reach the phone only in Robot Park.");
  });

  it("takes no tap on a host that does not list it, says nothing, and never shows tap as a button", () => {
    expect(viewOf(held({ actions: ACTIONS })).taps).toBeNull();
    const p = viewOf(held()).panel!;
    if (p.borrow.kind !== "yours") throw new Error(p.borrow.kind);
    expect(p.borrow.actions.map((a) => a.name)).toEqual(ACTIONS);
  });

  it("takes no tap on a phone that is restoring, another viewer's, or not opened", () => {
    expect(viewOf(held({ phase: "relaunching" })).taps!.targets).toEqual([]);
    expect(viewOf(held({ phase: "relaunching" })).taps!.note).toBeNull();
    expect(viewOf(held({ borrowed: { until: EPOCH + 60_000, session: "s", viewer: "v-9" } })).taps!.targets).toEqual([]);
    expect(phonesView(input(held(), { openId: null })).taps).toBeNull();
  });

  describe("on an opened phone the viewer does not hold", () => {
    const free = (over: Partial<PhoneTile> = {}, phones: Partial<Phones> = {}) => {
      const ph = phonesOf(2, phones);
      ph.tiles[0] = { ...ph.tiles[0]!, actions: WITH_TAP, ...over };
      return stateWith(ph);
    };
    const boxOf = (v: ReturnType<typeof phonesView>) => v.layout!.phones.find((p) => p.id === "phone:1")!.box!;

    it("says under the screen that taps need a take-over, and sends none", () => {
      const v = viewOf(free());
      expect(TAP_TAKE_OVER_NOTE).toBe("Take over this phone to tap its screen.");
      expect(v.taps).toEqual({ tileId: "phone:1", session: null, targets: [], note: TAP_TAKE_OVER_NOTE, locked: { box: boxOf(v), takeable: true } });
    });

    it("says why it cannot be taken over now, in the panel's own words", () => {
      // another viewer holds it
      const lent = viewOf(free({ borrowed: { until: EPOCH + 60_000, viewer: "v-9" } }));
      if (lent.panel!.borrow.kind !== "lent") throw new Error(lent.panel!.borrow.kind);
      expect(lent.taps).toMatchObject({ session: null, targets: [], note: lent.panel!.borrow.text, locked: { takeable: false } });
      expect(lent.taps!.note).toMatch(/^Borrowed by another viewer until /);
      // it is still restoring
      const restoring = viewOf(free({ phase: "relaunching" }));
      expect(restoring.taps).toMatchObject({ note: "It can be borrowed once it has restored.", locked: { takeable: false } });
      expect(restoring.panel!.borrow).toMatchObject({ kind: "free", note: "It can be borrowed once it has restored." });
      // every phone that may be lent is lent
      const full = viewOf(free({}, { borrow: { cap: 2, lent: 2, next_return_at: null } }));
      expect(full.taps).toMatchObject({ note: "2 of 2 lent now.", locked: { takeable: false } });
      expect(full.panel!.borrow).toMatchObject({ kind: "free", note: expect.stringMatching(/ 2 of 2 lent now\.$/) });
      // the viewer holds another phone
      const ph = phonesOf(2);
      ph.tiles[0] = { ...ph.tiles[0]!, actions: WITH_TAP };
      ph.tiles[1] = { ...ph.tiles[1]!, borrowed: { until: EPOCH + 60_000, session: "s", viewer: "v-1" } };
      expect(viewOf(stateWith(ph)).taps).toMatchObject({ note: "You are using Phone 2. Give it back to take another.", locked: { takeable: false } });
    });

    it("says the page is reconnecting while the coordinator's connection is down, as the banner does", () => {
      const v = viewOf(reduce(free(), { type: "socket", status: "closed", at: EPOCH }));
      expect(v.panel!.borrow).toMatchObject({ kind: "free", button: { disabled: true } });
      expect(RECONNECTING_NOTE).toBe("Reconnecting to the coordinator.");
      expect(v.banner).toBe(`${RECONNECTING_NOTE} The picture still streams straight from the phones; the controls are paused until it is back.`);
      expect(v.taps).toMatchObject({ session: null, targets: [], note: RECONNECTING_NOTE, locked: { takeable: false } });
    });

    it("promises no taps with the browser in front: it says what a holder is told", () => {
      const v = viewOf(free({ front: "browser" }));
      expect(v.taps).toMatchObject({ session: null, targets: [], note: TAP_BROWSER_NOTE, locked: { takeable: true } });
      // a reason the phone cannot be taken over comes first
      const lent = viewOf(free({ front: "browser", borrowed: { until: EPOCH + 60_000, viewer: "v-9" } }));
      expect(lent.taps!.note).toMatch(/^Borrowed by another viewer until /);
    });

    it("marks the line a click pointed at only while that line and its button stand", () => {
      const open = viewOf(free()).taps;
      const ask = askTap(null, open)!;
      expect(ask).toEqual({ tileId: "phone:1", note: TAP_TAKE_OVER_NOTE, takeable: true, n: 1 });
      expect(tapAsked(ask, open)).toBe(1);
      // each further click on the same line counts, so the page restarts its mark
      expect(askTap(ask, open)!.n).toBe(2);
      expect(tapAsked(null, open)).toBe(0);
      // the line says something else, or the phone stopped being takeable: the mark is over
      const over: [string, ClientState][] = [
        ["another viewer took it", free({ borrowed: { until: EPOCH + 60_000, viewer: "v-9" } })],
        ["it restarted", free({ phase: "relaunching" })],
        ["the last phone was lent", free({}, { borrow: { cap: 2, lent: 2, next_return_at: null } })],
        ["the connection dropped", reduce(free(), { type: "socket", status: "closed", at: EPOCH })],
        ["the browser came to the front", free({ front: "browser" })],
        ["the viewer took it over", free({ borrowed: { until: EPOCH + 60_000, session: "s", viewer: "v-1" } })],
      ];
      for (const [why, s] of over) expect(tapAsked(ask, viewOf(s).taps), why).toBe(0);
      expect(tapAsked(ask, phonesView(input(free(), { openId: null })).taps), "closed").toBe(0);
      expect(tapAsked({ ...ask, tileId: "phone:2" }, open), "another phone").toBe(0);
      // a click after the change marks the new line, counted from one
      const lent = viewOf(over[0]![1]).taps;
      expect(askTap(ask, lent)).toMatchObject({ takeable: false, n: 1 });
      // a held phone's screen is not locked: nothing to mark
      expect(askTap(ask, viewOf(over[5]![1]).taps)).toBeNull();
    });

    it("says nothing about taps on a host that does not list them, or with no phone opened", () => {
      expect(viewOf(free({ actions: ACTIONS })).taps).toBeNull();
      expect(phonesView(input(free(), { openId: null })).taps).toBeNull();
    });
  });

  it("tells a viewer about to borrow that taps reach Robot Park", () => {
    const ph = phonesOf(2);
    ph.tiles[0] = { ...ph.tiles[0]!, actions: WITH_TAP };
    const p = phonesView(input(stateWith(ph), { openId: "phone:1" })).panel!;
    expect(p.borrow).toMatchObject({ kind: "free", note: "Fixed actions, and taps on the screen in Robot Park, for 2 min. 0 of 2 lent now." });
    const q = phonesView(input(stateWith(phonesOf(2)), { openId: "phone:1" })).panel!;
    expect(q.borrow).toMatchObject({ kind: "free", note: expect.stringMatching(/^Fixed actions only, /) });
  });

  it("reads the phone's app in front from the snapshot, and none from a coordinator that does not say", () => {
    const raw = JSON.parse(readFileSync(new URL("./fixtures/coordinator.json", import.meta.url), "utf8")) as { views: Record<string, { phones: { tiles: Record<string, unknown>[] } }> };
    const state = structuredClone(raw.views["29_phones"]!);
    const read = () => {
      const m = parseServerMsg(JSON.stringify({ type: "snapshot", version: 1, state }));
      if (m.type !== "snapshot") throw new Error("not a snapshot");
      return m.state.phones!.tiles.map((t) => t.front);
    };
    expect(read()).toEqual(["app", "app"]);
    for (const t of state.phones.tiles) delete t["front"];
    expect(read()).toEqual([null, null]);
    state.phones.tiles[0]!["front"] = "browser";
    state.phones.tiles[1]!["front"] = "app";
    expect(read()).toEqual(["browser", "app"]);
    state.phones.tiles[0]!["front"] = "settings";
    expect(read()).toEqual([null, "app"]);
  });
});

describe("the phones' streams fit the link", () => {
  const asked = (v: ReturnType<typeof phonesView>) => v.plan.direct.map((d) => new URL(d.url!).searchParams.get("q") ?? "std");
  const at = (n: number, over: Partial<PhonesInput> = {}) => phonesView(input(stateWith(phonesOf(n)), over));

  it("asks for every phone at lo first, and at std once the budget holds them all", () => {
    expect(asked(at(2))).toEqual(["lo", "lo"]);
    expect(asked(at(2, { budgetBps: 20_000_000 }))).toEqual(["lo", "lo"]);
    expect(asked(at(2, { budgetBps: 40_000_000 }))).toEqual(["std", "std"]);
    expect(asked(at(4, { budgetBps: 40_000_000 }))).toEqual(["lo", "lo", "lo", "lo"]);
  });

  it("gives an opened phone std on a budget that holds the overview at lo", () => {
    expect(asked(at(4, { budgetBps: 20_000_000 }))).toEqual(["lo", "lo", "lo", "lo"]);
    expect(asked(at(4, { budgetBps: 20_000_000, openId: "phone:2" }))).toEqual(["std"]);
  });

  it("counts a phone's stream at the whole screen it sends: 6.9 Mbit/s at lo and 20 at std", () => {
    const lo = at(4).plan;
    expect(lo.estimatedBps / 4).toBeCloseTo(6.912e6, 0);
    expect(lo.bestBps).toBe(80_000_000);
    expect(at(4, { budgetBps: 80_000_000 }).plan.estimatedBps).toBe(80_000_000);
  });

  it("draws on the even schedule, except a phone this viewer holds, whose taps should show at once", () => {
    expect(at(2).plan.paced).toBe(true);
    expect(at(2, { openId: "phone:1" }).plan.paced).toBe(true);
    const mine = phonesOf(2);
    mine.tiles[0]!.borrowed = { until: EPOCH + 60_000, viewer: "v-1", session: "s-1" };
    expect(phonesView(input(stateWith(mine), { openId: "phone:1" })).plan.paced).toBe(false);
    expect(phonesView(input(stateWith(mine))).plan.paced).toBe(true);
  });
});
