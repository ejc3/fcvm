// Pure deterministic state & playout engine for `?mode=starts` (Solari split-flap 3-mode demo).
// Every rule lives here with zero host APIs, zero randomness, and zero wall-clock calls.

import {
  BOARD_COLS,
  BOARD_ROWS,
  BOARD_TILES,
  fnv64Init,
  fnv64UpdateBytes,
  REC_FLAG_BEAT_ARMED,
  REC_FLAG_DISK_VERIFIED,
  REC_FLAG_FAILED,
  REC_FLAG_REMEMBER_GET_OK,
  REC_FLAG_STALE_BOARD,
  REC_FLAG_VERIFIED_MAC,
  recordTimingsUs,
  STREAM_FLAG_AUDIO_SYNC,
  STREAM_FLAG_RAM_DISK,
  STREAM_FLAG_SIMULATED,
  VM_RECORD_LEN,
  writeVmRecord,
  type LineageSummary,
  type SecondSummary,
  type StartsSubMode,
  type StreamFrame,
  type VmRecord,
  LINEAGE_FLAG_VIEWER_COLOR,
} from "./starts-proto.ts";
import type { NoVideo } from "./novideo.ts";
import { BEAT_SCENES_UNSAID, DEFAULT_BOARD, FLAP_PALETTE, SHOW_SCENES, UNSTATED_SCENE_COUNT } from "./starts-scenes.ts";

/** Fixed playout delay (ms) so every tile flips at its exact measured timestamp `t_pong + D`. */
export const DEFAULT_PLAYOUT_DELAY_MS = 300;
/** Mechanical split-flap leaf flip duration (ms). */
export const FLAP_ANIM_MS = 135;
/** How many recent verified VMs we retain for the rolling phase waterfall strip. */
export const WATERFALL_CAP = 32;

export interface TileFlapState {
  /** Currently revealed color & glyph (strictly from verified PONG / GET). */
  r: number;
  g: number;
  b: number;
  glyph: number;
  /** Previous face shown on the upper/folding flap during the 135 ms mechanical flip. */
  prevR: number;
  prevG: number;
  prevB: number;
  prevGlyph: number;
  /** Coordinator clock ms when the mechanical flip began (`t_pong`). */
  flipAtMs: number;
  /** Latest receipt-ordering watermark (`revealAtMs`, `vmSeq`), kept across same-mode reconnects. */
  watermarkMs: number;
  watermarkSeq: number;
  /** Coordinator clock ms when teardown completes (`t_gone`). */
  goneAtMs: number;
  /** True once this tile has ever received a verified VM receipt. */
  hasReceipt: boolean;
  /** True while Mode 2 lineage is restoring (empty outline until GET verifies state). */
  outlineOnly: boolean;
  /** Committed generation whose phase-1 restore activated `outlineOnly` (cleared only by a receipt with `gen > outlineGen`). */
  outlineGen: number | null;
  /** Latest full VM receipt for tap-to-inspect. */
  lastReceipt: InspectedVmReceipt | null;
}

export interface InspectedVmReceipt {
  tile: number;
  col: number;
  row: number;
  vmSeq: number;
  gen: number;
  hostIdx: number;
  r: number;
  g: number;
  b: number;
  glyph: string;
  verifiedMac: boolean;
  rememberGetOk: boolean;
  diskVerified: boolean;
  beatArmed: boolean;
  failed: boolean;
  macTagHex: string;
  nonceLoHex: string;
  tStartUs: number;
  tPongUs: number;
  tGoneUs: number;
  readyUs: number;
  armWaitUs: number;
  pongRttUs: number;
  startToPongUs: number;
  teardownUs: number;
  totalUs: number;
  /** The audit endpoint of the host that produced this receipt; its NDJSON holds this receipt's record. */
  auditOrigin: string;
  /** The receipt's place in the order the page got them, across hosts. */
  arrival: number;
}

export interface PendingEvent {
  revealAtMs: number;
  receipt: InspectedVmReceipt;
  rawFlags: number;
}

export interface StartsEngineState {
  mode: StartsSubMode;
  sceneId: number;
  /** How many scenes the serving host says it draws; a page offers no scene beyond them. */
  sceneCount: number;
  ramDiskMode: boolean;
  audioSyncActive: boolean;
  simulated: boolean;
  connected: boolean;
  playoutDelayMs: number;
  /** The scenes the serving host holds for the beat (`beat_scenes` in its `sync_reply`). */
  beatScenes: readonly number[];
  /** Last frame sequence number received from the binary stream. */
  lastSeq: number;
  gapCount: number;
  droppedRecords: number;
  /** Latest coordinator monotonic time seen (ms), used as reference when synced clock advances. */
  latestCoordMs: number;
  /** Total verified starts observed in this session (incremented strictly at reveal time). */
  totalVerified: number;
  totalFailed: number;
  /** Most recent 1 Hz server summary. */
  lastSummary: SecondSummary | null;
  /** Rolling 60-second history of verified starts/sec from SecondSummary frames. */
  rateHistory: number[];
  /** Number of 1 Hz digests verified identically against the local FNV-64 accumulator. */
  digestsMatched: number;
  digestsMismatched: number;
  /** Rolling per-second FNV-64 accumulators (handles ticks straddling a second boundary). */
  accumBySec: Map<number, { digest: bigint; count: number }>;
  /** Coordinator unix second when the client first connected (pre-connect/connect seconds are partial). */
  connectedCoordSec: number | null;
  /** The audit endpoint of the host serving the stream now: receipts and summaries are stamped with it. */
  auditOrigin: string;
  /** The audit endpoint of the host that sent `lastSummary`. */
  lastSummaryOrigin: string;
  /** True until the current WebSocket connection hydrates from its first keyframe. */
  needsHydration: boolean;
  /** True right after reconnect until the first broadcast frame rebases sequence tracking if the coordinator restarted. */
  expectRebaseSeq: boolean;
  /** Mode and scene of the last keyframe applied to `tiles`, independent of Tick/Summary metadata. */
  appliedBoardMode: StartsSubMode | null;
  appliedBoardSceneId: number | null;
  /** All 1,000 Solari split-flap tiles. */
  tiles: TileFlapState[];
  /** Active Mode 2 stateful lineages keyed by tile index. */
  lineages: Map<number, LineageSummary>;
  /** Per card with a viewer's colour, the generation at which this page first saw that colour. */
  keptSince: Map<number, { gen: number; rgb: number }>;
  /** Events waiting for their exact playout timestamp `t_pong + D`. */
  pending: PendingEvent[];
  /** Rolling recent verified VMs for the 4-phase waterfall strip. */
  waterfall: InspectedVmReceipt[];
  /** Currently inspected tile index (null if drawer closed). */
  selectedTile: number | null;
  /**
   * The VM the inspector shows: a copy of the one selected, or of the first to flip a tile that
   * had none. Later flips do not change it.
   */
  pinnedReceipt: InspectedVmReceipt | null;
  /**
   * Immutable lineage snapshot pinned alongside `pinnedReceipt`, or null when there was none to
   * pin: the inspector then reads the serving host's for the receipt it shows (`liveLineageFor`).
   */
  pinnedLineage: LineageSummary | null;
  /** Total flips triggered in the last `advancePlayout` call (drives mechanical clack SFX). */
  flipsInLastStep: number;
  /**
   * Set when the stream moves to another host: the next hydrating keyframe in Ping mode leaves a
   * tile the host has not drawn yet showing its last face instead of clearing it.
   */
  keepFacesOnHydrate: boolean;
  /**
   * The mode and scene the page asked a new host for. Until a keyframe in them arrives the
   * host's other frames do not change the board or the mode the page shows.
   */
  holdIdentity: { mode: StartsSubMode; sceneId: number } | null;
  /** The mode and scene this viewer last pressed, until the host's keyframe in them arrives. */
  asked: { mode: StartsSubMode; sceneId: number } | null;
  receiptsSeen: number;
}

function emptyTile(): TileFlapState {
  return {
    r: 22,
    g: 24,
    b: 28,
    glyph: 32,
    prevR: 22,
    prevG: 24,
    prevB: 28,
    prevGlyph: 32,
    flipAtMs: -1e9,
    watermarkMs: -1e9,
    watermarkSeq: 0,
    goneAtMs: -1e9,
    hasReceipt: false,
    outlineOnly: false,
    outlineGen: null,
    lastReceipt: null,
  };
}

/** A recent VM's duration, as its row in the rail says it: in seconds once ms would pass five digits. */
export function fmtVmDuration(us: number): string {
  return us < 99_999_950 ? `${(us / 1000).toFixed(1)} ms` : `${(us / 1_000_000).toFixed(1)} s`;
}

export function createStartsState(): StartsEngineState {
  const tiles: TileFlapState[] = new Array(BOARD_TILES);
  for (let i = 0; i < BOARD_TILES; i++) {
    tiles[i] = emptyTile();
  }
  return {
    mode: DEFAULT_BOARD.mode,
    sceneId: DEFAULT_BOARD.sceneId,
    sceneCount: UNSTATED_SCENE_COUNT,
    ramDiskMode: false,
    audioSyncActive: false,
    simulated: false,
    connected: false,
    playoutDelayMs: DEFAULT_PLAYOUT_DELAY_MS,
    beatScenes: BEAT_SCENES_UNSAID,
    lastSeq: 0,
    gapCount: 0,
    droppedRecords: 0,
    latestCoordMs: 0,
    totalVerified: 0,
    totalFailed: 0,
    lastSummary: null,
    rateHistory: [],
    digestsMatched: 0,
    digestsMismatched: 0,
    accumBySec: new Map(),
    connectedCoordSec: null,
    auditOrigin: "",
    lastSummaryOrigin: "",
    needsHydration: true,
    expectRebaseSeq: false,
    appliedBoardMode: null,
    appliedBoardSceneId: null,
    tiles,
    lineages: new Map(),
    keptSince: new Map(),
    pending: [],
    waterfall: [],
    selectedTile: null,
    pinnedReceipt: null,
    pinnedLineage: null,
    flipsInLastStep: 0,
    keepFacesOnHydrate: false,
    holdIdentity: null,
    asked: null,
    receiptsSeen: 0,
  };
}

const SCRATCH_REC = new Uint8Array(VM_RECORD_LEN);
const SCRATCH_VIEW = new DataView(SCRATCH_REC.buffer);

function toReceipt(baseUs: number, rec: VmRecord, auditOrigin: string, arrival: number): InspectedVmReceipt {
  const t = recordTimingsUs(rec);
  const tStartUs = baseUs + rec.tStartDu;
  const tPongUs = tStartUs + t.startToPongUs;
  const tGoneUs = tPongUs + t.teardownUs;
  const col = rec.tile % BOARD_COLS;
  const row = Math.floor(rec.tile / BOARD_COLS);
  const glyph = rec.glyph >= 32 && rec.glyph <= 126 ? String.fromCharCode(rec.glyph) : " ";
  return {
    tile: rec.tile,
    col,
    row,
    vmSeq: rec.vmSeq,
    gen: rec.gen,
    hostIdx: rec.hostIdx,
    r: rec.r,
    g: rec.g,
    b: rec.b,
    glyph,
    verifiedMac: (rec.flags & REC_FLAG_VERIFIED_MAC) !== 0,
    rememberGetOk: (rec.flags & REC_FLAG_REMEMBER_GET_OK) !== 0,
    diskVerified: (rec.flags & REC_FLAG_DISK_VERIFIED) !== 0,
    beatArmed: (rec.flags & REC_FLAG_BEAT_ARMED) !== 0,
    failed: (rec.flags & REC_FLAG_FAILED) !== 0,
    macTagHex: (rec.macTag >>> 0).toString(16).padStart(8, "0"),
    nonceLoHex: (rec.nonceLo >>> 0).toString(16).padStart(8, "0"),
    tStartUs,
    tPongUs,
    tGoneUs,
    readyUs: t.readyUs,
    armWaitUs: t.armWaitUs,
    pongRttUs: t.pongRttUs,
    startToPongUs: t.startToPongUs,
    teardownUs: t.teardownUs,
    totalUs: t.totalUs,
    auditOrigin,
    arrival,
  };
}

/** Mark the engine as reconnecting so the next keyframe re-hydrates `tiles` and rebases sequence tracking on coordinator restart. */
export function markStartsReconnect(state: StartsEngineState): void {
  state.needsHydration = true;
  state.expectRebaseSeq = true;
  state.connectedCoordSec = null;
  state.keepFacesOnHydrate = true;
  // Another socket, perhaps another host: it has not said yet which scenes it holds.
  state.beatScenes = BEAT_SCENES_UNSAID;
}

/**
 * The stream now comes from another host, whose clock and sequence numbers are its own. Settle
 * what is queued (each receipt is already counted at its reveal, so nothing is lost), then forget
 * the old host's time: playout reference, per-tile reveal watermarks, flip and teardown stamps,
 * the open FNV-64 seconds and the sequence number. The board keeps every face it shows.
 */
export function rebaseStartsClock(state: StartsEngineState): void {
  const queued = state.pending.splice(0);
  if (queued.length > 1) {
    queued.sort((a, b) => a.revealAtMs - b.revealAtMs || a.receipt.vmSeq - b.receipt.vmSeq);
  }
  for (let i = 0; i < queued.length; i++) {
    applyPendingEvent(state, queued[i]!, false);
  }
  state.latestCoordMs = 0;
  state.lastSeq = 0;
  state.keptSince.clear();
  state.accumBySec.clear();
  for (let i = 0; i < state.tiles.length; i++) {
    const tile = state.tiles[i]!;
    tile.watermarkMs = -1e9;
    tile.watermarkSeq = 0;
    tile.flipAtMs = -1e9;
    tile.goneAtMs = -1e9;
    tile.prevR = tile.r;
    tile.prevG = tile.g;
    tile.prevB = tile.b;
    tile.prevGlyph = tile.glyph;
  }
}

function isBlankFace(board: Uint8Array, o: number): boolean {
  return board[o] === 22 && board[o + 1] === 24 && board[o + 2] === 28 && board[o + 3] === 32;
}

/** Ingest one decoded binary stream frame into `state` (mutates in place for zero-GC 60 fps). */
export function ingestStreamFrame(state: StartsEngineState, frame: StreamFrame): void {
  const frameCoordMs = frame.baseUs / 1000;
  if (frameCoordMs > state.latestCoordMs) {
    state.latestCoordMs = frameCoordMs;
  }
  const held = state.holdIdentity;
  if (held !== null && frame.kind === "keyframe" && frame.mode === held.mode && frame.sceneId === held.sceneId) {
    state.holdIdentity = null;
  }
  const asked = state.asked;
  if (asked !== null && state.holdIdentity === null && frame.kind === "keyframe" && frame.mode === asked.mode && frame.sceneId === asked.sceneId) {
    state.asked = null;
  }
  // A new host has been asked for the mode and scene the page shows: until it answers with a
  // keyframe in them, its frames in another mode do not move the page's mode or its board.
  // Until it does, nothing from the new host paints or changes the page's scene: its ticks only
  // count (they carry no scene, so a different one cannot be told from the same).
  const holding = state.holdIdentity !== null;
  if (!holding) {
    state.mode = frame.mode;
    state.audioSyncActive = (frame.flags & STREAM_FLAG_AUDIO_SYNC) !== 0;
    state.ramDiskMode = (frame.flags & STREAM_FLAG_RAM_DISK) !== 0;
    state.simulated = (frame.flags & STREAM_FLAG_SIMULATED) !== 0;
  }

  if (frame.kind === "gap") {
    state.gapCount += 1;
    state.droppedRecords += frame.droppedRecords;
    state.needsHydration = true;
    return;
  }

  if (frame.seq > 0) {
    if (state.expectRebaseSeq) {
      state.expectRebaseSeq = false;
      if (state.lastSeq > 0 && frame.seq > state.lastSeq + 1) {
        state.gapCount += 1;
      }
      state.lastSeq = frame.seq;
    } else {
      if (state.lastSeq > 0 && frame.seq > state.lastSeq + 1) {
        state.gapCount += 1;
      }
      if (frame.seq > state.lastSeq) {
        state.lastSeq = frame.seq;
      }
    }
  }

  if (frame.kind === "keyframe") {
    // The connection's partial second starts at its first keyframe, whether or not that keyframe
    // may paint: the ticks that follow count toward the digest from here.
    if (state.connectedCoordSec === null && frame.baseUs > 0) {
      state.connectedCoordSec = Math.floor(frame.baseUs / 1_000_000);
    }
    if (state.holdIdentity !== null && (frame.mode !== state.holdIdentity.mode || frame.sceneId !== state.holdIdentity.sceneId)) {
      return;
    }
    const boardIdentityChanged =
      state.appliedBoardMode !== frame.mode || state.appliedBoardSceneId !== frame.sceneId;
    const boardTransition = state.needsHydration || boardIdentityChanged;
    state.sceneId = frame.sceneId;
    if (boardTransition) {
      state.needsHydration = false;
      state.appliedBoardMode = frame.mode;
      state.appliedBoardSceneId = frame.sceneId;
      // Mark buffered events from the superseded mode/scene as stale for board painting while
      // keeping them in `state.pending` so receipt accounting remains exact.
      for (let i = 0; i < state.pending.length; i++) {
        state.pending[i]!.rawFlags |= REC_FLAG_STALE_BOARD;
      }
      const n = Math.min(BOARD_TILES, frame.cols * frame.rows);
      const keepFaces = state.keepFacesOnHydrate && frame.mode === "ping";
      state.keepFacesOnHydrate = false;
      for (let i = 0; i < n; i++) {
        const o = i * 4;
        const tile = state.tiles[i]!;
        if (keepFaces && isBlankFace(frame.board, o)) continue;
        tile.r = frame.board[o]!;
        tile.g = frame.board[o + 1]!;
        tile.b = frame.board[o + 2]!;
        tile.glyph = frame.board[o + 3]!;
        tile.prevR = tile.r;
        tile.prevG = tile.g;
        tile.prevB = tile.b;
        tile.prevGlyph = tile.glyph;
        tile.flipAtMs = -1e9;
        if (boardIdentityChanged) {
          tile.watermarkMs = -1e9;
          tile.watermarkSeq = 0;
        }
        tile.outlineOnly = false;
        tile.outlineGen = null;
      }
      state.lineages.clear();
      for (const l of frame.lineages) {
        state.lineages.set(l.tile, l);
        noteKept(state, l);
        if (frame.mode !== "remember") continue;
        const tile = state.tiles[l.tile];
        if (tile) {
          const isRestoring = l.phase === 1 && (l.flags & 1) === 0;
          tile.outlineOnly = isRestoring;
          tile.outlineGen = isRestoring ? l.gen : null;
          if (!isRestoring) {
            tile.r = l.r;
            tile.g = l.g;
            tile.b = l.b;
          }
        }
      }
    } else {
      // Routine keyframe within the same mode/scene: update lineage metadata and apply phase-1
      // restoring outlines immediately, but never reveal phase-2 colors early ahead of the
      // receipt's `t_pong + D` playout reveal.
      state.lineages.clear();
      for (const l of frame.lineages) {
        state.lineages.set(l.tile, l);
        noteKept(state, l);
        if (frame.mode !== "remember") continue;
        const tile = state.tiles[l.tile];
        if (tile && l.phase === 1 && (l.flags & 1) === 0) {
          tile.outlineOnly = true;
          tile.outlineGen = l.gen;
        } else if (tile && l.phase === 0) {
          // The lineage began again from the base: the outline waited for a later generation than
          // the lost one, and the new ones count from 1.
          tile.outlineOnly = false;
          tile.outlineGen = null;
        }
      }
    }
    return;
  }

  if (frame.kind === "summary") {
    const isFirstPartialSec = state.lastSummary === null;
    const s = frame.summary;
    const isConnectPartial =
      isFirstPartialSec || (state.connectedCoordSec !== null && s.secUnix <= state.connectedCoordSec);
    state.lastSummary = s;
    state.lastSummaryOrigin = state.auditOrigin;
    if (!holding) state.sceneId = s.sceneId;
    state.rateHistory.push(s.verifiedCount);
    if (state.rateHistory.length > 60) {
      state.rateHistory.shift();
    }
    const acc = state.accumBySec.get(s.secUnix);
    if (acc && acc.count > 0) {
      if (acc.digest === s.digestFnv64 && acc.count === s.verifiedCount) {
        state.digestsMatched += 1;
      } else if (!isConnectPartial) {
        state.digestsMismatched += 1;
      }
      state.accumBySec.delete(s.secUnix);
    }
    for (const k of state.accumBySec.keys()) {
      if (k < s.secUnix - 3) state.accumBySec.delete(k);
    }
    return;
  }

  // TICK frame: queue verified events for exact playout at `t_pong + D` and update FNV-64 digest.
  for (let i = 0; i < frame.records.length; i++) {
    const rec = frame.records[i]!;
    if (rec.tile >= BOARD_TILES) continue;
    const receipt = toReceipt(frame.baseUs, rec, state.auditOrigin, (state.receiptsSeen += 1));
    const sec = Math.floor(receipt.tPongUs / 1_000_000);
    if (receipt.verifiedMac && !receipt.failed) {
      let acc = state.accumBySec.get(sec);
      if (!acc) {
        acc = { digest: fnv64Init(), count: 0 };
        state.accumBySec.set(sec, acc);
      }
      writeVmRecord(SCRATCH_VIEW, 0, rec);
      acc.digest = fnv64UpdateBytes(acc.digest, SCRATCH_REC, 0, VM_RECORD_LEN);
      acc.count += 1;
    }
    state.pending.push({
      revealAtMs: receipt.tPongUs / 1000 + state.playoutDelayMs,
      receipt,
      rawFlags:
        holding || (state.appliedBoardMode !== null && frame.mode !== state.appliedBoardMode)
          ? rec.flags | REC_FLAG_STALE_BOARD
          : rec.flags,
    });
  }
  // Keep pending animation work bounded if a tab was backgrounded or paused, compacting evicted
  // receipts into per-tile state so Paint/Show/Remember changes are never lost on resume.
  if (state.pending.length > 6000) {
    const evicted = state.pending.splice(0, state.pending.length - 6000);
    if (evicted.length > 1) {
      evicted.sort((a, b) => a.revealAtMs - b.revealAtMs || a.receipt.vmSeq - b.receipt.vmSeq);
    }
    for (let i = 0; i < evicted.length; i++) {
      applyPendingEvent(state, evicted[i]!, false);
    }
  }
}

function applyPendingEvent(state: StartsEngineState, ev: PendingEvent, animate: boolean): boolean {
  const r = ev.receipt;
  if (r.failed || !r.verifiedMac) {
    state.totalFailed += 1;
    return false;
  }
  state.totalVerified += 1;
  // Superseded scene/mode completions stay in totalVerified and FNV-64 audit digest,
  // without painting stale colors over the newer scene's board.
  if ((ev.rawFlags & REC_FLAG_STALE_BOARD) !== 0) {
    return false;
  }
  const tile = state.tiles[r.tile]!;
  if (
    ev.revealAtMs < tile.watermarkMs ||
    (ev.revealAtMs === tile.watermarkMs && r.vmSeq < tile.watermarkSeq)
  ) {
    return false;
  }
  const glyph = r.glyph.charCodeAt(0) || 32;
  if (animate) {
    tile.prevR = tile.r;
    tile.prevG = tile.g;
    tile.prevB = tile.b;
    tile.prevGlyph = tile.glyph;
    tile.flipAtMs = ev.revealAtMs;
  } else {
    tile.prevR = r.r;
    tile.prevG = r.g;
    tile.prevB = r.b;
    tile.prevGlyph = glyph;
    tile.flipAtMs = -1e9;
  }
  tile.r = r.r;
  tile.g = r.g;
  tile.b = r.b;
  tile.glyph = glyph;
  tile.watermarkMs = ev.revealAtMs;
  tile.watermarkSeq = r.vmSeq;
  tile.goneAtMs = ev.revealAtMs + r.teardownUs / 1000;
  tile.hasReceipt = true;
  if (state.mode === "remember") {
    if (!r.rememberGetOk) {
      tile.outlineOnly = true;
      tile.outlineGen = r.gen;
    } else if (tile.outlineGen === null || r.gen > tile.outlineGen) {
      tile.outlineOnly = false;
      tile.outlineGen = null;
    }
  } else {
    tile.outlineOnly = false;
    tile.outlineGen = null;
  }
  tile.lastReceipt = r;
  // A tile selected before any VM had flipped it shows its first one, and stays on it.
  if (state.selectedTile === r.tile && state.pinnedReceipt === null) state.pinnedReceipt = { ...r };
  if (animate) {
    state.waterfall.push(r);
    if (state.waterfall.length > WATERFALL_CAP) {
      state.waterfall.shift();
    }
  }
  return true;
}

/**
 * Release all queued events whose exact playout time `t_pong + D <= playoutCoordMs`.
 * Returns the number of tiles flipped during this step.
 */
export function advancePlayout(state: StartsEngineState, playoutCoordMs: number): number {
  let flips = 0;
  let writeIdx = 0;
  const due: PendingEvent[] = [];
  for (let i = 0; i < state.pending.length; i++) {
    const ev = state.pending[i]!;
    if (ev.revealAtMs > playoutCoordMs) {
      state.pending[writeIdx++] = ev;
    } else {
      due.push(ev);
    }
  }
  state.pending.length = writeIdx;

  // Order eligible reveals chronologically (by reveal timestamp, then vmSeq) so out-of-order
  // completions caused by slower teardown never roll back a newer reveal on the same tile.
  if (due.length > 1) {
    due.sort((a, b) => a.revealAtMs - b.revealAtMs || a.receipt.vmSeq - b.receipt.vmSeq);
  }

  for (let i = 0; i < due.length; i++) {
    if (applyPendingEvent(state, due[i]!, true)) {
      flips += 1;
    }
  }
  state.flipsInLastStep = flips;
  return flips;
}

export interface StartsHudSnapshot {
  mode: StartsSubMode;
  sceneId: number;
  /** What the mode and scene buttons show as pressed (`chosenBoard`); the rest of the page follows the board. */
  chosen: { mode: StartsSubMode; sceneId: number };
  sceneLabel: string;
  ramDiskMode: boolean;
  audioSyncActive: boolean;
  simulated: boolean;
  connected: boolean;
  playoutDelayMs: number;
  /** The scenes the serving host holds for the beat (`beat_scenes` in its `sync_reply`). */
  beatScenes: readonly number[];
  verifiedPerSec: number;
  totalVerified: number;
  totalFailed: number;
  p50StartToPongMs: number | null;
  p99StartToPongMs: number | null;
  p50PongRttUs: number | null;
  beatErrP50Us: number | null;
  beatErrP99Us: number | null;
  activeHosts: number;
  gapCount: number;
  droppedRecords: number;
  digestsMatched: number;
  digestsMismatched: number;
  rateHistory: readonly number[];
  waterfall: readonly InspectedVmReceipt[];
  selectedTile: number | null;
  selectedReceipt: InspectedVmReceipt | null;
  selectedLineage: LineageSummary | null;
  /** Restarts the selected card has kept a viewer's colour, as the card is now; null without one. */
  selectedKept: number | null;
  /** The receipt shown is of the VM that flipped its tile last. */
  selectedIsLatest: boolean;
  /** The VM that has flipped the tile since the one shown, or null. */
  newerVmSeq: number | null;
  lastSummarySec: number | null;
  lastSummaryOrigin: string;
  palette: typeof FLAP_PALETTE;
  scenes: typeof SHOW_SCENES;
}

function noteKept(state: StartsEngineState, l: LineageSummary): void {
  if ((l.flags & LINEAGE_FLAG_VIEWER_COLOR) === 0) {
    state.keptSince.delete(l.tile);
    return;
  }
  const rgb = (l.r << 16) | (l.g << 8) | l.b;
  const since = state.keptSince.get(l.tile);
  if (!since || since.rgb !== rgb || l.gen < since.gen) state.keptSince.set(l.tile, { gen: l.gen, rgb });
}

/** How many restarts `tile`'s card has kept a viewer's colour, or null when it has none. */
function keptRestarts(state: StartsEngineState, tile: number): number | null {
  const l = state.lineages.get(tile);
  const since = state.keptSince.get(tile);
  return l && since ? l.gen - since.gen : null;
}

/** A host numbers its own VMs, so a number names a VM only with its host. */
function sameVm(a: InspectedVmReceipt, b: InspectedVmReceipt): boolean {
  return a.vmSeq === b.vmSeq && a.auditOrigin === b.auditOrigin;
}

/** Pin the currently displayed receipt & lineage for `tile` so live flips do not mutate under the reader. */
export function pinTileSelection(state: StartsEngineState, tile: number | null): void {
  if (tile === null || tile < 0 || tile >= BOARD_TILES) {
    state.selectedTile = null;
    state.pinnedReceipt = null;
    state.pinnedLineage = null;
    return;
  }
  state.selectedTile = tile;
  const rec = state.tiles[tile]?.lastReceipt ?? null;
  state.pinnedReceipt = rec ? { ...rec } : null;
  state.pinnedLineage = pinLineageFor(state, tile, rec);
}

/** The serving host's lineage for `tile`, unless the receipt shown was produced by another host. */
function liveLineageFor(state: StartsEngineState, tile: number, rec: InspectedVmReceipt | null): LineageSummary | null {
  if (rec !== null && rec.auditOrigin !== state.auditOrigin) return null;
  return state.lineages.get(tile) ?? null;
}

/** A copy of the lineage that belongs to `rec`, to pin beside it. */
function pinLineageFor(state: StartsEngineState, tile: number, rec: InspectedVmReceipt | null): LineageSummary | null {
  const lin = liveLineageFor(state, tile, rec);
  return lin ? { ...lin } : null;
}

/** Pin a specific historical receipt (e.g. from the rolling waterfall strip). */
export function pinSpecificReceipt(state: StartsEngineState, receipt: InspectedVmReceipt): void {
  state.selectedTile = receipt.tile;
  state.pinnedReceipt = { ...receipt };
  state.pinnedLineage = pinLineageFor(state, receipt.tile, receipt);
}

/** WCAG 2.1 linearized sRGB relative luminance (0..1). */
export function srgbRelativeLuminance(r: number, g: number, b: number): number {
  const lin = (c: number) => {
    const s = Math.max(0, Math.min(255, c)) / 255;
    return s <= 0.04045 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
  };
  return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
}

/** WCAG contrast ratio between two RGB colors (>= 1.0). */
export function contrastRatioRgb(
  a: readonly [number, number, number],
  b: readonly [number, number, number],
): number {
  const la = srgbRelativeLuminance(a[0], a[1], a[2]);
  const lb = srgbRelativeLuminance(b[0], b[1], b[2]);
  const hi = Math.max(la, lb);
  const lo = Math.min(la, lb);
  return (hi + 0.05) / (lo + 0.05);
}

/** Pick dark or light Solari glyph ink maximizing WCAG contrast (threshold 0.1791). */
export function pickContrastInk(r: number, g: number, b: number): "#0d0f14" | "#f2f5f0" {
  return srgbRelativeLuminance(r, g, b) > 0.1791 ? "#0d0f14" : "#f2f5f0";
}

/** What the mode and scene buttons show as pressed: the viewer's own press at once, before the host has answered it. */
export function chosenBoard(state: StartsEngineState): { mode: StartsSubMode; sceneId: number } {
  return state.asked ?? { mode: state.mode, sceneId: state.sceneId };
}

export function buildHudSnapshot(state: StartsEngineState): StartsHudSnapshot {
  const s = state.lastSummary;
  const scene = SHOW_SCENES.find((sc) => sc.id === state.sceneId) ?? SHOW_SCENES[0]!;
  const tile = state.selectedTile;
  const last = tile === null ? null : (state.tiles[tile]?.lastReceipt ?? null);
  const selectedReceipt = tile === null ? null : state.pinnedReceipt;
  const selectedIsLatest = selectedReceipt !== null && last !== null && sameVm(selectedReceipt, last);
  // So that a receipt picked from the recent list is never offered an older one. One host's
  // receipts compare by pong time. Two hosts' clocks do not compare, so theirs go by which
  // reached the page first.
  const newer =
    selectedReceipt !== null &&
    last !== null &&
    !selectedIsLatest &&
    (last.auditOrigin === selectedReceipt.auditOrigin ? last.tPongUs >= selectedReceipt.tPongUs : last.arrival > selectedReceipt.arrival);
  const selectedLineage =
    tile === null
      ? null
      : (state.pinnedLineage ?? (selectedReceipt === null || selectedIsLatest ? liveLineageFor(state, tile, selectedReceipt) : null));
  return {
    mode: state.mode,
    sceneId: state.sceneId,
    chosen: chosenBoard(state),
    sceneLabel: scene.label,
    ramDiskMode: state.ramDiskMode,
    audioSyncActive: state.audioSyncActive,
    simulated: state.simulated,
    connected: state.connected,
    playoutDelayMs: state.playoutDelayMs,
    beatScenes: state.beatScenes,
    verifiedPerSec: s ? s.verifiedCount : 0,
    totalVerified: state.totalVerified,
    totalFailed: state.totalFailed,
    p50StartToPongMs: s && s.verifiedCount > 0 ? s.p50StartToPongUs / 1000 : null,
    p99StartToPongMs: s && s.verifiedCount > 0 ? s.p99StartToPongUs / 1000 : null,
    p50PongRttUs: s && s.verifiedCount > 0 ? s.p50PongRttUs : null,
    beatErrP50Us: s && s.verifiedCount > 0 ? s.beatErrP50Us : null,
    beatErrP99Us: s && s.verifiedCount > 0 ? s.beatErrP99Us : null,
    activeHosts: s ? s.activeHosts : 0,
    gapCount: state.gapCount,
    droppedRecords: state.droppedRecords,
    digestsMatched: state.digestsMatched,
    digestsMismatched: state.digestsMismatched,
    rateHistory: state.rateHistory.slice(),
    waterfall: state.waterfall.slice(),
    selectedTile: tile,
    selectedReceipt,
    selectedLineage,
    selectedKept: tile === null ? null : keptRestarts(state, tile),
    selectedIsLatest,
    newerVmSeq: newer ? last.vmSeq : null,
    lastSummarySec: s ? s.secUnix : null,
    lastSummaryOrigin: state.lastSummaryOrigin,
    palette: FLAP_PALETTE,
    scenes: SHOW_SCENES.slice(0, state.sceneCount),
  };
}

/** Board grid dimensions adjusted for mobile portrait (25x40) vs desktop landscape (40x25). */
export function boardDimensions(portrait: boolean): { cols: number; rows: number } {
  return portrait ? { cols: BOARD_ROWS, rows: BOARD_COLS } : { cols: BOARD_COLS, rows: BOARD_ROWS };
}

/** Convert a logical tile index (0..999) into visual `(col, row)` for landscape or portrait. */
export function tileToVisualCell(tile: number, portrait: boolean): { col: number; row: number } {
  const lx = tile % BOARD_COLS;
  const ly = Math.floor(tile / BOARD_COLS);
  if (!portrait) return { col: lx, row: ly };
  return { col: ly, row: lx };
}

/** Convert a visual `(col, row)` back into logical tile index (0..999). */
export function visualCellToTile(col: number, row: number, portrait: boolean): number {
  if (!portrait) return row * BOARD_COLS + col;
  return col * BOARD_COLS + row;
}

/** What the board's overlay says while the page has no Starts stream to connect to. */
export interface StartsWaitInput {
  /** The coordinator's `/live` socket is open. */
  connected: boolean;
  /** The page has the coordinator's state (its first snapshot arrived). */
  hasState: boolean;
  /** The coordinator's reason for no live video here (`noVideo`); null with a place, or before the check. */
  noVideo: NoVideo | null;
  /** The admission asks for the human check first. */
  verifyNeeded: boolean;
}

export interface StartsWaitText {
  title: string;
  sub: string;
  /** Moves the live board here from another tab of this browser; null when none has it. */
  button: string | null;
}

export function startsWaitText(i: StartsWaitInput): StartsWaitText {
  if (!i.connected || !i.hasState) {
    return {
      title: "Connecting to fleet coordinator…",
      sub: "The host wakes on demand and publishes a live dual-stack TLS stream once its base snapshot is ready.",
      button: null,
    };
  }
  // Before the check every page is locked out, whatever room there is: the check comes first.
  if (i.verifyNeeded) {
    return { title: "One check first", sub: "The live board starts here once you pass it.", button: null };
  }
  if (i.noVideo !== null) {
    return { title: "No live board in this tab", sub: i.noVideo.text, button: i.noVideo.button };
  }
  // The fleet is awake (asleep and waking draw the wake card) and no host has published Starts.
  // Nothing says one will: a host on an image without the Starts service never does.
  return {
    title: "No host runs the Starts board now.",
    sub: "The board appears here when a fleet host starts serving it.",
    button: null,
  };
}
