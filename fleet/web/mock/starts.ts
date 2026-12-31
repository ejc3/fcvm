// Mock coordinator engine for `?mode=starts` (/starts/v1 binary WebSocket + /starts/audit NDJSON).
// Runs at 20 Hz emitting exact `FSTR` v1 binary frames: 1,000 verified starts/s in Ping mode,
// 36 stateful SHA-256 snapshot-restore lineages in Remember mode, and sparse delta-tile
// split-flap animations in Show mode.

import type { IncomingMessage, ServerResponse } from "node:http";
import { createHash, randomUUID } from "node:crypto";
import type { WebSocket } from "ws";
import {
  BOARD_COLS,
  BOARD_ROWS,
  BOARD_TILES,
  encodeStreamFrame,
  fnv64Init,
  fnv64UpdateBytes,
  REC_FLAG_BEAT_ARMED,
  REC_FLAG_DISK_VERIFIED,
  REC_FLAG_REMEMBER_GET_OK,
  REC_FLAG_VERIFIED_MAC,
  STREAM_FLAG_AUDIO_SYNC,
  STREAM_FLAG_RAM_DISK, STREAM_FLAG_RESET,
  STREAM_FLAG_SIMULATED,
  VM_RECORD_LEN,
  writeVmRecord,
  type LineageSummary,
  type SecondSummary,
  type StartsSubMode,
  type VmRecord,
  LINEAGE_FLAG_VIEWER_COLOR,
} from "../core/starts-proto.ts";
import {
  BEAT_SCENES_UNSAID,
  DEFAULT_BOARD,
  diffBoardFrames,
  FLAP_PALETTE,
  newYearRank,
  NEW_YEAR_SCENE,
  newYearStep,
  REMEMBER_COUNT,
  rememberTileIndex,
  renderSceneFrame,
  SHOW_SCENES,
  type TileDelta,
  UNSTATED_SCENE_COUNT,
  waveOrder,
} from "../core/starts-scenes.ts";

/** The time between ticks. */
const TICK_MS = 50;

/** One second's receipts, until the tick that closes it. */
interface SecondAcc {
  verified: number;
  failed: number;
  digest: bigint;
  latencies: number[];
  pongRtts: number[];
  beatErrs: number[];
}

function emptySecond(): SecondAcc {
  return { verified: 0, failed: 0, digest: fnv64Init(), latencies: [], pongRtts: [], beatErrs: [] };
}

/** How long a Remember card keeps the colour a viewer gave it. */
const REMEMBER_HOLD_MS = 60_000;

interface LineageState {
  idx: number;
  tile: number;
  gen: number;
  r: number;
  g: number;
  b: number;
  /** The colour a viewer gave the card, kept across restarts until `untilMs`. */
  held: { color: [number, number, number]; untilMs: number } | null;
  /** Whether the card's present colour is a viewer's. */
  chosen: boolean;
  lastPid: number;
  prevPid: number;
  snapshotUs: number;
  chainHex: string;
  phase: number; // 1 = restoring (outline), 2 = get_verified
  nextStepAtMs: number;
}

function sha256Step(prevHex: string, gen: number, r: number, g: number, b: number, token: number): string {
  return createHash("sha256")
    .update(`${prevHex}:${gen}:${r},${g},${b}:${token}`)
    .digest("hex")
    .slice(0, 16);
}

const PING_PALETTE: readonly [number, number, number][] = [
  [24, 28, 36],
  [34, 42, 54],
  [42, 68, 102],
  [60, 118, 176],
  [124, 196, 255],
  [232, 234, 237],
];

export class MockStarts {
  private readonly clients = new Set<WebSocket>();
  private timer: ReturnType<typeof setInterval> | null = null;
  private mode: StartsSubMode = DEFAULT_BOARD.mode;
  private sceneId = DEFAULT_BOARD.sceneId;
  /** The board this host starts with, and returns to for a viewer who arrives alone. */
  private readonly home: { mode: StartsSubMode; sceneId: number };
  private readonly resetWhenAlone: boolean;
  /** `beat_scenes` in the sync reply; null is a host from before the field. */
  private readonly beatScenes: readonly number[] | null;
  private readonly beatScenesArmed: readonly number[];
  private ramDiskMode = true;
  private audioSyncActive = false;
  /** The sockets that want the beat (null: another viewer, from `choose`); held while any does. */
  private readonly beatWishes = new Set<WebSocket | null>();

  private seq: number;
  private vmSeq = 1;
  private sweepTile = 0;
  private sceneStep = 0;
  private lastSceneAdvanceMs = 0;
  private pendingDeltas: TileDelta[] = [];
  /** Full board: viewers' colours waiting, one for each flap, and whether the last start took one. */
  private readonly dabs = new Map<number, TileDelta>();
  private dabbedLast = false;
  private board = new Uint8Array(BOARD_TILES * 4);
  private readonly tileCounts = new Uint16Array(BOARD_TILES);

  // 1 Hz second summaries: the seconds still open, by the second of their receipts' PONG, and
  // the next one to close.
  private readonly openSecs = new Map<number, SecondAcc>();
  private nextSec = 0;
  private readonly auditBySec = new Map<number, VmRecord[]>();

  // Mode 2 stateful lineages (6x6 centered sub-board)
  private readonly lineages: LineageState[] = [];
  private nextPid = 12000;

  private readonly startMono = performance.now();
  private readonly epochBaseMs: number;
  private readonly targetRate: number;

  /** `clockSkewMs` and `firstSeq` give a host a clock and sequence numbers of its own, as two hosts have. */
  private readonly ignoreChoices: boolean;
  private readonly sceneCount: number;

  /**
   * `mode` and `sceneId` are the host's default board (`DEFAULT_BOARD` without them);
   * `resetWhenAlone: false` keeps the board as it is when a viewer arrives, as a host from before
   * that rule does; `ignoreChoices` makes it deaf to a page's mode, scene, RAM disk and audio
   * sync messages, as a host that has not answered yet.
   */
  constructor(
    targetRate = 1000,
    {
      clockSkewMs = 0,
      firstSeq = 1,
      mode = DEFAULT_BOARD.mode,
      sceneId = DEFAULT_BOARD.sceneId,
      resetWhenAlone = true,
      ignoreChoices = false,
      sceneCount = SHOW_SCENES.length,
      beatScenes = SHOW_SCENES.filter((s) => s.music !== null).map((s) => s.id),
    }: {
      beatScenes?: readonly number[] | null;
      clockSkewMs?: number;
      firstSeq?: number;
      mode?: StartsSubMode;
      sceneId?: number;
      resetWhenAlone?: boolean;
      ignoreChoices?: boolean;
      /** How many scenes this host draws. At `UNSTATED_SCENE_COUNT` it is a host from before it said. */
      sceneCount?: number;
    } = {},
  ) {
    this.home = { mode, sceneId };
    this.resetWhenAlone = resetWhenAlone;
    this.beatScenes = beatScenes;
    this.beatScenesArmed = beatScenes ?? BEAT_SCENES_UNSAID;
    this.ignoreChoices = ignoreChoices;
    this.sceneCount = sceneCount;
    this.epochBaseMs = Date.now() + clockSkewMs;
    this.seq = firstSeq;
    this.targetRate = Math.max(20, Math.min(2000, targetRate));
    // Initialize board to dark charcoal Solari background
    for (let i = 0; i < BOARD_TILES; i++) {
      const o = i * 4;
      this.board[o] = 22;
      this.board[o + 1] = 24;
      this.board[o + 2] = 28;
      this.board[o + 3] = 32;
    }
    const nowMs = this.coordNowMs();
    for (let i = 0; i < REMEMBER_COUNT; i++) {
      const c = FLAP_PALETTE[i % FLAP_PALETTE.length]!;
      const tile = rememberTileIndex(i);
      this.lineages.push({
        idx: i,
        tile,
        gen: 1,
        r: c.r,
        g: c.g,
        b: c.b,
        held: null,
        chosen: false,
        lastPid: this.nextPid++,
        prevPid: this.nextPid - 100,
        snapshotUs: 165_000 + (i % 7) * 14_000,
        chainHex: sha256Step("0000000000000000", 1, c.r, c.g, c.b, i + 1),
        phase: 2,
        nextStepAtMs: nowMs + 450 + ((i * 67) % 900),
      });
    }
    this.sceneId = sceneId;
    this.enterMode(mode);
  }

  private enterMode(mode: StartsSubMode): void {
    this.mode = mode;
    this.pendingDeltas = [];
    this.dabs.clear();
    if (mode === "remember") {
      this.clearBoardToCharcoal();
      for (const l of this.lineages) {
        const o = l.tile * 4;
        this.board[o] = l.r;
        this.board[o + 1] = l.g;
        this.board[o + 2] = l.b;
        this.board[o + 3] = 48 + (l.gen % 10);
      }
    } else if (mode === "show") {
      this.showScene();
    }
  }

  private showScene(): void {
    this.sceneStep = this.sceneId === NEW_YEAR_SCENE ? newYearStep(this.coordNowMs()) : 0;
    this.dabs.clear();
    this.pendingDeltas = this.sceneDeltas(this.sceneStep);
    this.lastSceneAdvanceMs = this.coordNowMs();
  }

  private returnToDefault(): void {
    this.ramDiskMode = true;
    this.audioSyncActive = false;
    this.beatWishes.clear();
    for (const l of this.lineages) {
      l.held = null;
      l.chosen = false;
    }
    if (this.mode === this.home.mode && this.sceneId === this.home.sceneId) return;
    this.sceneId = this.home.sceneId;
    this.enterMode(this.home.mode);
  }

  private coordNowMs(): number {
    return this.epochBaseMs + (performance.now() - this.startMono);
  }

  start(): void {
    if (this.timer !== null) return;
    this.openSecs.clear();
    this.nextSec = Math.floor((this.coordNowMs() - TICK_MS) / 1000);
    this.lastSceneAdvanceMs = this.coordNowMs();
    this.timer = setInterval(() => this.tick(), TICK_MS);
  }

  stop(): void {
    if (this.timer !== null) {
      clearInterval(this.timer);
      this.timer = null;
    }
    for (const ws of this.clients) {
      try {
        ws.close();
      } catch {
        // ignore
      }
    }
    this.clients.clear();
  }

  private wantBeat(ws: WebSocket | null, on: boolean): void {
    if (on) this.beatWishes.add(ws);
    else this.beatWishes.delete(ws);
    this.audioSyncActive = this.beatWishes.size > 0;
    this.broadcast(this.buildKeyframe(Math.round(this.coordNowMs() * 1000)));
  }

  connect(ws: WebSocket): void {
    const reset = this.resetWhenAlone && this.clients.size === 0;
    if (reset) this.returnToDefault();
    this.clients.add(ws);
    // Send immediate keyframe so UI hydrates board & lineages cleanly.
    const kf = this.buildKeyframe(Math.round(this.coordNowMs() * 1000), reset ? STREAM_FLAG_RESET : 0);
    if (ws.readyState === ws.OPEN) {
      ws.send(kf);
    }
    ws.on("message", (raw) => this.onMessage(ws, raw));
    const gone = () => {
      this.clients.delete(ws);
      if (this.beatWishes.has(ws)) this.wantBeat(ws, false);
    };
    ws.on("close", gone);
    ws.on("error", gone);
  }

  /** Grants given and not used: each opens one second's receipts once, while its socket is open. */
  private readonly auditGrants = new Map<string, { ws: WebSocket; sec: number }>();

  /** `GET /starts/audit` (and its preflight), as the backend answers it. */
  serveAudit(req: IncomingMessage, res: ServerResponse): void {
    const open = { "access-control-allow-origin": "*", "cache-control": "no-store" };
    if (req.method === "OPTIONS") {
      res.writeHead(204, { ...open, "access-control-allow-methods": "GET", "access-control-allow-headers": "authorization", "access-control-max-age": "86400" }).end();
      return;
    }
    const grant = /^Bearer (.+)$/.exec(req.headers.authorization ?? "")?.[1] ?? "";
    const given = this.auditGrants.get(grant);
    this.auditGrants.delete(grant);
    if (given === undefined || given.ws.readyState !== given.ws.OPEN) {
      res.writeHead(401, open).end();
      return;
    }
    const list = this.auditBySec.get(given.sec) ?? [];
    res.writeHead(200, { ...open, "content-type": "application/x-ndjson" }).end(list.map((r) => `${JSON.stringify(r)}\n`).join(""));
  }

  private streamFlags(): number {
    let f = STREAM_FLAG_SIMULATED;
    if (this.audioSyncActive) f |= STREAM_FLAG_AUDIO_SYNC;
    if (this.ramDiskMode) f |= STREAM_FLAG_RAM_DISK;
    return f;
  }

  private clearBoardToCharcoal(): void {
    for (let i = 0; i < BOARD_TILES; i++) {
      const o = i * 4;
      this.board[o] = 22;
      this.board[o + 1] = 24;
      this.board[o + 2] = 28;
      this.board[o + 3] = 32;
    }
  }

  private buildKeyframe(baseUs: number, extraFlags = 0): Uint8Array {
    const lineages: LineageSummary[] = this.lineages.map((l) => ({
      tile: l.tile,
      r: l.r,
      g: l.g,
      b: l.b,
      phase: l.phase,
      flags: (l.phase === 2 ? 1 : 0) | (this.ramDiskMode ? 2 : 0) | (l.chosen ? LINEAGE_FLAG_VIEWER_COLOR : 0),
      gen: l.gen,
      lastPid: l.lastPid,
      prevPid: l.prevPid,
      snapshotUs: l.snapshotUs,
      chainPrefixHex: l.chainHex,
    }));
    return encodeStreamFrame({
      kind: "keyframe",
      mode: this.mode,
      flags: this.streamFlags() | extraFlags,
      seq: this.seq++,
      baseUs,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: this.sceneId,
      board: this.board,
      lineages,
    });
  }

  /** The flaps to start for the current scene's `step`: those that differ, or all of them along the wave. */
  private sceneDeltas(step: number): TileDelta[] {
    const target = renderSceneFrame(this.sceneId, step);
    if (!SHOW_SCENES[this.sceneId]?.everyFlap) return diffBoardFrames(this.board, target);
    return waveOrder().map((tile) => {
      const o = tile * 4;
      return { tile, r: target[o]!, g: target[o + 1]!, b: target[o + 2]!, glyph: target[o + 3]! };
    });
  }

  private broadcast(bytes: Uint8Array): void {
    for (const ws of this.clients) {
      if (ws.readyState === ws.OPEN && ws.bufferedAmount < 512 * 1024) {
        ws.send(bytes);
      }
    }
  }

  private onMessage(ws: WebSocket, raw: unknown): void {
    let msg: Record<string, unknown>;
    try {
      const text = typeof raw === "string" ? raw : Buffer.isBuffer(raw) ? raw.toString("utf8") : "";
      msg = JSON.parse(text) as Record<string, unknown>;
    } catch {
      return;
    }
    this.apply(ws, msg);
  }

  /** A choice another viewer makes, applied at once. */
  choose(msg: Record<string, unknown>): void {
    this.apply(null, msg);
  }

  private apply(ws: WebSocket | null, msg: Record<string, unknown>): void {
    const type = msg["type"];
    if (type === "sync") {
      const reply = JSON.stringify({
        type: "sync_reply",
        id: msg["id"] ?? 0,
        t_client_ms: msg["t_client_ms"] ?? 0,
        t_coord_ms: this.coordNowMs(),
        audit: true,
        ...(this.sceneCount > UNSTATED_SCENE_COUNT ? { scenes: this.sceneCount } : {}),
        ...(this.beatScenes === null ? {} : { beat_scenes: this.beatScenes }),
      });
      if (ws?.readyState === ws?.OPEN) ws?.send(reply);
      return;
    }
    if (type === "audit") {
      if (ws === null) return;
      const sec = Number(msg["sec"]);
      const grant = randomUUID();
      this.auditGrants.set(grant, { ws, sec });
      ws.once("close", () => this.auditGrants.delete(grant));
      if (ws.readyState === ws.OPEN) ws.send(JSON.stringify({ type: "audit", sec, grant }));
      return;
    }
    if (this.ignoreChoices && (type === "mode" || type === "scene" || type === "ram_disk" || type === "audio_sync")) return;
    if (type === "mode") {
      const m = msg["mode"];
      if (m === "ping" || m === "remember" || m === "show") {
        this.enterMode(m);
        this.broadcast(this.buildKeyframe(Math.round(this.coordNowMs() * 1000)));
      }
      return;
    }
    if (type === "scene") {
      const id = Number(msg["scene_id"]);
      if (Number.isInteger(id) && id >= 0 && id < this.sceneCount) {
        this.sceneId = id;
        this.showScene();
        this.broadcast(this.buildKeyframe(Math.round(this.coordNowMs() * 1000)));
      }
      return;
    }
    if (type === "ram_disk") {
      this.ramDiskMode = Boolean(msg["enabled"]);
      this.broadcast(this.buildKeyframe(Math.round(this.coordNowMs() * 1000)));
      return;
    }
    if (type === "audio_sync") {
      this.wantBeat(ws, Boolean(msg["enabled"]));
      return;
    }
    if (type === "inject_color") {
      const r = Math.max(0, Math.min(255, Number(msg["r"]) | 0));
      const g = Math.max(0, Math.min(255, Number(msg["g"]) | 0));
      const b = Math.max(0, Math.min(255, Number(msg["b"]) | 0));
      const glyph = Number(msg["glyph"]) || 32;
      const tileArg = msg["tile"];
      if (this.mode === "remember") {
        // Only a card takes a colour: no tile, or another one, is refused.
        const target = this.lineages.find((l) => l.tile === tileArg);
        if (!target) return;
        target.held = { color: [r, g, b], untilMs: this.coordNowMs() + REMEMBER_HOLD_MS };
        target.nextStepAtMs = this.coordNowMs();
      } else if (typeof tileArg === "number" && tileArg >= 0 && tileArg < BOARD_TILES) {
        const dab = { tile: tileArg, r, g, b, glyph };
        // Behind a whole picture a colour would wait a second and be painted over at once.
        if (this.mode === "show" && SHOW_SCENES[this.sceneId]?.everyFlap) this.dabs.set(dab.tile, dab);
        else this.pendingDeltas.push(dab);
      }
    }
  }

  /** The next `n` flips: a viewer's colour or the scene's, by turns while both wait. */
  private takeFlips(n: number): TileDelta[] {
    const batch: TileDelta[] = [];
    while (batch.length < n) {
      const dab = this.dabs.values().next().value;
      if (dab && (!this.dabbedLast || this.pendingDeltas.length === 0)) {
        this.dabs.delete(dab.tile);
        this.dabbedLast = true;
        batch.push(dab);
        continue;
      }
      const flip = this.pendingDeltas.shift();
      if (!flip) break;
      this.dabbedLast = false;
      batch.push(flip);
    }
    return batch;
  }

  private makeRecord(
    tile: number,
    r: number,
    g: number,
    b: number,
    glyph: number,
    gen: number,
    flags: number,
    offsetUs: number,
    armed: boolean,
  ): VmRecord {
    const seq = this.vmSeq++;
    // Realistic c9gd.metal-48xl timing profile (36-39 ms p50, ~51 ms p99, ~220 us vsock RTT).
    const jitter = (seq * 2654435761) >>> 0;
    const isTail = (jitter % 100) >= 96;
    const readyUs = isTail ? 48_000 + (jitter % 6_000) : 34_500 + (jitter % 5_500);
    const armWaitUs = armed ? 120_000 + (jitter % 45_000) : 120 + (jitter % 180);
    const pongUs = 160 + (jitter % 190);
    const goneUs = 33_000 + ((jitter >>> 8) % 6_000);
    const macTag = ((seq * 0x9e3779b1) ^ (tile * 0x85ebca6b) ^ (r << 16) ^ (g << 8) ^ b) >>> 0;
    const nonceLo = ((seq * 0xc2b2ae35) ^ 0x517cc1b7) >>> 0;

    return {
      tile,
      r,
      g,
      b,
      glyph,
      hostIdx: seq % 3,
      flags,
      vmSeq: seq,
      gen,
      // As from a host, a record is sent after its PONG: the PONGs of a tick's records are spread
      // over the tick that just ended.
      tStartDu: offsetUs - TICK_MS * 1000 - readyUs - armWaitUs - pongUs,
      dReadyUs: readyUs,
      dPingUs: armWaitUs,
      dPongUs: pongUs,
      dGoneUs: goneUs,
      macTag,
      nonceLo,
    };
  }

  private tick(): void {
    const nowMs = this.coordNowMs();
    const baseUs = Math.round(nowMs * 1000);
    const perTick = Math.max(1, Math.round(this.targetRate / 20));
    const records: VmRecord[] = [];
    let emitKeyframe = false;

    if (this.mode === "ping") {
      // Full-board 1,000 starts/s sweep: 50 verified microVMs every 50 ms tick.
      for (let i = 0; i < perTick; i++) {
        const tile = this.sweepTile;
        this.sweepTile = (this.sweepTile + 1) % BOARD_TILES;
        const col = tile % BOARD_COLS;
        const row = Math.floor(tile / BOARD_COLS);
        const wave = (Math.floor(this.vmSeq / 200) + Math.floor(col / 6) + Math.floor(row / 5)) % PING_PALETTE.length;
        const baseColor = PING_PALETTE[wave]!;
        this.tileCounts[tile] = (this.tileCounts[tile]! + 1) % 10;
        const glyph = 48 + this.tileCounts[tile]!; // full 0..9 Solari digit cycle per card
        const offsetUs = Math.round((i / perTick) * 50_000);
        // Check tail profile deterministically so p99 tail cards accent in Solari amber
        const jitter = (this.vmSeq * 2654435761) >>> 0;
        const isTail = (jitter % 100) >= 96;
        const r = isTail ? 245 : baseColor[0];
        const g = isTail ? 165 : baseColor[1];
        const b = isTail ? 36 : baseColor[2];
        const rec = this.makeRecord(
          tile,
          r,
          g,
          b,
          glyph,
          1,
          REC_FLAG_VERIFIED_MAC,
          offsetUs,
          false,
        );
        records.push(rec);
        const o = tile * 4;
        this.board[o] = r;
        this.board[o + 1] = g;
        this.board[o + 2] = b;
        this.board[o + 3] = glyph;
      }
    } else if (this.mode === "remember") {
      // 36 stateful snapshot-restore lineages advancing ~1 generation/s each so ~80% of cards
      // show verified solid faces + generation digits while ~20% are visibly mid-restore.
      for (const l of this.lineages) {
        if (nowMs < l.nextStepAtMs) continue;
        if (l.phase === 2) {
          // Enter restoring phase (empty outline until GET verifies old color & SHA-256 chain)
          l.phase = 1;
          l.nextStepAtMs = nowMs + 220;
          emitKeyframe = true;
          records.push(
            this.makeRecord(l.tile, l.r, l.g, l.b, 32, l.gen, REC_FLAG_VERIFIED_MAC, 0, false),
          );
        } else {
          // GET verified! Now mutate -> SET -> SNAPSHOT --stop -> fresh PID next gen.
          if (l.held && nowMs >= l.held.untilMs) l.held = null;
          const auto = FLAP_PALETTE[(l.gen + l.idx) % FLAP_PALETTE.length]!;
          const nextColor: [number, number, number] = l.held?.color ?? [auto.r, auto.g, auto.b];
          l.chosen = l.held !== null;
          l.gen += 1;
          l.r = nextColor[0];
          l.g = nextColor[1];
          l.b = nextColor[2];
          l.prevPid = l.lastPid;
          l.lastPid = this.nextPid++;
          l.snapshotUs = 155_000 + ((l.gen * 13_337) % 85_000);
          l.chainHex = sha256Step(l.chainHex, l.gen, l.r, l.g, l.b, l.lastPid);
          l.phase = 2;
          l.nextStepAtMs = nowMs + 1400 + ((l.idx * 71) % 900);
          emitKeyframe = true;
          const glyph = 48 + (l.gen % 10);
          const flags =
            REC_FLAG_VERIFIED_MAC |
            REC_FLAG_REMEMBER_GET_OK |
            (this.ramDiskMode ? REC_FLAG_DISK_VERIFIED : 0);
          records.push(
            this.makeRecord(l.tile, l.r, l.g, l.b, glyph, l.gen, flags, 5_000, false),
          );
          const o = l.tile * 4;
          this.board[o] = l.r;
          this.board[o + 1] = l.g;
          this.board[o + 2] = l.b;
          this.board[o + 3] = glyph;
        }
      }
    } else {
      // Show mode: delta-driven split-flap images & animations.
      const scene = SHOW_SCENES[this.sceneId] ?? SHOW_SCENES[0]!;
      // A scene of every flap has its next picture ready as soon as this one runs low.
      const frameIntervalMs = scene.everyFlap ? 0 : 1000 / scene.fps;
      const byClock = scene.id === NEW_YEAR_SCENE ? newYearStep(nowMs) : null;
      const due = this.pendingDeltas.length < perTick && nowMs - this.lastSceneAdvanceMs >= frameIntervalMs;
      if (scene.fps > 0 && (due || (byClock !== null && byClock !== this.sceneStep))) {
        this.sceneStep = byClock ?? this.sceneStep + 1;
        this.lastSceneAdvanceMs = nowMs;
        const changed = this.sceneDeltas(this.sceneStep);
        if (byClock === null) this.pendingDeltas.push(...changed);
        else {
          // What a slow host still had to flip is in this too. The number goes first, then the greeting; the sparkles
          // start lower at each step, so that none of the board goes without.
          const order = ({ tile, r, glyph }: TileDelta): number =>
            Math.min(newYearRank(r, glyph), newYearRank(this.board[tile * 4]!, this.board[tile * 4 + 3]!)) * BOARD_TILES + ((tile + BOARD_TILES - ((this.sceneStep * 280) % BOARD_TILES)) % BOARD_TILES);
          this.pendingDeltas = changed.sort((a, b) => order(a) - order(b));
        }
      }
      const batch = this.takeFlips(perTick);
      const armed = this.audioSyncActive && this.beatScenesArmed.includes(scene.id);
      for (let i = 0; i < batch.length; i++) {
        const d = batch[i]!;
        const offsetUs = armed ? 25_000 : Math.round((i / Math.max(1, batch.length)) * 45_000);
        const flags = REC_FLAG_VERIFIED_MAC | (armed ? REC_FLAG_BEAT_ARMED : 0);
        const rec = this.makeRecord(d.tile, d.r, d.g, d.b, d.glyph, this.sceneStep, flags, offsetUs, armed);
        records.push(rec);
        const o = d.tile * 4;
        this.board[o] = d.r;
        this.board[o + 1] = d.g;
        this.board[o + 2] = d.b;
        this.board[o + 3] = d.glyph;
      }
    }

    // Each record counts in the second of its PONG. Summaries are broadcast AFTER this tick's
    // records, so a second's records always precede its summary and frame sequence numbers
    // remain strictly monotonic.
    const scratch = new Uint8Array(VM_RECORD_LEN);
    const scratchView = new DataView(scratch.buffer);
    for (const r of records) {
      const tPongSec = Math.floor((baseUs + r.tStartDu + r.dReadyUs + r.dPingUs + r.dPongUs) / 1_000_000);
      let acc = this.openSecs.get(tPongSec);
      if (!acc) {
        acc = emptySecond();
        this.openSecs.set(tPongSec, acc);
      }
      writeVmRecord(scratchView, 0, r);
      acc.digest = fnv64UpdateBytes(acc.digest, scratch, 0, VM_RECORD_LEN);
      acc.verified += 1;
      acc.latencies.push(r.dReadyUs + r.dPongUs);
      acc.pongRtts.push(r.dPongUs);
      if ((r.flags & REC_FLAG_BEAT_ARMED) !== 0) {
        acc.beatErrs.push(((r.vmSeq * 197) % 1400) - 450);
      }
      let bucket = this.auditBySec.get(tPongSec);
      if (!bucket) {
        bucket = [];
        this.auditBySec.set(tPongSec, bucket);
        if (this.auditBySec.size > 15) {
          const oldest = Math.min(...this.auditBySec.keys());
          this.auditBySec.delete(oldest);
        }
      }
      bucket.push(r);
    }

    // A later tick's records have their PONGs no earlier than one tick before now, however soon
    // it comes, so the seconds before that are complete (one with no records included).
    const pendingSummaries: SecondSummary[] = [];
    const openFrom = Math.floor((nowMs - TICK_MS) / 1000);
    for (; this.nextSec < openFrom; this.nextSec++) {
      pendingSummaries.push(this.takeSecondSummary(this.nextSec));
    }

    if (records.length > 0 && this.clients.size > 0) {
      const tickBytes = encodeStreamFrame({
        kind: "tick",
        mode: this.mode,
        flags: this.streamFlags(),
        seq: this.seq++,
        baseUs,
        records,
      });
      this.broadcast(tickBytes);
    }
    if (this.clients.size > 0) {
      for (const summary of pendingSummaries) {
        this.broadcast(
          encodeStreamFrame({
            kind: "summary",
            mode: this.mode,
            flags: this.streamFlags(),
            seq: this.seq++,
            baseUs,
            summary,
          }),
        );
      }
    }
    if (emitKeyframe && this.clients.size > 0) {
      this.broadcast(this.buildKeyframe(baseUs));
    }
  }

  private takeSecondSummary(sec: number): SecondSummary {
    const pct = (arr: number[], q: number): number => {
      if (arr.length === 0) return 0;
      const sorted = arr.slice().sort((a, b) => a - b);
      const idx = Math.min(sorted.length - 1, Math.floor(sorted.length * q));
      return sorted[idx]!;
    };
    const acc = this.openSecs.get(sec) ?? emptySecond();
    this.openSecs.delete(sec);
    return {
      secUnix: sec,
      verifiedCount: acc.verified,
      failedCount: acc.failed,
      p50StartToPongUs: pct(acc.latencies, 0.5),
      p99StartToPongUs: pct(acc.latencies, 0.99),
      p50PongRttUs: pct(acc.pongRtts, 0.5),
      beatErrP50Us: pct(acc.beatErrs, 0.5),
      beatErrP99Us: pct(acc.beatErrs, 0.99),
      digestFnv64: acc.digest,
      activeHosts: 1,
      sceneId: this.sceneId,
    };
  }
}
