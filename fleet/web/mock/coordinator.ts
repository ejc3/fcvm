// A mock coordinator: the /live socket with hello, snapshots, receipts, clock
// answers and private claim messages, and a fleet whose restarts are timers
// instead of VMs. Restart times are shaped like the measured ones (fcvm about
// 3 s in teardown, restore with a GPU reset, renderer start and first frame;
// EC2 tens of seconds in launch and boot, sometimes after a wait for spot
// capacity), and every number the page shows comes from here. It is not the
// coordinator's design (that is one pure apply function over an event log, in
// Rust); it speaks the shapes fleet/PROTOCOL.md documents for the browser, plus
// the second design review's fields the page assumes (see core/protocol.ts).

import { createReadStream, statSync } from "node:fs";
import http from "node:http";
import path from "node:path";
import { WebSocketServer, type WebSocket } from "ws";
import { DEFAULT_IMAGE_ASPECT, FRAME_RATE, type Half, type Rect } from "../core/protocol.ts";
import { cameraAt, poseAt, projectPoint, sceneT, type Vec3 } from "../core/scene.ts";
import { CADENCES, type MockRenderers } from "./renderer.ts";
import type { PatternScene } from "./pattern.ts";
import { mockLayout } from "./layout.ts";
import { patchOf } from "./patch.ts";
import { MockPhones, type MockPhonesOptions } from "./phones.ts";
import { MockPotato, type MockPotatoOptions } from "./potato.ts";
import { MockMoves } from "./moves.ts";
import { MockWindows, type MockWindowsOptions } from "./windows.ts";
import { MockMinecraft, type MockMinecraftOptions } from "./minecraft.ts";
import { MockRenders, type MockRendersOptions } from "./renders.ts";
import { MockStarts } from "./starts.ts";
import { mockMachines } from "./machine.ts";

export interface CoordinatorOptions {
  port: number;
  /** GPUs live on each side: the image is split in proportion to them. */
  fcvmGpus: number;
  ec2Gpus: number;
  /** GPUs per fcvm host. */
  gpusPerHost: number;
  /** Typical restart times; each restart takes 0.87 to 1.13 (fcvm) or 0.67 to 1.33 (EC2) of these. */
  fcvmRelaunchMs: number;
  ec2RelaunchMs: number;
  /** The owner's cadence: a restart of every GPU this often (0: none), the first one this long after start. */
  raceEverySecs: number;
  firstRaceSecs: number;
  /** After any restart of every GPU, a viewer's "restart now" waits this long. */
  cooldownSecs: number;
  /** Chance that a race's EC2 half first waits for spot capacity, and how long such a wait lasts. */
  capacityWaitProb: number;
  capacityWaitMs: [number, number];
  /** Wall GPUs lent to visitors at most at once, and how long a loan lasts. */
  borrowCap: number;
  claimSecs: number;
  /** How long the directed camera holds on a stop, and flies to the next. */
  holdSecs: number;
  travelSecs: number;
  /** Turnstile site key; null: actions need no check. The mock accepts the token `mock-pass`. */
  turnstileSitekey: string | null;
  /** The GPU memory scrub has shipped: every GPU moving to the next VM is scrubbed and counted. */
  gpuScrub?: boolean;
  /** How often the machines report (5 s by default, the coordinator's). */
  machineMs?: number;
  /** With no visible viewer for this long the fleet sleeps (0: never by itself). */
  sleepAfterSecs?: number;
  /**
   * The coordinator's `--sleep-without-new-viewer`, for the wake rule only (0, the default:
   * no limit, so any visible page wakes a sleeping fleet). The mock does not sleep at it.
   */
  sleepWithoutNewViewerSecs?: number;
  /** The coordinator's `--min-wake-remaining` (default 600). */
  minWakeRemainingSecs?: number;
  /** How long a wake takes, from the first instance requested to every tile rendering. */
  wakeMs?: number;
  /** Where the recording's files are served from at /media (none: /media answers 404). */
  mediaDir?: string;
  /** Words the fake text check refuses. */
  refusedWords: string[];
  /** Phones (phones mode): none unless set. */
  phones?: MockPhonesOptions;
  /** A host running potato players (potato mode): none unless set. */
  potato?: MockPotatoOptions;
  /** Windows sandboxes (windows mode): none unless set. */
  windows?: MockWindowsOptions;
  /** Minecraft servers (minecraft mode), with their view sockets on a port of their own: none unless set. */
  minecraft?: MockMinecraftOptions;
  /** A renders host (pages mode), with its frame socket on a port of its own: none unless set. */
  renders?: MockRendersOptions;
  /** Delay of the fake text check. */
  checkMs: number;
  epochUnixMs: number;
  renderers: MockRenderers;
  /** Seed for the restart times, so a run is repeatable. */
  seed?: number;
  now?: () => number;
}

const IMAGE_ASPECT = DEFAULT_IMAGE_ASPECT;

/** Phases and their shares of a restart, with the timing key each reports. */
const FCVM_PLAN: { phase: string; share: number; key: string }[] = [
  { phase: "stopping", share: 0.1, key: "teardown_ms" },
  { phase: "restoring", share: 0.56, key: "restore_ms" },
  { phase: "starting", share: 0.2, key: "container_ms" },
  { phase: "starting", share: 0.14, key: "first_frame_ms" },
];
/** Of the restore, the GPU reset and driver load (about 0.58 s of a 3 s restart). */
const GPU_SHARE_OF_RESTORE = 0.35;
/** The EC2 driver's timings, as the coordinator's vectors give them: the launch, then boot to first frame. */
const EC2_PLAN: { phase: string; share: number; key: string }[] = [
  { phase: "starting", share: 0.25, key: "launch_ms" },
  { phase: "starting", share: 0.75, key: "ready_ms" },
];
/** The coordinator shows `relaunching` until the agent or EC2 driver reports. */
const RELAUNCHING_MS = 150;
/** A re-tile's rectangles start this many frames (on t = k/30) after it is decided. */
const RETILE_LEAD_FRAMES = 15;
/** A reclaimed host stays in `failures` (and `fleet.hosts`, draining) this long after its tiles leave. */
const RECLAIM_KEPT_MS = 60_000;
/** Races the scoreboard's medians are over. */
const RACES_KEPT = 20;
/** The keys each intent reads from its args: `Intent::arg_keys` in fleet/core/src/event.rs. */
const INTENT_ARG_KEYS: Record<string, readonly string[]> = {
  restart_now: [], wake: [], claim_gpu: [], potato_faster: [], potato_restart: [], renders_clear: [],
  relaunch: ["tile"],
  nudge: ["target"],
  word: ["text", "text_style"],
  light: ["pos", "color"],
  resume_claim: ["token"],
  release_gpu: ["claim"], release_phone: ["claim"], release_windows: ["claim"], release_minecraft: ["claim"],
  claim_camera: ["drag"],
  claim_autopilot: ["on"],
  claim_phone: ["phone"],
  renders_overlay: ["text"],
  renders_transform: ["name"],
  phones_zoom: ["out"],
  phone_action: ["action", "claim", "x", "y"],
  windows_reset: ["slot", "all"], minecraft_reset: ["slot", "all"],
  claim_windows: ["slot"], claim_minecraft: ["slot"], minecraft_fork: ["slot"],
  windows_action: ["action", "claim"],
};

/** Why a claim_gpu without the page's token is refused (src/fleet/coord/live.rs CLAIM_TOKEN_REFUSAL). */
const CLAIM_TOKEN_REFUSAL = "claim_gpu needs args.token: 32 to 128 letters, digits, - or _, made by the page";
/** Why a late viewer's claim_gpu, resume_claim or claim_phone is refused (src/fleet/coord/live.rs LATE_CLAIM). */
const LATE_CLAIM = "this page has no live video now, and a turn needs it";

export const NUDGE_TARGETS: { id: string; label: string; x: number; y: number; zoom: number }[] = [
  { id: "planet", label: "the ringed planet", x: 0.35, y: -0.05, zoom: 1.6 },
  { id: "nebula", label: "the nebula", x: -0.6, y: 0.15, zoom: 1.0 },
  { id: "stars", label: "the star field", x: 1.2, y: -0.4, zoom: 0.7 },
  { id: "words", label: "the viewers' words", x: 0, y: 0, zoom: 1.25 },
];

interface Client {
  ws: WebSocket;
  /** The tab is visible; hidden tabs do not count as viewers. */
  visible: boolean;
  /** The connection's viewer id, as the coordinator gives it. */
  viewer: string;
  /** With Turnstile on, a connection is not a viewer (counted, an arrival, seated) until it passes. */
  verified: boolean;
  /** Its first message said it is no arrival (a seat ticket, or `returning`); kept for when it verifies. */
  returning: boolean;
  claim: ClaimRuntime | null;
  /** Connected while the broadcast took late viewers only: admitted to the broadcast alone. */
  late: boolean;
  /** With `/mock/seats`: the seat it holds and since when, and what its first message said. */
  seat: { since: number } | null;
  /** Another tab of its browser took its seat. */
  moved: boolean;
  browser: string | null;
  waits: boolean;
  /** Its first message asked for patches, and the version it was sent last. */
  patches: boolean;
  holds: number | null;
  /** Its visibility said `minecraft`: it is sent the servers' status rows. */
  minecraft?: boolean;
  /** What its last visibility message said about Starts: absent, true or false. */
  starts?: boolean;
}

interface Act {
  viewer: string;
  id: string;
  name: string;
  args: Record<string, unknown>;
}

interface Receipt {
  type: "receipt";
  id: string;
  outcome: "committed" | "refused";
  reason?: string;
  version: number;
}

interface LastRelaunch {
  clicked_at: number;
  by: string;
  first_frame_at: number | null;
  phases: Record<string, number>;
}

interface TileRuntime {
  id: string;
  half: Half;
  rect: Rect;
  /** The slot behind the tile; null while it has no GPU. */
  slot: string | null;
  index: number;
  host: string | null;
  phase: string;
  generation: number;
  gpu: { sbdf: string; name: string } | null;
  gpuStats: { temp_c: number; power_w: number; util_pct: number } | null;
  lastRelaunch: LastRelaunch | null;
  failure: { kind: string; message: string; retry_at: number | null } | null;
  /** Lent to a visitor: the claim using its GPU, and when it comes back. */
  borrowed: { until: number; claim: ClaimRuntime } | null;
  timer: NodeJS.Timeout | null;
}

interface CameraKey {
  t: number;
  x: number;
  y: number;
  zoom: number;
  /** The intent this key came from. */
  intent?: string;
}

interface ClaimRuntime {
  id: string;
  /** The token the page sent with its claim_gpu, sent back in every claim message. */
  token: string;
  tile: TileRuntime;
  client: Client;
  phase: "restoring" | "running" | "ended";
  clicked_at: number;
  first_frame_at: number | null;
  expires_at: number | null;
  phases: Record<string, number>;
  camera: CameraKey[];
  /** The camera flies the mock's autopilot loop (see `flyMock`); false once the viewer has it. */
  autopilot: boolean;
  /** Scene t at which the loop's phase is 0 while it flies. */
  flightT0: number | null;
  /** Extends the flight's keys while it flies. */
  flightTimer: NodeJS.Timeout | null;
  ended: string | null;
  timer: NodeJS.Timeout | null;
}

/** The mock's autopilot: a 16 s loop of pans and a zoom over the test pattern. */
const MOCK_LOOP_S = 16;
function mockFlight(phase: number): { x: number; y: number; zoom: number } {
  const a = (2 * Math.PI * phase) / MOCK_LOOP_S;
  return { x: 0.35 * Math.sin(a), y: 0.12 * Math.sin(2 * a), zoom: 1.35 + 0.35 * Math.sin(a + 1) };
}

interface Race {
  started_at: number;
  by: string;
  fcvm_done_at: number | null;
  ec2_done_at: number | null;
  fcvm_gpus: number;
  ec2_gpus: number;
  ec2_capacity_wait_ms: number;
  ec2_waiting_since: number | null;
}

function within(outer: Rect, inner: Rect): boolean {
  const e = 1e-9;
  return inner.x >= outer.x - e && inner.y >= outer.y - e && inner.x + inner.w <= outer.x + outer.w + e && inner.y + inner.h <= outer.y + outer.h + e;
}

/** A small deterministic generator, so a mock run is repeatable. */
function rng(seed: number): () => number {
  let s = seed >>> 0;
  return () => {
    s = (s * 1664525 + 1013904223) >>> 0;
    return s / 2 ** 32;
  };
}

function median(xs: number[]): number {
  const s = [...xs].sort((a, b) => a - b);
  const m = Math.floor(s.length / 2);
  return s.length % 2 === 1 ? s[m]! : (s[m - 1]! + s[m]!) / 2;
}

function rgbArray(v: unknown): [number, number, number] | null {
  if (Array.isArray(v) && v.length === 3 && v.every((x) => typeof x === "number" && x >= 0 && x <= 64)) return v as [number, number, number];
  return null;
}

export class MockCoordinator {
  private opts: CoordinatorOptions;
  private now: () => number;
  private rand: () => number;
  private clients = new Set<Client>();
  private nextViewer = 0;
  private tiles: TileRuntime[] = [];
  private hosts: { name: string; draining: boolean }[] = [];
  private receipts = new Map<string, Receipt | Promise<Receipt>>();
  private appliedIds: string[] = [];
  private version = 0;
  private dirty = false;
  private flushTimer: NodeJS.Timeout | null = null;
  private tickTimer: NodeJS.Timeout | null = null;
  private gpuTimer: NodeJS.Timeout | null = null;
  private timers = new Set<NodeJS.Timeout>();
  private server: http.Server;
  private wss: WebSocketServer;
  /** The hosts of the Starts board the state lists (`/mock/starts-hosts`); none: the state has no `starts`. */
  private startsHosts: { host: string; kind: "starts" | "gpu"; url: string | null; v4_url: string | null; rate?: number; key?: string }[] = [];
  /** The Starts machine as `/mock/starts-hosts` last said: the class, its boot, its rate, a shortage. */
  private startsMachine: Record<string, unknown> = { starts_class: false };
  private starts = new MockStarts(Number(process.env["FLEET_MOCK_STARTS_RATE"] ?? 1000) || 1000);
  private moves = new MockMoves();
  private camera: CameraKey[] = [{ t: 0, x: 0, y: 0, zoom: 1 }];
  private timeOfDay = 0.42;
  private words: { text: string; t: number; pos: { x: number; y: number }; text_style: string }[] = [];
  private lights: { pos: { x: number; y: number }; world: Vec3; color: [number, number, number]; t: number }[] = [];
  private race: Race | null = null;
  private races: { fcvm_ms: number; ec2_ms: number; wait_ms: number; fcvm_gpus: number; ec2_gpus: number }[] = [];
  private nextRaceAt: number | null;
  private cooldownUntil: number | null = null;
  /** A test's forced capacity wait for the next race. */
  private forcedWaitMs: number | null = null;
  private nudge: { holding: string | null; nextHoldAt: number; openedAt: number; votes: Map<string, string> };
  private nextClaim = 0;
  private aggregates: { id: string; half: Half; host: string | null; rect: Rect; tiles: string[] }[] = [];
  /** The fcvm GPUs live, by slot number (a host has slots of one block of gpusPerHost). */
  private fcvmSlots: number[] = [];
  private ec2Count = 0;
  /** Which tiling, and the frame (on t = k/30) its rectangles start at. */
  private layout = { generation: 1, from_frame: 0 };
  private failures: (
    | { kind: "host_reclaimed"; host: string; since: number; retiling: boolean }
    | { kind: "gpu_quarantined"; host: string; sbdf: string; error: string; since: number }
  )[] = [];
  private actions: { at: number; viewer: string; id: string; name: string; args: Record<string, unknown>; summary: string; outcome: string }[] = [];
  private offlineUntil = 0;
  private sitekey: string | null;
  private poster: { at: number; jpeg: Promise<Buffer> } | null = null;
  /** `/mock/fault {no_poster}`: answer /poster.jpg as a coordinator that has none yet. */
  private noPoster = false;
  /**
   * Tests: the broadcast the admission message offers (`url`, the playback URL; the page's IVS
   * player is the test's), and whether a viewer connecting now is late. Null: no broadcast, and
   * no admission message, as before the coordinator ran one.
   */
  private broadcast: { url: string; late: boolean } | null = null;
  /** How many pages hold a seat at once (`/mock/seats`), all behind one address; null: everyone. */
  private seats: number | null = null;
  private lockedOut = false;
  private restoresTotal = 0;
  private scrubsTotal = 0;
  /** Unix ms of each restore in the last hour. */
  private restoreTimes: number[] = [];
  private gpuScrub: boolean;
  private power: {
    state: "asleep" | "waking" | "awake";
    asleep_since: number | null;
    woke_at: number | null;
    hosts: { host: string; phases: { phase: string; at: number }[] }[];
    last_wake: { started_at: number; awake_at: number; gpus: number; ms: number } | null;
  } = { state: "awake", asleep_since: null, woke_at: null, hosts: [], last_wake: null };
  /** Hosts whose tiles render again during a wake. */
  private rendering = new Set<string>();
  /** The GPUs each side had when the fleet went to sleep; they join again as the fleet wakes. */
  private slept: { fcvm: number[]; ec2: number } | null = null;
  /**
   * Tests: stay asleep whoever watches, as the coordinator does once nobody new has arrived
   * for an hour. A `wake` lifts it. (`pageWakes` is the rule itself, with a limit set.)
   */
  private holdAsleep = false;
  /** The last arrival: a page connecting for the first time (no ticket, not returning) or a `wake`. */
  private lastArrivalAt: number | null = null;
  /** With no arrival yet the limit counts from here, as the coordinator's does from its start. */
  private readonly startedAt: number;
  private idleSince: number | null = null;
  /** The schedule's next beat, kept while the fleet sleeps. */
  private sleptRaceAt: number | null = null;
  private mediaMissing = false;
  /** Races already added to the scoreboard. */
  private recorded = new WeakSet<Race>();
  private phones: MockPhones | null = null;
  private potato: MockPotato | null = null;
  private machineStep = 0;
  /** `/mock/machines`: no host reports, as while an agent reconnects. */
  private machinesGone = false;
  private machineTimer: NodeJS.Timeout | null = null;
  private windows: MockWindows | null = null;
  private minecraft: MockMinecraft | null = null;
  private renders: MockRenders | null = null;

  constructor(opts: CoordinatorOptions) {
    this.opts = opts;
    this.now = opts.now ?? Date.now;
    this.startedAt = this.now();
    this.rand = rng(opts.seed ?? 1136);
    this.sitekey = opts.turnstileSitekey;
    this.gpuScrub = opts.gpuScrub ?? false;
    for (let k = 1; k <= opts.fcvmGpus; k++) this.fcvmSlots.push(k);
    for (const h of new Set(this.fcvmSlots.map((k) => this.hostOf(k)))) this.hosts.push({ name: h, draining: false });
    this.ec2Count = opts.ec2Gpus;
    this.applyLayout(null);
    const start = this.now();
    if (opts.phones && opts.phones.count > 0) {
      this.phones = new MockPhones(
        opts.phones,
        {
          now: () => this.now(),
          later: (ms, fn) => this.later(ms, fn),
          markDirty: () => this.markDirty(),
          scene: () => this.patternScene(),
          renderers: opts.renderers,
        },
        start,
      );
    }
    if (opts.potato && opts.potato.players > 0) {
      this.potato = new MockPotato(opts.potato, { now: () => this.now(), later: (ms, fn) => this.later(ms, fn), markDirty: () => this.markDirty() });
    }
    if (opts.windows && opts.windows.count > 0) {
      this.windows = new MockWindows(
        opts.windows,
        {
          now: () => this.now(),
          later: (ms, fn) => this.later(ms, fn),
          markDirty: () => this.markDirty(),
          scene: () => this.patternScene(),
          renderers: opts.renderers,
        },
        start,
      );
    }
    if (opts.minecraft && opts.minecraft.count > 0) {
      this.minecraft = new MockMinecraft(opts.minecraft, { now: () => this.now(), later: (ms, fn) => this.later(ms, fn), markDirty: () => this.markDirty() }, start);
    }
    if (opts.renders) {
      this.renders = new MockRenders(opts.renders, {
        now: () => this.now(),
        later: (ms, fn) => this.later(ms, fn),
        markDirty: () => this.markDirty(),
        awake: () => this.power.state === "awake",
        refusedWords: opts.refusedWords,
        checkMs: opts.checkMs,
      });
    }
    this.nextRaceAt = opts.raceEverySecs > 0 ? start + opts.firstRaceSecs * 1000 : null;
    this.nudge = { holding: "planet", nextHoldAt: start + (opts.holdSecs + opts.travelSecs) * 1000, openedAt: start, votes: new Map() };
    const t0 = sceneT(opts.epochUnixMs, start);
    const first = NUDGE_TARGETS[0]!;
    this.camera = [{ t: t0, x: first.x, y: first.y, zoom: first.zoom }];
    this.server = http.createServer((req, res) => this.http(req, res));
    // The client closes an idle connection first: a server that closes one at Node's default
    // 5 s, against fetch's 4 s, raced a test process whose event loop was busy, which then sent
    // on the closed socket and got ECONNRESET (#1348).
    this.server.keepAliveTimeout = 60_000;
    this.server.headersTimeout = 65_000;
    this.wss = new WebSocketServer({ noServer: true, perMessageDeflate: false });
    this.server.on("upgrade", (req, socket, head) => {
      // Node hands an upgraded socket over with no error listener, and a page that goes away
      // resets its pending connects: unheard, that reset ends the whole mock.
      socket.on("error", () => {});
      const url = new URL(req.url ?? "/", "http://mock");
      if (url.pathname === "/starts/v1") {
        this.wss.handleUpgrade(req, socket, head, (ws) => this.starts.connect(ws));
        return;
      }
      if (url.pathname === "/moves/events" || url.pathname === "/moves/vm") {
        this.wss.handleUpgrade(req, socket, head, (ws) => (url.pathname === "/moves/vm" ? this.moves.connectVm(ws) : this.moves.connectDirector(ws)));
        return;
      }
      if (url.pathname !== "/live") {
        socket.end("HTTP/1.1 404 Not Found\r\n\r\n");
        return;
      }
      if (this.now() < this.offlineUntil) {
        socket.end("HTTP/1.1 503 Service Unavailable\r\n\r\n");
        return;
      }
      this.wss.handleUpgrade(req, socket, head, (ws) => this.connect(ws));
    });
  }

  /** Renderer route ids allow no colon. */
  private streamId(id: string): string {
    return id.replace(/[^A-Za-z0-9_-]/g, "-");
  }

  async listen(): Promise<void> {
    await this.minecraft?.listen();
    await this.renders?.listen();
    return new Promise((resolve) => {
      this.server.listen(this.opts.port, () => {
        this.tickTimer = setInterval(() => this.tick(), 250);
        this.gpuTimer = setInterval(() => this.gpuTick(), 2000);
        this.starts.start();
        this.moves.start();
        this.machineTimer = setInterval(() => {
          this.machineStep++;
          const msg = this.machinesMsg();
          for (const c of this.clients) if (c.visible) this.sendTo(c, msg);
        }, this.opts.machineMs ?? 5000);
        resolve();
      });
    });
  }

  /** Tests: the renders host. */
  get rendersMock(): MockRenders | null {
    return this.renders;
  }

  /** Tests: the Minecraft servers, to read a world as its view socket would send it. */
  get minecraftMock(): MockMinecraft | null {
    return this.minecraft;
  }

  get port(): number {
    const a = this.server.address();
    return typeof a === "object" && a ? a.port : this.opts.port;
  }

  private later(ms: number, fn: () => void): NodeJS.Timeout {
    const t = setTimeout(() => {
      this.timers.delete(t);
      fn();
    }, Math.max(0, ms));
    this.timers.add(t);
    return t;
  }

  /** The scene the mock renderers draw. */
  patternScene(): PatternScene {
    return {
      epoch_unix_ms: this.opts.epochUnixMs,
      image_aspect: IMAGE_ASPECT,
      camera: this.camera,
      time_of_day: this.timeOfDay,
      words: this.words.map((w) => ({ text: w.text, pos: w.pos })),
      lights: this.lights.map((l) => ({ pos: l.pos, color: l.color })),
    };
  }

  private scoreboard() {
    const half = (h: Half) => {
      if (this.races.length === 0) return null;
      const last = this.races[this.races.length - 1]!;
      const ms = this.races.map((r) => (h === "fcvm" ? r.fcvm_ms : r.ec2_ms));
      return {
        median_ms: Math.round(median(ms)),
        last_ms: h === "fcvm" ? last.fcvm_ms : last.ec2_ms,
        races: this.races.length,
        measured_on: h === "fcvm" ? last.fcvm_gpus : last.ec2_gpus,
        last_capacity_wait_ms: h === "ec2" ? last.wait_ms : 0,
      };
    };
    return { fcvm: half("fcvm"), ec2: half("ec2") };
  }

  /** The snapshot state, in the shape fleet/PROTOCOL.md gives plus the assumed fields. */
  fleetState() {
    const fcvmGpus = this.tiles.filter((t) => t.half === "fcvm" && t.slot).length;
    const ec2 = this.tiles.filter((t) => t.half === "ec2" && t.slot).length;
    const now = this.now();
    return {
      layout: { ...this.layout, from_t: this.layout.from_frame / FRAME_RATE },
      tiles: this.tiles.map((t) => ({
        id: t.id,
        half: t.half,
        rect: t.rect,
        phase: t.phase,
        slot: t.slot,
        frame_url: t.slot ? this.opts.renderers.frameUrl(t.slot) : null,
        frame_url_v4: t.slot ? this.opts.renderers.frameUrlV4(t.slot) : null,
        gpu: t.gpu,
        host: t.host,
        place: t.host === null ? null : "EC2 in mock-region",
        vm: t.slot ? `fleet-${t.slot}` : null,
        generation: t.slot ? t.generation : null,
        fps: t.phase === "running" ? 30 : null,
        gpu_stats: t.gpuStats,
        error: t.failure && t.failure.kind === "relaunch_failed" ? t.failure.message : null,
        failure: t.failure,
        last_relaunch: t.lastRelaunch,
        borrowed: t.borrowed && { until: t.borrowed.until },
      })),
      fleet: {
        // The renders host is no host of the wall's (PROTOCOL.md, "Pages mode"): never listed here.
        hosts: this.hosts.map((h) => ({ name: h.name, arch: "x86_64", gpus: [], draining: h.draining })),
        gpus: fcvmGpus,
        fcvm_gpus: fcvmGpus,
        ec2_instances: ec2,
        n: this.tiles.length,
        max_tiles: 100,
        standby: [],
        // The mock does not run the hour without a new viewer by itself (tests put it to sleep).
        power: { ...this.power, last_arrival_at: this.lastArrivalAt, sleep_without_arrival_at: this.noArrivalDeadline() },
        ...(this.startsMachine as { starts_class: boolean }),
      },
      borrow: {
        cap: this.opts.borrowCap,
        lent: this.lent().length,
        next_return_at: this.lent().length === 0 ? null : Math.min(...this.lent().map((t) => t.borrowed!.until)),
      },
      scene: {
        epoch_unix_ms: this.opts.epochUnixMs,
        camera: this.camera.map((k) => ({ t: k.t, pos: [k.x, k.y, 0], look: [k.x, k.y, -10], fov_deg: 60 / k.zoom, x: k.x, y: k.y, zoom: k.zoom, ...(k.intent ? { intent: k.intent } : {}) })),
        time_of_day: this.timeOfDay,
        words: this.words.map((w) => ({ text: w.text, t: w.t, text_style: w.text_style })),
        lights: this.lights.map((l) => ({ pos: l.world, color: l.color, t: l.t })),
      },
      image_aspect: IMAGE_ASPECT,
      relaunch_all: this.race && {
        ...this.race,
        fcvm_pending: this.pending("fcvm"),
        ec2_pending: this.pending("ec2"),
      },
      counters: {
        restores: this.restoresTotal,
        restores_last_hour: this.restoreTimes.filter((t) => t > now - 3_600_000).length,
        scrubs: this.scrubsTotal,
        scrub_failures: 0,
      },
      // A reclaimed host is listed for a minute; a quarantined GPU while its host is here.
      failures: this.failures.filter((f) => f.kind === "gpu_quarantined" || f.since > now - RECLAIM_KEPT_MS),
      next_race_at: this.nextRaceAt,
      cooldown_until: this.cooldownUntil !== null && this.cooldownUntil > now ? this.cooldownUntil : null,
      scoreboard: this.scoreboard(),
      nudges: {
        targets: NUDGE_TARGETS.map((x) => ({
          id: x.id,
          label: x.label,
          votes: [...this.nudge.votes.values()].filter((v) => v === x.id).length,
          arrive_at: this.nudge.nextHoldAt + this.opts.travelSecs * 1000,
        })),
        holding: this.nudge.holding,
        holding_label: NUDGE_TARGETS.find((x) => x.id === this.nudge.holding)?.label ?? null,
        next_hold_at: this.nudge.nextHoldAt,
        // The mock decides when the camera leaves, so no next hold is ever decided ahead.
        next: null,
        next_label: null,
        arrive_next_at: null,
        leading: this.leadingStop(),
        opened_at: this.nudge.openedAt,
        closes_at: this.nudge.nextHoldAt,
      },
      viewers: { count: [...this.clients].filter((c) => c.verified).length, active: [...this.clients].filter((c) => c.verified && c.visible).length },
      actions: this.actions,
      aggregates: this.aggregates.map((a) => ({
        ...a,
        frame_url: this.aggregateUp(a) ? this.opts.renderers.frameUrl(this.streamId(a.id)) : null,
        frame_url_v4: this.aggregateUp(a) ? this.opts.renderers.frameUrlV4(this.streamId(a.id)) : null,
      })),
      ...(this.phones ? { phones: this.phones.state() } : {}),
      ...(this.potato ? { potato: this.potato.state() } : {}),
      ...(this.windows ? { windows: this.windows.state() } : {}),
      ...(this.minecraft ? { minecraft: this.minecraft.state() } : {}),
      ...(this.renders?.state() !== undefined ? { renders: this.renders!.state() } : {}),
      ...(this.startsHosts.length > 0 ? { starts: { host: this.startsHosts[0]!.host, url: this.startsHosts[0]!.url, v4_url: this.startsHosts[0]!.v4_url, hosts: this.startsHosts } } : {}),
    };
  }

  get currentVersion(): number {
    return this.version;
  }

  /** How many times an intent id took effect. A duplicate never adds one. */
  appliedCount(id: string): number {
    return this.appliedIds.filter((x) => x === id).length;
  }

  // ---- connections ------------------------------------------------------------

  private connect(ws: WebSocket): void {
    const k = this.nextViewer++;
    const client: Client = { ws, visible: true, viewer: `v-${k + 1}`, verified: this.sitekey === null, returning: false, claim: null, late: this.broadcast?.late ?? false, seat: null, moved: false, browser: null, waits: false, patches: false, holds: null };
    this.clients.add(client);
    this.sendTo(client, { type: "hello", viewer: client.viewer, ...(this.sitekey ? { turnstile: this.sitekey } : {}) });
    // The coordinator sends every connection its admission; the mock sends one when a test asks
    // for a broadcast, when it runs Minecraft servers or a renders host, whose sockets take only a direct token,
    // and with Turnstile on, where a connection is seated only once it passes. With limited seats
    // it comes after the seat message, which says whose browser this is.
    if (this.sendsAdmission() && this.seats === null) this.sendTo(client, this.admissionFor(client));
    // Publish now, to everyone: a change made since the last snapshot belongs to
    // the next version, so the newcomer must not get it under the current one.
    this.dirty = true;
    if (this.flushTimer) clearTimeout(this.flushTimer);
    this.flush();
    this.sendTo(client, this.machinesMsg());
    ws.on("message", (data, isBinary) => {
      if (isBinary) return;
      let parsed: unknown;
      try {
        parsed = JSON.parse(data.toString());
      } catch {
        this.sendTo(client, { type: "error", reason: "message is not JSON" });
        return;
      }
      if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
        this.sendTo(client, { type: "error", reason: "message is not an object" });
        return;
      }
      const m = parsed as Record<string, unknown>;
      if (m["type"] === "ping") {
        this.sendTo(client, { type: "clock", server_unix_ms: this.now(), client_unix_ms: m["client_unix_ms"] });
      } else if (m["type"] === "visibility") {
        const shown = !client.visible && m["visible"] === true;
        client.visible = m["visible"] === true;
        client.minecraft = m["minecraft"] === true;
        client.starts = typeof m["starts"] === "boolean" ? m["starts"] : undefined;
        if (shown) this.sendTo(client, this.machinesMsg());
        this.markDirty();
        if (this.seats !== null) {
          // The mock gives a hidden page's seat back at once; the coordinator holds it for 60 s.
          const had = client.seat !== null;
          if (!client.visible) client.seat = null;
          this.seatWaiting();
          if (had && !client.visible && this.seated().length >= this.seats) this.sendTo(client, { type: "pause" });
        }
      } else if (m["type"] === "take_seat") {
        if (this.seats !== null) this.takeSeat(client);
      } else if (m["type"] === "seat") {
        // The mock seats every verified page; the ticket is not checked. A page with neither a
        // ticket nor a reconnect to report arrives, once it is verified.
        client.returning = typeof m["ticket"] === "string" || m["returning"] === true;
        client.browser = typeof m["browser"] === "string" ? m["browser"] : null;
        client.waits = m["waits"] === true;
        client.patches = m["patches"] === true;
        if (this.seats !== null) {
          if (client.verified && this.seated().length < this.seats) this.seat(client);
          this.sendTo(client, this.admissionFor(client));
        }
        if (!client.returning && client.verified) {
          this.lastArrivalAt = this.now();
          this.markDirty();
        }
      } else if (m["type"] === "playback") {
        // A fresh admission, as the coordinator answers a player whose token is used.
        if (this.broadcast || this.minecraft) this.sendTo(client, this.admissionFor(client));
      } else if (m["type"] === "verify") {
        const ok = this.sitekey === null || m["token"] === "mock-pass";
        const joins = ok && !client.verified;
        if (ok) client.verified = true;
        this.sendTo(client, { type: "verified", ok, ...(ok ? {} : { reason: "the check did not pass" }) });
        if (joins) {
          // Admitted now: seated, and an arrival unless it said it is returning.
          if (this.sendsAdmission()) this.sendTo(client, this.admissionFor(client));
          if (!client.returning) this.lastArrivalAt = this.now();
          this.markDirty();
        }
      } else if (m["type"] === "intent" && typeof m["id"] === "string" && typeof m["name"] === "string") {
        const args = typeof m["args"] === "object" && m["args"] !== null ? (m["args"] as Record<string, unknown>) : {};
        void this.intent(client, m["id"], m["name"], args);
      } else {
        this.sendTo(client, { type: "error", reason: "unknown message" });
      }
    });
    ws.on("close", () => {
      this.clients.delete(client);
      if (client.claim && client.claim.phase !== "ended") this.endClaim(client.claim, "The viewer left.");
      this.phones?.left(client.viewer);
      this.windows?.left(client.viewer);
      this.minecraft?.left(client.viewer);
      this.seatWaiting();
      this.markDirty();
    });
    ws.on("error", () => {});
  }

  private seated(): Client[] {
    return [...this.clients].filter((c) => c.seat !== null);
  }

  private seat(c: Client): void {
    c.seat = { since: this.now() };
    c.moved = false;
  }

  /** Free seats go to the visible pages that wait for one, as the coordinator's tick gives them. */
  private seatWaiting(): void {
    if (this.seats === null) return;
    for (const c of this.clients) {
      if (this.seated().length >= this.seats) return;
      if (c.seat !== null || !c.visible || !c.verified || !c.waits) continue;
      this.seat(c);
      this.sendTo(c, this.admissionFor(c));
    }
  }

  /** The coordinator's `take_seat`: a free seat, or the one the same browser has held longest. */
  private machinesMsg() {
    if (this.machinesGone) return { type: "machines" as const, at: this.now(), hosts: [] };
    const slots = new Map<number, number>();
    for (const k of this.fcvmSlots) slots.set(this.hostNumber(k), (slots.get(this.hostNumber(k)) ?? 0) + 1);
    return mockMachines({
      now: this.now(),
      step: this.machineStep,
      gpuHosts: [...slots].sort(([a], [b]) => a - b).map(([host, n]) => ({ host, slots: n })),
      phones: this.opts.phones?.count ?? 0,
      startsKeys: this.startsHosts.flatMap((h) => (h.key === undefined ? [] : [h.key])),
      cpuModes: [
        ...(this.opts.potato ? [{ mode: "potato", vms: this.opts.potato.players }] : []),
        ...(this.opts.windows ? [{ mode: "windows", vms: this.opts.windows.count }] : []),
        ...(this.opts.minecraft ? [{ mode: "minecraft", vms: this.opts.minecraft.count }] : []),
        ...(this.opts.renders ? [{ mode: "pages", vms: null }] : []),
        { mode: "starts", vms: null },
      ],
    });
  }

  private takeSeat(c: Client): void {
    if (c.seat === null && this.seated().length >= this.seats!) {
      const own = this.seated().filter((x) => x.browser !== null && x.browser === c.browser).sort((a, b) => a.seat!.since - b.seat!.since)[0];
      if (own === undefined) {
        this.sendTo(c, this.admissionFor(c));
        return;
      }
      own.seat = null;
      own.moved = true;
      this.seat(c);
      this.sendTo(own, this.admissionFor(own));
    }
    if (c.seat === null) this.seat(c);
    this.sendTo(c, this.admissionFor(c));
  }

  private sendsAdmission(): boolean {
    return this.broadcast !== null || this.minecraft !== null || this.renders !== null || this.sitekey !== null || this.lockedOut;
  }

  /** The admission message (PROTOCOL.md, "admission"): a seat and a direct token, or for a late viewer the broadcast alone. */
  private admissionFor(c: Client): Record<string, unknown> {
    const expires = this.now() + 600_000;
    const unseated = c.late || !c.verified || this.lockedOut || (this.seats !== null && c.seat === null);
    const movable = unseated && c.verified && c.browser !== null && this.seated().some((x) => x.browser === c.browser);
    const reason = !c.verified
      ? "One check first, then the live video."
      : c.late
        ? "All 500 places for live video are taken."
        : c.moved
          ? "You moved the live video to another tab."
          : `${this.seats} pages on your network are showing live video, the most one network may have.${movable ? " One of them is another tab of yours." : ""}`;
    return {
      type: "admission",
      seat: unseated ? null : `mock-seat-${c.viewer}`,
      locked: unseated,
      reason: unseated ? reason : null,
      direct: unseated ? null : { value: `v1.${Math.floor(expires / 1000)}.${c.viewer}.mock`, expires_at: expires },
      broadcast: this.broadcast ? { value: this.playbackUrl(this.broadcast.url), expires_at: expires } : null,
      seat_free: false,
      movable,
      capacity: null,
      verify: !c.verified,
    };
  }

  /** Signed playback tokens issued so far, so each signed admission carries a token of its own. */
  private playbackTokens = 0;

  /**
   * A signed URL (`token=`) with a new token, as the coordinator signs a single-use token for
   * every admission; an open URL as it is.
   */
  private playbackUrl(url: string): string {
    if (!/[?&]token=/.test(url)) return url;
    const token = `mock-${++this.playbackTokens}`;
    return url.replace(/([?&]token=)[^&]*/, `$1${token}`);
  }

  private sendTo(c: Client, msg: unknown): void {
    if (c.ws.readyState === c.ws.OPEN) c.ws.send(JSON.stringify(msg));
  }

  /** Changes made now land in the next version; snapshots go out coalesced. */
  private markDirty(): number {
    if (!this.dirty) {
      this.dirty = true;
      // At most one snapshot every 50 ms, as the coordinator sends them.
      this.flushTimer = setTimeout(() => this.flush(), 50);
    }
    return this.version + 1;
  }

  private flush(): void {
    this.flushTimer = null;
    if (!this.dirty) return;
    this.dirty = false;
    this.version += 1;
    // As it goes over the wire: no `undefined`, and nothing a later change could reach into.
    const state = JSON.parse(JSON.stringify(this.fleetState())) as Record<string, unknown>;
    const version = this.version;
    const whole = JSON.stringify({ type: "snapshot", version, state });
    const patch = this.sent === null ? null : patchOf(this.sent.state, state);
    const patched = patch === null || this.sent === null ? whole : JSON.stringify({ type: "patch", version, since: this.sent.version, set: patch });
    for (const c of this.clients) {
      if (c.ws.readyState !== c.ws.OPEN) continue;
      // Every client open at the last flush was sent that version.
      c.ws.send(c.patches && c.holds === this.sent?.version ? patched : whole);
      c.holds = version;
    }
    this.sent = { version, state };
  }

  /** The version every open client was sent last, for the patch to the next. */
  private sent: { version: number; state: Record<string, unknown> } | null = null;

  // ---- intents ----------------------------------------------------------------

  private async intent(client: Client, id: string, name: string, args: Record<string, unknown>): Promise<void> {
    // A late viewer holds no direct token, and a private GPU or a borrowed phone is a direct
    // stream: the coordinator refuses both before anything else, a repeated intent id included
    // (its receipt is not looked up), and records nothing (src/fleet/coord/live.rs, LATE_CLAIM).
    if (client.late && (name === "claim_gpu" || name === "resume_claim" || name === "claim_phone" || name === "claim_windows" || name === "claim_minecraft")) {
      this.sendTo(client, { type: "receipt", id, outcome: "refused", reason: LATE_CLAIM, version: 0 });
      return;
    }
    // A claim without the page's token is refused unrecorded once the connection is verified,
    // as the coordinator does (live.rs `claim_token`), before its receipt is looked up.
    if (client.verified && name === "claim_gpu" && !(typeof args["token"] === "string" && /^[A-Za-z0-9_-]{32,128}$/.test(args["token"]))) {
      this.sendTo(client, { type: "receipt", id, outcome: "refused", reason: CLAIM_TOKEN_REFUSAL, version: 0 });
      return;
    }
    const seen = this.receipts.get(id);
    if (seen) {
      this.sendTo(client, await seen);
      return;
    }
    const act = { viewer: client.viewer, id, name, args };
    const p = client.verified ? this.apply(act, client) : Promise.resolve(this.refuse(act, "verify first"));
    this.receipts.set(id, p);
    const r = await p;
    this.receipts.set(id, r);
    this.sendTo(client, r);
  }

  private log(c: Act, summary: string, outcome: string): void {
    // An action shows what was parsed and committed (fleet-core apply.rs): a refused intent
    // shows `{}`, a committed one only the keys its name reads, a claim's and a resume's
    // args are the claim's token, which only its viewer holds, and a name that is not an
    // intent shows as `unknown` with a fixed summary, and a refused intent's summary is
    // `<name> refused` (its reason goes to the receipt only).
    const keys = Object.hasOwn(INTENT_ARG_KEYS, c.name) ? INTENT_ARG_KEYS[c.name] : undefined;
    const hidden = !keys || outcome !== "committed" || c.name === "claim_gpu" || c.name === "resume_claim";
    const args: Record<string, unknown> = {};
    if (!hidden) {
      for (const k of keys) {
        const v = c.args[k];
        if (v === undefined) continue;
        if (k === "drag" && typeof v === "object" && v !== null) {
          const drag: Record<string, unknown> = {};
          for (const n of ["yaw_deg", "pitch_deg", "dive"]) if (n in v) drag[n] = (v as Record<string, unknown>)[n];
          args[k] = drag;
        } else args[k] = v;
      }
    }
    const name = keys ? c.name : "unknown";
    this.actions = [...this.actions, { at: this.now(), viewer: c.viewer, id: c.id, name, args, summary: !keys ? "unknown intent" : outcome === "refused" ? `${c.name} refused` : summary, outcome }].slice(-50);
  }

  private refuse(c: Act, reason: string): Receipt {
    this.log(c, reason, "refused");
    return { type: "receipt", id: c.id, outcome: "refused", reason, version: this.markDirty() };
  }

  private committed(c: Act, summary: string): Receipt {
    this.appliedIds.push(c.id);
    this.log(c, summary, "committed");
    return { type: "receipt", id: c.id, outcome: "committed", version: this.markDirty() };
  }

  private sceneNow(): number {
    return sceneT(this.opts.epochUnixMs, this.now());
  }

  private raceRunning(): boolean {
    return this.race !== null && (this.race.fcvm_done_at === null || this.race.ec2_done_at === null);
  }

  private async apply(c: Act, client: Client): Promise<Receipt> {
    const { name, args } = c;
    switch (name) {
      case "relaunch": {
        const want = String(args["tile"]);
        const r = this.tiles.find((t) => t.id === want || t.slot === want);
        if (!r) return this.refuse(c, `no tile ${want}`);
        if (!r.slot) return this.refuse(c, `no GPU behind ${r.id}`);
        if (this.raceRunning()) return this.refuse(c, "a restart of every GPU is running");
        if (r.phase !== "running") return this.refuse(c, `${r.id} is not running`);
        this.relaunch(r, c.viewer, 0);
        return this.committed(c, `relaunch ${r.slot}`);
      }
      case "wake": {
        // An arrival: it wakes a fleet held asleep.
        this.lastArrivalAt = this.now();
        this.holdAsleep = false;
        this.wake();
        return this.committed(c, "wake");
      }
      case "restart_now": {
        if (this.raceRunning()) return this.refuse(c, "a restart of every GPU is already running");
        const now = this.now();
        if (this.cooldownUntil !== null && now < this.cooldownUntil) {
          return this.refuse(c, `the next restart is allowed in ${Math.ceil((this.cooldownUntil - now) / 1000)} s`);
        }
        const n = this.startRace(c.viewer);
        return this.committed(c, `relaunch all (${n} tiles)`);
      }
      case "nudge": {
        const target = NUDGE_TARGETS.find((x) => x.id === args["target"]);
        if (!target) return this.refuse(c, "no such stop");
        this.nudge.votes.set(c.viewer, target.id);
        return this.committed(c, `nudge ${target.id}`);
      }
      case "word": {
        const text = typeof args["text"] === "string" ? args["text"].replace(/\s+/g, " ").trim() : "";
        // The sender's style: lockup unless they picked another.
        const style = args["text_style"] ?? "lockup";
        if (style !== "lockup" && style !== "skywriting" && style !== "landmark") return this.refuse(c, "text_style is lockup, skywriting or landmark");
        await new Promise((r) => setTimeout(r, this.opts.checkMs));
        if (text.length === 0 || text.length > 28) return this.refuse(c, "a word is 1 to 28 characters");
        const bad = !/^[A-Za-z0-9 .,!?'-]+$/.test(text) || this.opts.refusedWords.some((w) => text.toLowerCase().includes(w.toLowerCase()));
        if (bad) return this.refuse(c, "the text check refused it");
        const t = this.sceneNow();
        const cam = cameraAt(this.camera, t);
        const k = this.words.length;
        const ang = k * 2.4;
        const rad = 0.25 + 0.12 * (k % 4);
        const pos = { x: (cam["x"] ?? 0) + Math.cos(ang) * rad * 1.6, y: (cam["y"] ?? 0) + Math.sin(ang) * rad - 0.1 };
        this.words = [...this.words, { text, t, pos, text_style: style }].slice(-16);
        // The action shows the parsed text and style, as the coordinator's does.
        return this.committed({ ...c, args: { text, text_style: style } }, `word ${JSON.stringify(text)}`);
      }
      case "light": {
        const pos = args["pos"];
        const color = rgbArray(args["color"]);
        if (!Array.isArray(pos) || pos.length !== 3 || !pos.every((x) => typeof x === "number" && Number.isFinite(x))) {
          return this.refuse(c, "a light's pos is [x, y, z]");
        }
        if (!color) return this.refuse(c, "a light's color is [r, g, b]");
        // The mock's world is flat: it shows the light where it appears on the image.
        const t = this.sceneNow();
        const keys = this.fleetState().scene.camera;
        const pose = poseAt(keys, t);
        const at = pose ? projectPoint(pose, pos as Vec3, IMAGE_ASPECT) : null;
        if (!at) return this.refuse(c, "the light is behind the camera");
        const cam = cameraAt(this.camera, t);
        const zoom = cam["zoom"] ?? 1;
        const world = { x: ((at.u - 0.5) * IMAGE_ASPECT) / zoom + (cam["x"] ?? 0), y: (at.v - 0.5) / zoom + (cam["y"] ?? 0) };
        this.lights = [...this.lights, { pos: world, world: pos as Vec3, color, t }].slice(-32);
        return this.committed(c, "light");
      }
      case "claim_gpu": {
        if (client.claim && client.claim.phase !== "ended") return this.refuse(c, "you already have one");
        const token = c.args["token"] as string;
        const lent = this.lent();
        if (lent.length >= this.opts.borrowCap) {
          const back = Math.min(...lent.map((t) => t.borrowed!.until));
          return this.refuse(c, `all ${this.opts.borrowCap} GPUs we lend are out; the next comes back in ${Math.max(1, Math.ceil((back - this.now()) / 1000))} s`);
        }
        if (this.raceRunning()) return this.refuse(c, "a restart of every GPU is running; try again when it is done");
        const tile = [...this.tiles].reverse().find((t) => t.half === "fcvm" && t.slot && t.phase === "running" && !t.borrowed);
        if (!tile) return this.refuse(c, "no fcvm GPU is streaming to lend");
        this.startClaim(client, tile, token);
        return this.committed(c, `claim ${tile.slot}`);
      }
      case "release_gpu": {
        const cl = client.claim;
        if (!cl || cl.phase === "ended") return this.refuse(c, "you have no GPU to give back");
        this.endClaim(cl, "You gave the GPU back.");
        return this.committed(c, `release ${cl.tile.slot}`);
      }
      case "claim_autopilot": {
        const cl = client.claim;
        if (!cl || cl.phase === "ended") return this.refuse(c, "claim_autopilot needs a GPU of your own (claim_gpu)");
        if (typeof args["on"] !== "boolean") return this.refuse(c, "args.on must be true or false");
        if (args["on"] === cl.autopilot) return this.committed(c, `autopilot already ${cl.autopilot ? "on" : "off"}`);
        if (args["on"]) {
          cl.autopilot = true;
          if (cl.phase === "running") this.flyMock(cl, this.sceneNow() + 1);
        } else {
          this.stopMockFlight(cl, this.sceneNow());
        }
        this.pushClaim(cl);
        return this.committed(c, `autopilot ${cl.autopilot ? "on" : "off"}`);
      }
      case "claim_camera": {
        const cl = client.claim;
        if (!cl || cl.phase !== "running") return this.refuse(c, "you have no GPU streaming");
        // A drag takes the camera from the autopilot where it is.
        if (cl.autopilot) this.stopMockFlight(cl, this.sceneNow());
        const drag = args["drag"] as Record<string, unknown> | undefined;
        const num = (k: string) => (typeof drag?.[k] === "number" ? (drag[k] as number) : 0);
        const yaw = num("yaw_deg");
        const pitch = num("pitch_deg");
        const dive = num("dive");
        if (!drag || ![yaw, pitch, dive].every(Number.isFinite)) return this.refuse(c, "camera drag is yaw_deg, pitch_deg, dive");
        const t = this.sceneNow();
        // A move still easing in is the base for the next one, so drags that
        // arrive together add up.
        const last = cl.camera[cl.camera.length - 1]!;
        const easing = last.t > t;
        const now = cameraAt(cl.camera, t);
        const cur = easing ? last : { t, x: now["x"] ?? 0, y: now["y"] ?? 0, zoom: now["zoom"] ?? 1 };
        const next: CameraKey = {
          t: Math.max(t, cur.t) + 0.05,
          x: cur.x + ((yaw / 90) * IMAGE_ASPECT) / cur.zoom,
          y: cur.y - pitch / 50 / cur.zoom,
          zoom: Math.min(6, Math.max(0.35, cur.zoom * Math.exp(dive * 0.2))),
          intent: c.id,
        };
        const kept = cl.camera.filter((k) => k.t >= t - 2).slice(-4);
        cl.camera = easing ? [...kept, next] : [...kept.filter((k) => k.t <= t), { t, x: cur.x, y: cur.y, zoom: cur.zoom }, next];
        this.pushClaim(cl);
        return this.committed(c, "claim camera");
      }
      case "renders_overlay":
      case "renders_transform":
      case "renders_clear": {
        const reply = { refuse: (r: string) => this.refuse(c, r), committed: (s: string) => this.committed(c, s) };
        if (!this.renders) return this.refuse(c, "no host runs the pages now");
        return (await this.renders.apply<Receipt>(c.viewer, name, args, reply))!;
      }
      default: {
        const reply = { refuse: (r: string) => this.refuse(c, r), committed: (s: string) => this.committed(c, s) };
        const phone = this.phones?.apply<Receipt>(c.viewer, name, args, reply);
        const potato = phone ?? this.potato?.apply<Receipt>(c.viewer, name, reply);
        const windows = potato ?? this.windows?.apply<Receipt>(c.viewer, name, args, reply);
        const minecraft = windows ?? this.minecraft?.apply<Receipt>(c.viewer, name, args, reply);
        return minecraft ?? this.refuse(c, `unknown intent "${name}"`);
      }
    }
  }

  // ---- restarts ---------------------------------------------------------------

  private pending(h: Half): number {
    const ra = this.race;
    if (!ra) return 0;
    return this.tiles.filter((t) => t.half === h && t.slot && !t.borrowed && !((t.lastRelaunch?.first_frame_at ?? 0) >= ra.started_at && t.phase === "running")).length;
  }

  private lent(): TileRuntime[] {
    return this.tiles.filter((t) => t.borrowed !== null);
  }

  /** A restart of every GPU. Returns how many tiles it restarts. */
  private startRace(by: string): number {
    const now = this.now();
    // A tile lent to a visitor sits the race out.
    const live = this.tiles.filter((t) => t.slot && !t.borrowed);
    const p = this.rand();
    const waitMs =
      this.forcedWaitMs ??
      (p < this.opts.capacityWaitProb ? Math.round(this.opts.capacityWaitMs[0] + this.rand() * (this.opts.capacityWaitMs[1] - this.opts.capacityWaitMs[0])) : 0);
    this.forcedWaitMs = null;
    this.race = {
      started_at: now,
      by,
      fcvm_done_at: null,
      ec2_done_at: null,
      fcvm_gpus: live.filter((t) => t.half === "fcvm").length,
      ec2_gpus: live.filter((t) => t.half === "ec2").length,
      ec2_capacity_wait_ms: 0,
      ec2_waiting_since: waitMs > 0 ? now : null,
    };
    this.cooldownUntil = now + this.opts.cooldownSecs * 1000;
    for (const r of live) this.relaunch(r, by, r.half === "ec2" ? waitMs : 0);
    if (waitMs > 0) {
      const race = this.race;
      this.later(waitMs, () => {
        if (this.race !== race) return;
        race.ec2_capacity_wait_ms = waitMs;
        race.ec2_waiting_since = null;
        this.markDirty();
      });
    }
    // A half with nothing to restart is done at once.
    if (this.race.fcvm_gpus === 0) this.race.fcvm_done_at = now;
    if (this.race.ec2_gpus === 0) this.race.ec2_done_at = now;
    // A half done at once records nothing; a race with neither half is not a race.
    this.markDirty();
    return live.length;
  }

  private relaunch(r: TileRuntime, by: string, waitMs: number): void {
    if (r.timer) clearTimeout(r.timer);
    r.generation += 1;
    r.failure = null;
    const gen = r.generation;
    const clickedAt = this.now();
    const fc = r.half === "fcvm";
    const spread = fc ? 0.26 : 0.66;
    const total = (fc ? this.opts.fcvmRelaunchMs : this.opts.ec2RelaunchMs) * (1 - spread / 2 + spread * this.rand());
    const plan = (fc ? FCVM_PLAN : EC2_PLAN).map((p) => ({ ...p, ms: Math.round(total * p.share) }));
    const phases: Record<string, number> = waitMs > 0 ? { capacity_wait_ms: waitMs } : {};
    r.phase = "relaunching";
    r.lastRelaunch = { clicked_at: clickedAt, by, first_frame_at: null, phases: {} };
    this.opts.renderers.setAvailable(r.slot!, false);
    this.markDirty();
    let i = 0;
    const step = () => {
      if (r.generation !== gen) return;
      const p = plan[i]!;
      phases[p.key] = p.ms;
      if (fc && p.key === "restore_ms") {
        phases["gpu_ms"] = Math.round(p.ms * GPU_SHARE_OF_RESTORE);
        phases["ack_ms"] = p.ms - 40;
      }
      i += 1;
      if (i < plan.length) {
        r.phase = plan[i]!.phase;
        r.lastRelaunch = { clicked_at: clickedAt, by, first_frame_at: null, phases: { ...phases } };
        this.markDirty();
        r.timer = setTimeout(step, plan[i]!.ms);
        return;
      }
      r.timer = null;
      const done = this.now();
      phases["total_ms"] = done - clickedAt;
      this.opts.renderers.setAvailable(r.slot!, true);
      r.phase = "running";
      r.lastRelaunch = { clicked_at: clickedAt, by, first_frame_at: done, phases: { ...phases } };
      if (fc) this.countRestore(done);
      this.checkRace();
      this.wakeCheck();
      this.markDirty();
    };
    const begin = () => {
      if (r.generation !== gen) return;
      r.phase = plan[0]!.phase;
      this.markDirty();
      r.timer = setTimeout(step, Math.max(0, plan[0]!.ms - RELAUNCHING_MS));
    };
    r.timer = setTimeout(() => {
      if (r.generation !== gen) return;
      if (waitMs > 0) {
        // Spot capacity refused: the instance waits before it is launched.
        r.phase = "waiting_capacity";
        this.markDirty();
        r.timer = setTimeout(begin, Math.max(0, waitMs - RELAUNCHING_MS));
      } else {
        begin();
      }
    }, RELAUNCHING_MS);
  }

  private checkRace(): void {
    const ra = this.race;
    if (!ra) return;
    const now = this.now();
    if (ra.fcvm_done_at === null && this.pending("fcvm") === 0) ra.fcvm_done_at = now;
    if (ra.ec2_done_at === null && this.pending("ec2") === 0) ra.ec2_done_at = now;
    if (ra.fcvm_done_at !== null && ra.ec2_done_at !== null && !this.recorded.has(ra)) {
      this.recorded.add(ra);
      const wait = ra.ec2_capacity_wait_ms;
      this.races = [
        ...this.races,
        {
          fcvm_ms: ra.fcvm_done_at - ra.started_at,
          ec2_ms: ra.ec2_done_at - ra.started_at - wait,
          wait_ms: wait,
          fcvm_gpus: ra.fcvm_gpus,
          ec2_gpus: ra.ec2_gpus,
        },
      ].slice(-RACES_KEPT);
    }
  }

  /** A GPU VM restored: its GPU came from the VM before it, so with the scrub shipped it was scrubbed on the way. */
  private countRestore(at: number): void {
    this.restoresTotal += 1;
    if (this.gpuScrub) this.scrubsTotal += 1;
    this.restoreTimes = [...this.restoreTimes.filter((t) => t > at - 3_600_000), at];
  }

  // ---- the clock: the owner's cadence, the directed camera, retries ----------------

  private statusTicks = 0;

  private tick(): void {
    const now = this.now();
    // Once a second: every host's Minecraft status rows, to the pages that asked for them.
    if (this.minecraft && ++this.statusTicks % 4 === 0) {
      const asked = [...this.clients].filter((c) => c.minecraft === true);
      if (asked.length > 0) for (const m of this.minecraft.statusMessages()) for (const c of asked) this.sendTo(c, m);
    }
    this.powerTick(now);
    if (this.nextRaceAt !== null && now >= this.nextRaceAt) {
      // Skip a beat that falls inside a running race.
      if (!this.raceRunning()) {
        // The cadence is not an intent: the race's `by` says so, and `actions` has nothing.
        this.startRace("schedule");
      }
      const every = this.opts.raceEverySecs * 1000;
      // No cadence: a beat set by hand fires once.
      if (every <= 0) this.nextRaceAt = null;
      else while (this.nextRaceAt <= now) this.nextRaceAt += every;
      this.markDirty();
    }
    if (now >= this.nudge.nextHoldAt) this.nextStop(now);
    for (const t of this.tiles) {
      if (t.failure?.kind === "relaunch_failed" && t.failure.retry_at !== null && now >= t.failure.retry_at && t.slot) {
        this.relaunch(t, "retry", 0);
      }
    }
  }

  /** The stop with the most votes (ties: the next in order). */
  private leadingStop(): string {
    const order = NUDGE_TARGETS.map((x) => x.id);
    const cur = this.nudge.holding === null ? -1 : order.indexOf(this.nudge.holding);
    const counts = new Map<string, number>();
    for (const v of this.nudge.votes.values()) counts.set(v, (counts.get(v) ?? 0) + 1);
    let best = order[(cur + 1) % order.length]!;
    let bestVotes = counts.get(best) ?? 0;
    for (let k = 1; k <= order.length; k++) {
      const id = order[(cur + k) % order.length]!;
      const n = counts.get(id) ?? 0;
      if (n > bestVotes) {
        best = id;
        bestVotes = n;
      }
    }
    return best;
  }

  /** Where the camera holds for a stop: the viewers' words stop is the latest word. */
  private stopPose(target: (typeof NUDGE_TARGETS)[number]): { x: number; y: number; zoom: number } {
    const words = target.id === "words" && this.words.length > 0 ? this.words[this.words.length - 1]!.pos : null;
    return { x: words?.x ?? target.x, y: words?.y ?? target.y, zoom: target.zoom };
  }

  /** The camera leaves for the leading stop. */
  private nextStop(now: number): void {
    const best = this.leadingStop();
    const target = NUDGE_TARGETS.find((x) => x.id === best)!;
    const t = sceneT(this.opts.epochUnixMs, now);
    const here = cameraAt(this.camera, t);
    this.camera = [
      ...this.camera.filter((k) => k.t < t && k.t >= t - 30).slice(-2),
      { t, x: here["x"] ?? 0, y: here["y"] ?? 0, zoom: here["zoom"] ?? 1 },
      { t: t + this.opts.travelSecs, ...this.stopPose(target) },
    ];
    this.nudge = { holding: best, nextHoldAt: now + (this.opts.holdSecs + this.opts.travelSecs) * 1000, openedAt: now, votes: new Map() };
    this.markDirty();
  }

  // ---- the tiling ---------------------------------------------------------------------

  private hostNumber(slot: number): number {
    return 1 + Math.floor((slot - 1) / this.opts.gpusPerHost);
  }

  private hostOf(slot: number): string {
    return `mock-host-${this.hostNumber(slot)}`;
  }

  private newTile(half: Half, k: number, rect: Rect, running: boolean): TileRuntime {
    const slot = half === "fcvm" ? `slot-${k}` : `ec2-${k}`;
    return {
      id: `${half}:${k}`,
      half,
      rect,
      slot,
      index: k,
      host: half === "fcvm" ? `g4dn.metal · ${this.hostOf(k)}` : `g4dn.xlarge · mock-i-${String(k).padStart(4, "0")}`,
      phase: running ? "running" : "relaunching",
      generation: 1,
      gpu: { sbdf: half === "fcvm" ? `0000:${(0x18 + k).toString(16)}:00.0` : "0000:00:1e.0", name: "Tesla T4" },
      gpuStats: { temp_c: 55, power_w: 60, util_pct: 90 },
      lastRelaunch: null,
      failure: null,
      borrowed: null,
      timer: null,
    };
  }

  /**
   * Lay the tiles out for the GPUs live: each side as wide as its share. With
   * `atT` (a re-tile), the renderers switch to the new rectangles at that scene t,
   * new GPUs start, and the streams of GPUs that left close after it.
   */
  private applyLayout(atT: number | null): void {
    const r = this.opts.renderers;
    const slots = [...this.fcvmSlots].sort((a, b) => a - b);
    const byHost = new Map<string, number[]>();
    for (const k of slots) byHost.set(this.hostOf(k), [...(byHost.get(this.hostOf(k)) ?? []), k]);
    const lay = mockLayout([...byHost].map(([host, ks]) => ({ host, gpus: ks.length })), this.ec2Count, IMAGE_ASPECT);
    const old = new Map(this.tiles.map((t) => [t.id, t]));
    const next: TileRuntime[] = [];
    const place = (half: Half, k: number, rect: Rect) => {
      const id = `${half}:${k}`;
      const t = old.get(id);
      if (t) {
        old.delete(id);
        t.rect = rect;
        if (atT === null) r.setTile(t.slot!, rect);
        else r.retile(t.slot!, rect, atT);
        next.push(t);
      } else {
        const t2 = this.newTile(half, k, rect, atT === null);
        r.setTile(t2.slot!, rect);
        r.setAvailable(t2.slot!, true);
        next.push(t2);
        // A GPU that joins starts its VM like any restart.
        if (atT !== null) this.relaunch(t2, "join", 0);
      }
    };
    for (const h of lay.hosts) byHost.get(h.host)!.forEach((k, i) => place("fcvm", k, h.rects[i]!));
    lay.ec2.forEach((rect, i) => place("ec2", i + 1, rect));
    // GPUs that left: their streams keep the old tiling's frames until the page swaps.
    for (const t of old.values()) {
      if (t.timer) clearTimeout(t.timer);
      t.timer = null;
      const slot = t.slot!;
      if (atT === null) r.removeTile(slot);
      // Unless the GPU came back meanwhile.
      else this.later(this.msUntil(atT) + 5000, () => {
        if (!this.tiles.some((x) => x.slot === slot)) r.removeTile(slot);
      });
    }
    this.tiles = next;
    const black = (rect: Rect) => () => this.tiles.filter((t) => t.phase !== "running" && within(rect, t.rect)).map((t) => t.rect);
    const aggs = [
      ...lay.hosts.map((h) => ({ id: `agg:${h.host}`, half: "fcvm" as Half, host: h.host as string | null, rect: h.band, tiles: byHost.get(h.host)!.map((k) => `fcvm:${k}`) })),
      ...(lay.ec2Region ? [{ id: "agg:ec2", half: "ec2" as Half, host: null, rect: lay.ec2Region, tiles: lay.ec2.map((_, i) => `ec2:${i + 1}`) }] : []),
    ];
    const was = new Map(this.aggregates.map((a) => [a.id, a]));
    for (const a of aggs) {
      const sid = this.streamId(a.id);
      if (was.has(a.id) && atT !== null) {
        r.setTile(sid, was.get(a.id)!.rect, black(a.rect));
        r.retile(sid, a.rect, atT);
      } else {
        r.setTile(sid, a.rect, black(a.rect));
        r.setAvailable(sid, true);
      }
      was.delete(a.id);
    }
    for (const a of was.values()) {
      const sid = this.streamId(a.id);
      if (atT === null) r.removeTile(sid);
      else this.later(this.msUntil(atT) + 5000, () => {
        if (!this.aggregates.some((x) => this.streamId(x.id) === sid)) r.removeTile(sid);
      });
    }
    this.aggregates = aggs;
  }

  /** Milliseconds from now until scene t `t`. */
  private msUntil(t: number): number {
    return Math.max(0, this.opts.epochUnixMs + t * 1000 - this.now());
  }

  /** Re-tile for the GPUs live now: a new layout generation starting half a second ahead. */
  retile(): void {
    const atFrame = Math.floor(this.sceneNow() * FRAME_RATE) + RETILE_LEAD_FRAMES;
    this.layout = { generation: this.layout.generation + 1, from_frame: atFrame };
    this.applyLayout(atFrame / FRAME_RATE);
    this.markDirty();
  }

  /** Set how many GPUs each side has: fcvm slots are reused lowest first and leave highest first. */
  setGpus(fcvm: number, ec2: number): void {
    const slots = [...this.fcvmSlots].sort((a, b) => a - b);
    while (slots.length > fcvm) slots.pop();
    for (let k = 1; slots.length < fcvm; k++) if (!slots.includes(k)) slots.push(k);
    this.fcvmSlots = slots;
    this.ec2Count = Math.max(0, ec2);
    for (const h of new Set(slots.map((k) => this.hostOf(k)))) if (!this.hosts.some((x) => x.name === h)) this.hosts.push({ name: h, draining: false });
    this.hosts = this.hosts.filter((h) => slots.some((k) => this.hostOf(k) === h.name));
    this.retile();
  }

  // ---- scaling to zero ---------------------------------------------------------------

  /** An aggregate serves only while its host renders. */
  private aggregateUp(a: { host: string | null; half: Half }): boolean {
    if (this.power.state === "awake") return true;
    return this.rendering.has(a.host ?? "ec2");
  }

  private powerTick(now: number): void {
    const visible = [...this.clients].filter((c) => c.visible).length;
    const after = (this.opts.sleepAfterSecs ?? 0) * 1000;
    if (this.power.state === "awake" && after > 0) {
      if (visible > 0) {
        this.idleSince = null;
      } else {
        this.idleSince ??= now;
        if (now - this.idleSince >= after) this.sleep();
      }
    }
    if (this.power.state === "asleep" && visible > 0 && !this.holdAsleep && this.pageWakes(now)) this.wake();
  }

  /** When the limit without a new viewer runs out; null with no limit. */
  private noArrivalDeadline(): number | null {
    const limit = (this.opts.sleepWithoutNewViewerSecs ?? 0) * 1000;
    return limit > 0 ? (this.lastArrivalAt ?? this.startedAt) + limit : null;
  }

  /**
   * Whether a visible page wakes a sleeping fleet, as the coordinator decides it
   * (fleet/core `view::page_wakes`): at least the minimum of the limit remains, or there is
   * no limit. An arrival (a new page, a `wake`) has the whole limit ahead.
   */
  private pageWakes(now: number): boolean {
    const deadline = this.noArrivalDeadline();
    if (deadline === null) return true;
    const min = Math.min(this.opts.minWakeRemainingSecs ?? 600, this.opts.sleepWithoutNewViewerSecs ?? 0) * 1000;
    return now < deadline && deadline - now >= min;
  }

  /**
   * No viewers: as the coordinator, nothing is placed (`tiles` and `aggregates` empty,
   * no layout rectangles), the schedule waits, loans end.
   */
  sleep(): void {
    if (this.power.state !== "awake") return;
    const now = this.now();
    for (const c of this.clients) if (c.claim && c.claim.phase !== "ended") this.endClaim(c.claim, "The fleet went to sleep.");
    for (const t of this.tiles) {
      if (t.timer) clearTimeout(t.timer);
      t.timer = null;
      t.borrowed = null;
      if (t.slot) this.opts.renderers.setAvailable(t.slot, false);
    }
    for (const a of this.aggregates) this.opts.renderers.setAvailable(this.streamId(a.id), false);
    this.slept = { fcvm: [...this.fcvmSlots], ec2: this.ec2Count };
    this.fcvmSlots = [];
    this.ec2Count = 0;
    this.retile();
    this.rendering.clear();
    this.sleptRaceAt = this.nextRaceAt;
    this.nextRaceAt = null;
    this.power = { ...this.power, state: "asleep", asleep_since: now, woke_at: null, hosts: [] };
    this.idleSince = null;
    this.markDirty();
  }

  /**
   * A viewer arrived. The EC2 half launches its instances at once; each GPU host goes
   * through its phases and its GPUs join the wall when its agent connects (with no tile
   * on the wall, every GPU joins at once, restoring like any restart). Awake once every
   * placed tile runs.
   */
  wake(): void {
    if (this.power.state !== "asleep" || this.slept === null) return;
    const start = this.now();
    const slept = this.slept;
    const names = [...new Set(slept.fcvm.map((k) => this.hostOf(k)))];
    this.power = { ...this.power, state: "waking", woke_at: start, hosts: names.map((host) => ({ host, phases: [] })) };
    this.ec2Count = slept.ec2;
    this.retile();
    const total = this.opts.wakeMs ?? 120_000;
    const shares = [0, 0.4, 0.6, 0.72];
    names.forEach((host, i) => {
      const jitter = (i * 0.04) / Math.max(1, names.length - 1);
      ["instance_pending", "booted", "store_ready", "agent_connected"].forEach((phase, k) => {
        this.later(total * (shares[k]! + jitter * shares[k]!), () => {
          if (this.power.state !== "waking" || this.power.woke_at !== start) return;
          const h = this.power.hosts.find((x) => x.host === host)!;
          h.phases = [...h.phases, { phase, at: this.now() }];
          if (phase === "agent_connected") {
            this.fcvmSlots = [...this.fcvmSlots, ...slept.fcvm.filter((s) => this.hostOf(s) === host)];
            this.retile();
          }
          this.wakeCheck();
          this.markDirty();
        });
      });
    });
    this.markDirty();
  }

  /** During a wake: a host whose placed tiles all run reports `tiles_rendering`; all of them and the EC2 half, awake. */
  private wakeCheck(): void {
    if (this.power.state !== "waking") return;
    const now = this.now();
    const runs = (host: string | null) =>
      this.tiles.filter((t) => (host === null ? t.half === "ec2" : t.half === "fcvm" && t.host?.endsWith(host))).every((t) => t.phase === "running");
    for (const h of this.power.hosts) {
      const has = (p: string) => h.phases.some((x) => x.phase === p);
      if (has("agent_connected") && !has("tiles_rendering") && runs(h.host)) {
        h.phases = [...h.phases, { phase: "tiles_rendering", at: now }];
        this.rendering.add(h.host);
      }
    }
    if (runs(null)) this.rendering.add("ec2");
    if (this.power.hosts.every((h) => h.phases.some((p) => p.phase === "tiles_rendering")) && runs(null)) {
      const started = this.power.woke_at!;
      const gpus = this.tiles.filter((t) => t.slot).length;
      this.power = { ...this.power, state: "awake", last_wake: { started_at: started, awake_at: now, gpus, ms: now - started } };
      this.nextRaceAt = this.sleptRaceAt;
      this.sleptRaceAt = null;
      this.slept = null;
      this.rendering.clear();
    }
    this.markDirty();
  }

  private gpuTick(): void {
    const t = this.now() / 1000;
    for (const r of this.tiles) {
      if (!r.gpuStats) continue;
      const running = r.phase === "running";
      const k = r.index + (r.half === "ec2" ? 50 : 0);
      r.gpuStats = {
        temp_c: Math.round(running ? 62 + 5 * Math.sin(t / 30 + k) : 38),
        power_w: Math.round(running ? 64 + 5 * Math.sin(t / 7 + k * 1.3) : 27),
        util_pct: Math.round(running ? 93 + 5 * Math.sin(t / 5 + k) : 0),
      };
    }
    this.markDirty();
  }

  // ---- a viewer's own GPU ------------------------------------------------------------

  private claimMsg(cl: ClaimRuntime) {
    return {
      type: "claim",
      claim: {
        id: cl.id,
        tile: cl.tile.id,
        phase: cl.phase,
        frame_url: cl.phase === "running" ? this.opts.renderers.frameUrl(cl.id) : null,
        frame_url_v4: cl.phase === "running" ? this.opts.renderers.frameUrlV4(cl.id) : null,
        clicked_at: cl.clicked_at,
        first_frame_at: cl.first_frame_at,
        expires_at: cl.expires_at,
        gpu: "Tesla T4",
        phases: cl.phases,
        camera: cl.camera,
        autopilot: cl.autopilot,
        ended: cl.ended,
        token: cl.token,
      },
    };
  }

  /**
   * Fly the mock autopilot from scene t `start` (where the loop's phase is chosen so the
   * camera continues from where it is held), keys every half second, 8 s ahead.
   */
  private flyMock(cl: ClaimRuntime, start: number): void {
    const t = this.sceneNow();
    const here = cameraAt(cl.camera, t);
    if (cl.flightT0 === null) {
      cl.flightT0 = start;
      const kept = cl.camera.filter((k) => k.t < t).slice(-2);
      const p = mockFlight(0);
      cl.camera = [...kept, { t, x: here["x"] ?? 0, y: here["y"] ?? 0, zoom: here["zoom"] ?? 1 }, { t: start, ...p }];
    }
    const t0 = cl.flightT0;
    const last = cl.camera[cl.camera.length - 1]!.t;
    for (let k = Math.floor((last - t0) / 0.5) + 1; t0 + k * 0.5 <= t + 8; k++) cl.camera.push({ t: t0 + k * 0.5, ...mockFlight(k * 0.5) });
    cl.camera = cl.camera.filter((k) => k.t >= t - 3);
    if (cl.flightTimer) clearTimeout(cl.flightTimer);
    cl.flightTimer = this.later(2000, () => {
      cl.flightTimer = null;
      if (cl.autopilot && cl.phase === "running") {
        this.flyMock(cl, start);
        this.pushClaim(cl);
      }
    });
  }

  /** Stop the mock autopilot: the camera holds where it is at scene t `t`. */
  private stopMockFlight(cl: ClaimRuntime, t: number): void {
    cl.autopilot = false;
    cl.flightT0 = null;
    if (cl.flightTimer) clearTimeout(cl.flightTimer);
    cl.flightTimer = null;
    const here = cameraAt(cl.camera, t);
    cl.camera = [...cl.camera.filter((k) => k.t < t).slice(-2), { t, x: here["x"] ?? 0, y: here["y"] ?? 0, zoom: here["zoom"] ?? 1 }];
  }

  private pushClaim(cl: ClaimRuntime): void {
    this.sendTo(cl.client, this.claimMsg(cl));
  }

  private startClaim(client: Client, tile: TileRuntime, token: string): void {
    const now = this.now();
    const t = this.sceneNow();
    const cl: ClaimRuntime = {
      id: `claim-${++this.nextClaim}`,
      token,
      tile,
      client,
      phase: "restoring",
      clicked_at: now,
      first_frame_at: null,
      expires_at: null,
      phases: {},
      camera: [{ t, ...mockFlight(0) }],
      autopilot: true,
      flightT0: null,
      flightTimer: null,
      ended: null,
      timer: null,
    };
    client.claim = cl;
    // The tile's GPU leaves the wall for the visitor's private VM.
    if (tile.timer) clearTimeout(tile.timer);
    tile.timer = null;
    tile.generation += 1;
    tile.phase = "borrowed";
    tile.borrowed = { until: now + this.opts.fcvmRelaunchMs + this.opts.claimSecs * 1000, claim: cl };
    this.opts.renderers.setAvailable(tile.slot!, false);
    this.markDirty();
    this.opts.renderers.setTile(cl.id, { x: 0, y: 0, w: 1, h: 1 }, () => [], () => ({ ...this.patternScene(), camera: cl.camera }));
    this.opts.renderers.setAvailable(cl.id, false);
    const total = this.opts.fcvmRelaunchMs * (0.87 + 0.26 * this.rand());
    cl.timer = this.later(total, () => {
      if (cl.phase !== "restoring") return;
      const done = this.now();
      const restore = Math.round(total * 0.62);
      cl.phases = {
        restore_ms: restore,
        gpu_ms: Math.round(restore * GPU_SHARE_OF_RESTORE),
        container_ms: Math.round(total * 0.24),
        first_frame_ms: Math.round(total * 0.14),
        total_ms: done - now,
      };
      cl.phase = "running";
      cl.first_frame_at = done;
      this.countRestore(done);
      cl.expires_at = done + this.opts.claimSecs * 1000;
      if (tile.borrowed?.claim === cl) tile.borrowed.until = cl.expires_at;
      this.opts.renderers.setAvailable(cl.id, true);
      this.markDirty();
      if (cl.autopilot) this.flyMock(cl, this.sceneNow() + 0.5);
      this.pushClaim(cl);
      cl.timer = this.later(this.opts.claimSecs * 1000, () => this.endClaim(cl, "Your minute is up. The GPU went back to the pool."));
    });
    this.pushClaim(cl);
  }

  private endClaim(cl: ClaimRuntime, why: string): void {
    if (cl.phase === "ended") return;
    if (cl.timer) {
      clearTimeout(cl.timer);
      this.timers.delete(cl.timer);
    }
    cl.phase = "ended";
    cl.ended = why;
    if (cl.flightTimer) clearTimeout(cl.flightTimer);
    cl.flightTimer = null;
    this.opts.renderers.removeTile(cl.id);
    // The GPU comes back to the wall: its tile restores like any restart.
    const tile = cl.tile;
    if (tile.borrowed?.claim === cl) {
      tile.borrowed = null;
      if (tile.slot) this.relaunch(tile, "return", 0);
    }
    this.pushClaim(cl);
    this.markDirty();
  }

  // ---- faults, for tests and screenshots -------------------------------------------------

  private fail(tile: TileRuntime, message: string, retryMs: number): void {
    if (tile.timer) clearTimeout(tile.timer);
    tile.timer = null;
    tile.generation += 1;
    tile.phase = "failed";
    tile.failure = { kind: "relaunch_failed", message, retry_at: this.now() + retryMs };
    if (tile.slot) this.opts.renderers.setAvailable(tile.slot, false);
    this.markDirty();
  }

  /**
   * As the coordinator does for an agent's `quarantine`: the GPU leaves the tiling and the
   * fcvm side's places (no GPU can fill its place), and `failures` names it and why.
   */
  private quarantine(tile: TileRuntime, error: string): void {
    const slot = Number(/(\d+)$/.exec(tile.slot!)?.[1] ?? "0");
    const host = this.hostOf(slot);
    if (tile.timer) clearTimeout(tile.timer);
    tile.timer = null;
    this.failures = [...this.failures, { kind: "gpu_quarantined", host, sbdf: tile.gpu!.sbdf, error, since: this.now() }];
    this.fcvmSlots = this.fcvmSlots.filter((k) => k !== slot);
    this.retile();
  }

  private reclaim(hostName: string): boolean {
    const host = this.hosts.find((h) => h.name === hostName);
    if (!host) return false;
    // As the coordinator does: the host's tiles leave the tiling in the same event
    // (the GPUs left are re-tiled at once); `failures` and the draining host say why.
    host.draining = true;
    const since = this.now();
    this.failures = [...this.failures.filter((f) => f.host !== hostName), { kind: "host_reclaimed", host: hostName, since, retiling: true }];
    for (const t of this.tiles.filter((x) => x.half === "fcvm" && x.host?.endsWith(hostName) && x.slot)) {
      if (t.timer) clearTimeout(t.timer);
      t.timer = null;
    }
    this.fcvmSlots = this.fcvmSlots.filter((k) => this.hostOf(k) !== hostName);
    this.retile();
    this.later(RECLAIM_KEPT_MS, () => {
      this.hosts = this.hosts.filter((h) => h !== host);
      this.failures = this.failures.filter((f) => f.since !== since || f.host !== hostName);
      this.markDirty();
    });
    return true;
  }

  private replaceHost(hostName: string): void {
    const back = this.hosts.find((h) => h.name === hostName);
    if (back) back.draining = false;
    else this.hosts.push({ name: hostName, draining: false });
    this.failures = this.failures.filter((f) => f.host !== hostName);
    const n = Number(/(\d+)$/.exec(hostName)?.[1] ?? "0");
    const per = this.opts.gpusPerHost;
    for (let k = (n - 1) * per + 1; k <= n * per; k++) if (!this.fcvmSlots.includes(k)) this.fcvmSlots.push(k);
    this.retile();
  }

  // ---- http: the poster and admin routes ------------------------------------------------

  private posterJpeg(): Promise<Buffer> {
    const now = this.now();
    if (this.poster && now - this.poster.at < 5000) return this.poster.jpeg;
    const black = this.tiles.filter((t) => t.phase !== "running").map((t) => t.rect);
    const jpeg = this.opts.renderers.poster(1280, 720, Math.floor(this.sceneNow() * 30) / 30, black);
    this.poster = { at: now, jpeg };
    jpeg.catch(() => {
      if (this.poster?.jpeg === jpeg) this.poster = null;
    });
    return jpeg;
  }

  private http(req: http.IncomingMessage, res: http.ServerResponse): void {
    const url = new URL(req.url ?? "/", "http://mock");
    const json = (code: number, body: unknown) => {
      res.writeHead(code, { "content-type": "application/json" }).end(JSON.stringify(body));
    };
    const body = (fn: (b: Record<string, unknown>) => unknown) => {
      let text = "";
      req.on("data", (d: Buffer) => (text += d.toString()));
      req.on("end", () => {
        try {
          json(200, fn(JSON.parse(text || "{}") as Record<string, unknown>) ?? { ok: true });
        } catch (e) {
          json(400, { ok: false, error: e instanceof Error ? e.message : String(e) });
        }
      });
    };
    if (req.method === "GET" && url.pathname.startsWith("/media/")) {
      this.media(req, res, url.pathname.slice("/media/".length));
      return;
    }
    if (url.pathname === "/starts/audit") return this.starts.serveAudit(req, res);
    if (req.method === "GET" && url.pathname === "/poster.jpg") {
      // The real coordinator holds its poster in memory and answers 404 until it has one
      // (after a restart, before any scene was captured).
      if (this.noPoster) {
        res.writeHead(404, { "content-type": "text/plain", "access-control-allow-origin": "*" }).end("no poster yet");
        return;
      }
      this.posterJpeg().then(
        (jpeg) => res.writeHead(200, { "content-type": "image/jpeg", "access-control-allow-origin": "*", "cache-control": "no-store" }).end(jpeg),
        () => res.writeHead(503).end(),
      );
      return;
    }
    if (req.method === "GET" && url.pathname === "/mock/state") {
      json(200, { version: this.version, state: this.fleetState(), pattern: this.patternScene() });
      return;
    }
    if (req.method === "GET" && url.pathname === "/mock/render-stats") {
      json(200, this.opts.renderers.stats);
      return;
    }
    if (req.method === "GET" && url.pathname === "/mock/applied") {
      json(200, { id: url.searchParams.get("id"), count: this.appliedCount(url.searchParams.get("id") ?? "") });
      return;
    }
    if (req.method === "GET" && url.pathname === "/mock/viewers") {
      // What each connection's last visibility message said (`starts` absent: it never said).
      json(200, { viewers: [...this.clients].map((c) => ({ viewer: c.viewer, visible: c.visible, ...(c.starts === undefined ? {} : { starts: c.starts }) })) });
      return;
    }
    if (req.method === "GET" && url.pathname === "/mock/phone-actions") {
      json(200, { actions: this.phones?.actions ?? [] });
      return;
    }
    if (req.method === "GET" && url.pathname === "/mock/minecraft-record") {
      json(200, { intents: this.minecraft?.intents ?? [], drives: this.minecraft?.drives ?? [], held: this.minecraft?.held ?? [], firsts: this.minecraft?.firsts ?? [] });
      return;
    }
    if (req.method === "GET" && url.pathname === "/mock/windows-actions") {
      json(200, { actions: this.windows?.actions ?? [], intents: this.windows?.intents ?? [] });
      return;
    }
    if (req.method !== "POST") {
      res.writeHead(404).end();
      return;
    }
    switch (url.pathname) {
      case "/moves/wake":
        // The page asks from its own origin.
        res.writeHead(200, { "content-type": "application/json", "access-control-allow-origin": "*" }).end(this.moves.wake());
        return;
      case "/mock/moves":
        body((b) => {
          this.moves.admin(b);
        });
        return;
      case "/mock/phones":
        body((b) => {
          if (!this.phones) throw new Error("the mock runs no phones (FLEET_MOCK_PHONES)");
          this.phones.reset({
            ...(typeof b["zoomed_out"] === "boolean" ? { zoomed_out: b["zoomed_out"] } : {}),
            ...(b["release_all"] === true ? { release_all: true } : {}),
          });
          return { ok: true };
        });
        return;
      case "/mock/windows":
        body((b) => {
          if (!this.windows) throw new Error("the mock runs no Windows sandboxes (FLEET_MOCK_WINDOWS)");
          this.windows.reset({
            ...(b["release_all"] === true ? { release_all: true } : {}),
            ...(typeof b["image_age_days"] === "number" ? { image_age_days: b["image_age_days"] } : {}),
          });
          return { ok: true };
        });
        return;
      case "/mock/minecraft":
        body((b) => {
          if (!this.minecraft) throw new Error("the mock runs no Minecraft servers (FLEET_MOCK_MINECRAFT)");
          this.minecraft.reset({ ...(b["release_all"] === true ? { release_all: true } : {}) });
          // `servers` (and `per_host`): run that many servers in place of the ones there.
          if (typeof b["servers"] === "number") this.minecraft.resize(b["servers"], typeof b["per_host"] === "number" ? b["per_host"] : undefined);
          if (typeof b["status_off"] === "boolean") this.minecraft.statusOff = b["status_off"];
          if (typeof b["out_of_reach"] === "boolean") this.minecraft.outOfReach = b["out_of_reach"];
          // `blocks_off`: servers from before blocks were sent, for the sockets opened from now on.
          if (typeof b["blocks_off"] === "boolean") this.minecraft.blocksOff = b["blocks_off"];
          // `failed`: these servers' numbers, as failed in the hosts' status rows.
          if (Array.isArray(b["failed"])) this.minecraft.failed = new Set(b["failed"].map(Number));
          return { ok: true };
        });
        return;
      case "/mock/renders":
        body((b) => {
          if (!this.renders) throw new Error("the mock runs no renders host (FLEET_MOCK_RENDERS)");
          this.renders.fault(b);
          return { ok: true, wants: this.renders.wants() };
        });
        return;
      case "/mock/potato":
        body((b) => {
          if (!this.potato) throw new Error("the mock runs no potato players (FLEET_MOCK_POTATO_PLAYERS)");
          this.potato.reset({
            ...(typeof b["size"] === "number" ? { size: b["size"] } : {}),
            ...(typeof b["next_in_ms"] === "number" ? { next_in_ms: b["next_in_ms"] } : {}),
            ...(typeof b["slow_wake_ms"] === "number" ? { slow_wake_ms: b["slow_wake_ms"] } : {}),
            ...(typeof b["cpus"] === "number" ? { cpus: b["cpus"] } : {}),
            ...(typeof b["players"] === "number" ? { players: b["players"] } : {}),
          });
          return { ok: true };
        });
        return;
      case "/mock/fault":
        body((b) => {
          if (typeof b["skew"] === "number" && typeof b["tile"] === "string") this.opts.renderers.setSkew(b["tile"], b["skew"]);
          if (typeof b["cadence"] === "object" && b["cadence"] !== null) {
            for (const [slot, value] of Object.entries(b["cadence"] as Record<string, unknown>)) {
              const cadence = CADENCES.find((c) => c === value);
              if (!cadence) throw new Error(`cadence.${slot} must be one of ${CADENCES.join(", ")}`);
              if (!this.opts.renderers.setCadence(slot, cadence)) throw new Error(`cadence.${slot}: no renderer holds it`);
            }
          }
          if (b["mirror_overflow"] === true) this.opts.renderers.setMirrorOverflow();
          if (typeof b["phone_offers"] === "object" && b["phone_offers"] !== null) {
            if (!this.phones) throw new Error("the mock runs no phones (FLEET_MOCK_PHONES)");
            for (const [slot, offers] of Object.entries(b["phone_offers"] as Record<string, unknown>)) {
              if (!Array.isArray(offers) || offers.some((a) => typeof a !== "string")) throw new Error(`phone_offers.${slot} must be a list of action names`);
              this.phones.setOffers(slot, offers as string[]);
            }
          }
          if (typeof b["windows_offers"] === "object" && b["windows_offers"] !== null) {
            if (!this.windows) throw new Error("the mock runs no Windows sandboxes (FLEET_MOCK_WINDOWS)");
            for (const [slot, offers] of Object.entries(b["windows_offers"] as Record<string, unknown>)) {
              if (!Array.isArray(offers) || offers.some((a) => typeof a !== "string")) throw new Error(`windows_offers.${slot} must be a list of action names`);
              this.windows.setOffers(slot, offers as string[]);
            }
          }
          if (typeof b["fail"] === "string") {
            const t = this.tiles.find((x) => x.id === b["fail"]);
            if (!t || !t.slot) throw new Error(`no tile with a GPU ${String(b["fail"])}`);
            this.fail(t, typeof b["message"] === "string" ? b["message"] : "the VM did not come back", typeof b["retry_ms"] === "number" ? b["retry_ms"] : 15000);
          }
          if (typeof b["reclaim"] === "string" && !this.reclaim(b["reclaim"])) throw new Error(`no host ${b["reclaim"]}`);
          if (typeof b["quarantine"] === "string") {
            const t = this.tiles.find((x) => x.id === b["quarantine"]);
            if (!t || !t.slot) throw new Error(`no tile with a GPU ${String(b["quarantine"])}`);
            this.quarantine(t, typeof b["error"] === "string" ? b["error"] : "the GPU did not reset");
          }
          if (typeof b["replace_host"] === "string") this.replaceHost(b["replace_host"]);
          if (typeof b["fcvm_gpus"] === "number" || typeof b["ec2_gpus"] === "number") {
            this.setGpus(typeof b["fcvm_gpus"] === "number" ? b["fcvm_gpus"] : this.fcvmSlots.length, typeof b["ec2_gpus"] === "number" ? b["ec2_gpus"] : this.ec2Count);
          }
          if (typeof b["renderers_silent"] === "boolean") this.opts.renderers.setSilent(b["renderers_silent"]);
          if (typeof b["no_poster"] === "boolean") this.noPoster = b["no_poster"];
          if (typeof b["ipv6_down"] === "boolean") {
            this.opts.renderers.setV6Down(b["ipv6_down"]);
            this.minecraft?.setV6Down(b["ipv6_down"]);
            this.renders?.fault({ ipv6_down: b["ipv6_down"] });
          }
          if (typeof b["minecraft_down"] === "boolean") this.minecraft?.setDown(b["minecraft_down"]);
          if (typeof b["minecraft_hang"] === "boolean") this.minecraft?.setHang(b["minecraft_hang"]);
          if (typeof b["ipv4_silent"] === "boolean") this.opts.renderers.setV4Silent(b["ipv4_silent"]);
          return { ok: true };
        });
        return;
      case "/mock/offline":
        body((b) => {
          this.offlineUntil = this.now() + (typeof b["ms"] === "number" ? b["ms"] : 5000);
          for (const c of [...this.clients]) c.ws.terminate();
          return { ok: true };
        });
        return;
      case "/mock/power":
        body((b) => {
          if (typeof b["wake_ms"] === "number") this.opts.wakeMs = b["wake_ms"];
          if (typeof b["hold"] === "boolean") this.holdAsleep = b["hold"];
          // The wake rule's limit and minimum, and how long ago the last arrival was.
          if (typeof b["limit_secs"] === "number") this.opts.sleepWithoutNewViewerSecs = b["limit_secs"];
          if (typeof b["min_wake_secs"] === "number") this.opts.minWakeRemainingSecs = b["min_wake_secs"];
          if (typeof b["arrived_ms_ago"] === "number") this.lastArrivalAt = this.now() - b["arrived_ms_ago"];
          if (b["sleep"] === true) this.sleep();
          if (b["wake"] === true) {
            this.holdAsleep = false;
            this.wake();
          }
          return { ok: true, state: this.power.state };
        });
        return;
      case "/mock/broadcast":
        body((b) => {
          this.broadcast = typeof b["url"] === "string" ? { url: b["url"], late: b["late"] === true } : null;
          // Connected pages hear of it at once; each keeps the admission it connected with.
          for (const c of this.clients) this.sendTo(c, this.admissionFor(c));
          return { ok: true };
        });
        return;
      case "/mock/lock":
        body((b) => {
          // Tests: every page loses its seat (`locked: true`), or gets it back, and hears so at once.
          this.lockedOut = b["locked"] === true;
          for (const c of this.clients) this.sendTo(c, this.admissionFor(c));
          return { ok: true };
        });
        return;
      case "/mock/seats":
        body((b) => {
          // For pages that connect from here on. Null: everyone is seated again.
          this.seats = typeof b["seats"] === "number" ? b["seats"] : null;
          return { ok: true };
        });
        return;
      case "/mock/starts-hosts":
        body((b) => {
          // The hosts that serve the Starts board, in the order a page tries them.
          if (!Array.isArray(b["hosts"])) throw new Error("hosts must be a list");
          this.startsHosts = (b["hosts"] as Record<string, unknown>[]).map((h) => ({
            host: String(h["host"]),
            kind: h["kind"] === "starts" ? ("starts" as const) : ("gpu" as const),
            url: typeof h["url"] === "string" ? h["url"] : null,
            v4_url: typeof h["v4_url"] === "string" ? h["v4_url"] : null,
            ...(typeof h["rate"] === "number" ? { rate: h["rate"] } : {}),
            ...(typeof h["key"] === "string" ? { key: h["key"] } : {}),
          }));
          this.startsMachine = { starts_class: false, ...(typeof b["fleet"] === "object" && b["fleet"] !== null ? (b["fleet"] as Record<string, unknown>) : {}) };
          this.markDirty();
          return { ok: true };
        });
        return;
      case "/mock/machines":
        body((b) => {
          this.machinesGone = b["gone"] === true;
          const msg = this.machinesMsg();
          for (const c of this.clients) if (c.visible) this.sendTo(c, msg);
          return { ok: true };
        });
        return;
      case "/mock/media":
        body((b) => {
          this.mediaMissing = b["missing"] === true;
          return { ok: true };
        });
        return;
      case "/mock/turnstile":
        body((b) => {
          this.sitekey = typeof b["sitekey"] === "string" ? b["sitekey"] : null;
          return { ok: true };
        });
        return;
      case "/mock/schedule":
        body((b) => {
          if (typeof b["next_in_ms"] === "number") this.nextRaceAt = this.now() + b["next_in_ms"];
          if (b["next_in_ms"] === null) this.nextRaceAt = null;
          if (typeof b["cooldown_s"] === "number") this.opts.cooldownSecs = b["cooldown_s"];
          if (b["clear_cooldown"] === true) this.cooldownUntil = null;
          if (typeof b["capacity_wait_ms"] === "number") this.forcedWaitMs = b["capacity_wait_ms"];
          if (typeof b["hold_in_ms"] === "number") this.nudge.nextHoldAt = this.now() + b["hold_in_ms"];
          if (typeof b["gpu_scrub"] === "boolean") this.gpuScrub = b["gpu_scrub"];
          // The directed camera leaves for this stop now, as if it had every vote (tests that
          // measure pixels hold it on the stop they were measured at). When it holds there
          // already it stays, and its hold starts again.
          if (typeof b["camera_stop"] === "string") {
            const stop = NUDGE_TARGETS.find((x) => x.id === b["camera_stop"]);
            if (!stop) throw new Error(`no stop ${b["camera_stop"]}`);
            const last = this.camera[this.camera.length - 1]!;
            const pose = this.stopPose(stop);
            const atRest = last.t <= this.sceneNow() && last.x === pose.x && last.y === pose.y && last.zoom === pose.zoom;
            if (!atRest) {
              this.nudge.votes = new Map([["mock-admin", stop.id]]);
              this.nextStop(this.now());
            } else {
              // Holding there already: a full hold from now, so it does not leave mid-measurement.
              this.nudge.nextHoldAt = this.now() + this.opts.holdSecs * 1000;
            }
          }
          // The director sets the time of day per hold; tests set it here.
          if (typeof b["time_of_day"] === "number") this.timeOfDay = b["time_of_day"];
          this.markDirty();
          return { ok: true };
        });
        return;
      default:
        res.writeHead(404).end();
    }
  }

  /** The recording's files, with byte ranges (a browser seeks a looping video by range). */
  private media(req: http.IncomingMessage, res: http.ServerResponse, name: string): void {
    const types: Record<string, string> = { ".mp4": "video/mp4", ".webm": "video/webm", ".vtt": "text/vtt", ".json": "application/json", ".jpg": "image/jpeg" };
    const type = types[path.extname(name)];
    const dir = this.opts.mediaDir;
    const file = dir && type && /^[A-Za-z0-9._-]+$/.test(name) ? path.join(dir, name) : null;
    let size = -1;
    try {
      if (file && !this.mediaMissing) size = statSync(file).size;
    } catch {
      size = -1;
    }
    const head = { "access-control-allow-origin": "*", "accept-ranges": "bytes", "cache-control": "no-store" };
    if (!file || size < 0) {
      res.writeHead(404, head).end();
      return;
    }
    const m = /^bytes=(\d*)-(\d*)$/.exec(req.headers.range ?? "");
    if (m) {
      const first = m[1] === "" ? Math.max(0, size - Number(m[2])) : Number(m[1]);
      const last = m[1] !== "" && m[2] !== "" ? Math.min(size - 1, Number(m[2])) : size - 1;
      if (first > last || first >= size) {
        res.writeHead(416, { ...head, "content-range": `bytes */${size}` }).end();
        return;
      }
      res.writeHead(206, { ...head, "content-type": type!, "content-length": last - first + 1, "content-range": `bytes ${first}-${last}/${size}` });
      createReadStream(file, { start: first, end: last }).pipe(res);
      return;
    }
    res.writeHead(200, { ...head, "content-type": type!, "content-length": size });
    createReadStream(file).pipe(res);
  }

  async close(): Promise<void> {
    if (this.tickTimer) clearInterval(this.tickTimer);
    if (this.gpuTimer) clearInterval(this.gpuTimer);
    if (this.machineTimer) clearInterval(this.machineTimer);
    if (this.flushTimer) clearTimeout(this.flushTimer);
    for (const t of this.timers) clearTimeout(t);
    for (const r of this.tiles) if (r.timer) clearTimeout(r.timer);
    this.phones?.close();
    this.potato?.close();
    this.windows?.close();
    await this.minecraft?.close();
    await this.renders?.close();
    this.starts.stop();
    this.moves.stop();
    for (const c of this.clients) c.ws.terminate();
    this.wss.close();
    await new Promise<void>((r) => this.server.close(() => r()));
  }
}
