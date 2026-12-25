// Pure binary codec for the `?mode=starts` 20 Hz coordinator stream (`FSTR` v1).
// Matches `fleet/starts/src/stream.rs` byte for byte. No host APIs, no randomness, no wall clock.

export const STREAM_MAGIC = 0x52545346; // "FSTR" little-endian
export const STREAM_VERSION = 1;
export const STREAM_HEADER_LEN = 24;
export const VM_RECORD_LEN = 44;
export const LINEAGE_SUMMARY_LEN = 32;

export const BOARD_COLS = 40;
export const BOARD_ROWS = 25;
export const BOARD_TILES = BOARD_COLS * BOARD_ROWS;

export const FRAME_TICK = 0;
export const FRAME_KEYFRAME = 1;
export const FRAME_SECOND_SUMMARY = 2;
export const FRAME_GAP = 3;

export type StartsSubMode = "ping" | "remember" | "show";

export const MODE_TO_BYTE: Readonly<Record<StartsSubMode, number>> = {
  ping: 0,
  remember: 1,
  show: 2,
};

export function byteToStartsMode(b: number): StartsSubMode | null {
  if (b === 0) return "ping";
  if (b === 1) return "remember";
  if (b === 2) return "show";
  return null;
}

export const REC_FLAG_VERIFIED_MAC = 1 << 0;
export const REC_FLAG_REMEMBER_GET_OK = 1 << 1;
export const REC_FLAG_DISK_VERIFIED = 1 << 2;
export const REC_FLAG_BEAT_ARMED = 1 << 3;
export const REC_FLAG_FAILED = 1 << 4;
export const REC_FLAG_STALE_BOARD = 1 << 5;

export const STREAM_FLAG_AUDIO_SYNC = 1 << 1;
export const STREAM_FLAG_RAM_DISK = 1 << 2;
export const STREAM_FLAG_SIMULATED = 1 << 3;
/** Only in the keyframe of a socket that found nobody else connected: the host put the board back to its default. */
export const STREAM_FLAG_RESET = 1 << 4;

export interface VmRecord {
  tile: number;
  r: number;
  g: number;
  b: number;
  glyph: number;
  hostIdx: number;
  flags: number;
  vmSeq: number;
  gen: number;
  /** Start timestamp relative to frame base_us, in microseconds. */
  tStartDu: number;
  /** start -> ready in microseconds. */
  dReadyUs: number;
  /** ready -> ping_sent in microseconds (includes beat-arm hold). */
  dPingUs: number;
  /** ping_sent -> pong_verified in microseconds. */
  dPongUs: number;
  /** pong_verified -> teardown_gone in microseconds. */
  dGoneUs: number;
  macTag: number;
  nonceLo: number;
}

/** `LineageSummary.flags`: a viewer chose the card's colour, and its lineage is keeping it. */
export const LINEAGE_FLAG_VIEWER_COLOR = 4;

export interface LineageSummary {
  tile: number;
  r: number;
  g: number;
  b: number;
  phase: number;
  flags: number;
  gen: number;
  lastPid: number;
  prevPid: number;
  snapshotUs: number;
  chainPrefixHex: string;
}

export interface SecondSummary {
  secUnix: number;
  verifiedCount: number;
  failedCount: number;
  p50StartToPongUs: number;
  p99StartToPongUs: number;
  p50PongRttUs: number;
  beatErrP50Us: number;
  beatErrP99Us: number;
  digestFnv64: bigint;
  activeHosts: number;
  sceneId: number;
}

export type StreamFrame =
  | {
      kind: "tick";
      mode: StartsSubMode;
      flags: number;
      seq: number;
      baseUs: number;
      records: VmRecord[];
    }
  | {
      kind: "keyframe";
      mode: StartsSubMode;
      flags: number;
      seq: number;
      baseUs: number;
      cols: number;
      rows: number;
      sceneId: number;
      board: Uint8Array;
      lineages: LineageSummary[];
    }
  | {
      kind: "summary";
      mode: StartsSubMode;
      flags: number;
      seq: number;
      baseUs: number;
      summary: SecondSummary;
    }
  | {
      kind: "gap";
      mode: StartsSubMode;
      flags: number;
      seq: number;
      baseUs: number;
      fromSeq: number;
      toSeq: number;
      droppedRecords: number;
    };

const FNV_OFFSET = 0xcbf29ce484222325n;
const FNV_PRIME = 0x00000100000001b3n;
const MASK_64 = 0xffffffffffffffffn;

/** Update FNV-1a 64-bit digest with one raw 36-byte encoded `VmRecord` slice. */
export function fnv64UpdateBytes(acc: bigint, bytes: Uint8Array, offset: number, length: number): bigint {
  let h = acc;
  for (let i = 0; i < length; i++) {
    h ^= BigInt(bytes[offset + i]!);
    h = (h * FNV_PRIME) & MASK_64;
  }
  return h;
}

export function fnv64Init(): bigint {
  return FNV_OFFSET;
}

export function writeVmRecord(view: DataView, off: number, r: VmRecord): void {
  view.setUint16(off, r.tile, true);
  view.setUint8(off + 2, r.r);
  view.setUint8(off + 3, r.g);
  view.setUint8(off + 4, r.b);
  view.setUint8(off + 5, r.glyph);
  view.setUint8(off + 6, r.hostIdx);
  view.setUint8(off + 7, r.flags);
  view.setUint32(off + 8, r.vmSeq >>> 0, true);
  view.setUint32(off + 12, r.gen >>> 0, true);
  view.setInt32(off + 16, r.tStartDu | 0, true);
  view.setUint32(off + 20, Math.min(0xffffffff, Math.max(0, Math.round(r.dReadyUs))) >>> 0, true);
  view.setUint32(off + 24, Math.min(0xffffffff, Math.max(0, Math.round(r.dPingUs))) >>> 0, true);
  view.setUint32(off + 28, Math.min(0xffffffff, Math.max(0, Math.round(r.dPongUs))) >>> 0, true);
  view.setUint32(off + 32, Math.min(0xffffffff, Math.max(0, Math.round(r.dGoneUs))) >>> 0, true);
  view.setUint32(off + 36, r.macTag >>> 0, true);
  view.setUint32(off + 40, r.nonceLo >>> 0, true);
}

export function readVmRecord(view: DataView, off: number): VmRecord {
  return {
    tile: view.getUint16(off, true),
    r: view.getUint8(off + 2),
    g: view.getUint8(off + 3),
    b: view.getUint8(off + 4),
    glyph: view.getUint8(off + 5),
    hostIdx: view.getUint8(off + 6),
    flags: view.getUint8(off + 7),
    vmSeq: view.getUint32(off + 8, true),
    gen: view.getUint32(off + 12, true),
    tStartDu: view.getInt32(off + 16, true),
    dReadyUs: view.getUint32(off + 20, true),
    dPingUs: view.getUint32(off + 24, true),
    dPongUs: view.getUint32(off + 28, true),
    dGoneUs: view.getUint32(off + 32, true),
    macTag: view.getUint32(off + 36, true),
    nonceLo: view.getUint32(off + 40, true),
  };
}

function writeHeader(view: DataView, frameType: number, mode: StartsSubMode, flags: number, seq: number, baseUs: number): void {
  view.setUint32(0, STREAM_MAGIC, true);
  view.setUint8(4, STREAM_VERSION);
  view.setUint8(5, frameType);
  view.setUint8(6, MODE_TO_BYTE[mode]);
  view.setUint8(7, flags);
  view.setBigUint64(8, BigInt(Math.max(0, Math.floor(seq))), true);
  view.setBigUint64(16, BigInt(Math.max(0, Math.floor(baseUs))), true);
}

function hexBytes(bytes: Uint8Array, off: number, len: number): string {
  let out = "";
  for (let i = 0; i < len; i++) {
    out += bytes[off + i]!.toString(16).padStart(2, "0");
  }
  return out;
}

function writeHex8(dst: Uint8Array, off: number, hex: string): void {
  const clean = hex.padEnd(16, "0");
  for (let i = 0; i < 8; i++) {
    dst[off + i] = Number.parseInt(clean.slice(i * 2, i * 2 + 2), 16) || 0;
  }
}

export function encodeStreamFrame(frame: StreamFrame): Uint8Array {
  if (frame.kind === "tick") {
    const out = new Uint8Array(STREAM_HEADER_LEN + 2 + frame.records.length * VM_RECORD_LEN);
    const view = new DataView(out.buffer);
    writeHeader(view, FRAME_TICK, frame.mode, frame.flags, frame.seq, frame.baseUs);
    view.setUint16(STREAM_HEADER_LEN, frame.records.length, true);
    for (let i = 0; i < frame.records.length; i++) {
      writeVmRecord(view, STREAM_HEADER_LEN + 2 + i * VM_RECORD_LEN, frame.records[i]!);
    }
    return out;
  }
  if (frame.kind === "summary") {
    const out = new Uint8Array(STREAM_HEADER_LEN + 48);
    const view = new DataView(out.buffer);
    writeHeader(view, FRAME_SECOND_SUMMARY, frame.mode, frame.flags, frame.seq, frame.baseUs);
    const s = frame.summary;
    const o = STREAM_HEADER_LEN;
    view.setBigUint64(o, BigInt(Math.max(0, Math.floor(s.secUnix))), true);
    view.setUint32(o + 8, s.verifiedCount >>> 0, true);
    view.setUint32(o + 12, s.failedCount >>> 0, true);
    view.setUint32(o + 16, s.p50StartToPongUs >>> 0, true);
    view.setUint32(o + 20, s.p99StartToPongUs >>> 0, true);
    view.setUint32(o + 24, s.p50PongRttUs >>> 0, true);
    view.setInt32(o + 28, s.beatErrP50Us | 0, true);
    view.setInt32(o + 32, s.beatErrP99Us | 0, true);
    view.setBigUint64(o + 36, s.digestFnv64 & MASK_64, true);
    view.setUint16(o + 44, s.activeHosts, true);
    view.setUint16(o + 46, s.sceneId, true);
    return out;
  }
  if (frame.kind === "gap") {
    const out = new Uint8Array(STREAM_HEADER_LEN + 20);
    const view = new DataView(out.buffer);
    writeHeader(view, FRAME_GAP, frame.mode, frame.flags, frame.seq, frame.baseUs);
    const o = STREAM_HEADER_LEN;
    view.setBigUint64(o, BigInt(Math.max(0, Math.floor(frame.fromSeq))), true);
    view.setBigUint64(o + 8, BigInt(Math.max(0, Math.floor(frame.toSeq))), true);
    view.setUint32(o + 16, frame.droppedRecords >>> 0, true);
    return out;
  }
  // keyframe
  const boardLen = frame.cols * frame.rows * 4;
  const out = new Uint8Array(STREAM_HEADER_LEN + 8 + boardLen + frame.lineages.length * LINEAGE_SUMMARY_LEN);
  const view = new DataView(out.buffer);
  writeHeader(view, FRAME_KEYFRAME, frame.mode, frame.flags, frame.seq, frame.baseUs);
  const o = STREAM_HEADER_LEN;
  view.setUint16(o, frame.cols, true);
  view.setUint16(o + 2, frame.rows, true);
  view.setUint16(o + 4, frame.lineages.length, true);
  view.setUint16(o + 6, frame.sceneId, true);
  out.set(frame.board.subarray(0, boardLen), o + 8);
  const base = o + 8 + boardLen;
  for (let i = 0; i < frame.lineages.length; i++) {
    const l = frame.lineages[i]!;
    const p = base + i * LINEAGE_SUMMARY_LEN;
    view.setUint16(p, l.tile, true);
    view.setUint8(p + 2, l.r);
    view.setUint8(p + 3, l.g);
    view.setUint8(p + 4, l.b);
    view.setUint8(p + 5, l.phase);
    view.setUint8(p + 6, l.flags);
    view.setUint8(p + 7, 0);
    view.setUint32(p + 8, l.gen >>> 0, true);
    view.setUint32(p + 12, l.lastPid >>> 0, true);
    view.setUint32(p + 16, l.prevPid >>> 0, true);
    view.setUint32(p + 20, l.snapshotUs >>> 0, true);
    writeHex8(out, p + 24, l.chainPrefixHex);
  }
  return out;
}

export function decodeStreamFrame(bytes: Uint8Array): StreamFrame | null {
  if (bytes.byteLength < STREAM_HEADER_LEN) return null;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  if (view.getUint32(0, true) !== STREAM_MAGIC) return null;
  if (view.getUint8(4) !== STREAM_VERSION) return null;
  const frameType = view.getUint8(5);
  const mode = byteToStartsMode(view.getUint8(6));
  if (mode === null) return null;
  const flags = view.getUint8(7);
  const seq = Number(view.getBigUint64(8, true));
  const baseUs = Number(view.getBigUint64(16, true));
  const bodyLen = bytes.byteLength - STREAM_HEADER_LEN;
  const o = STREAM_HEADER_LEN;

  if (frameType === FRAME_TICK) {
    if (bodyLen < 2) return null;
    const count = view.getUint16(o, true);
    if (bodyLen !== 2 + count * VM_RECORD_LEN) return null;
    const records: VmRecord[] = new Array(count);
    for (let i = 0; i < count; i++) {
      records[i] = readVmRecord(view, o + 2 + i * VM_RECORD_LEN);
    }
    return { kind: "tick", mode, flags, seq, baseUs, records };
  }

  if (frameType === FRAME_SECOND_SUMMARY) {
    if (bodyLen !== 48) return null;
    return {
      kind: "summary",
      mode,
      flags,
      seq,
      baseUs,
      summary: {
        secUnix: Number(view.getBigUint64(o, true)),
        verifiedCount: view.getUint32(o + 8, true),
        failedCount: view.getUint32(o + 12, true),
        p50StartToPongUs: view.getUint32(o + 16, true),
        p99StartToPongUs: view.getUint32(o + 20, true),
        p50PongRttUs: view.getUint32(o + 24, true),
        beatErrP50Us: view.getInt32(o + 28, true),
        beatErrP99Us: view.getInt32(o + 32, true),
        digestFnv64: view.getBigUint64(o + 36, true),
        activeHosts: view.getUint16(o + 44, true),
        sceneId: view.getUint16(o + 46, true),
      },
    };
  }

  if (frameType === FRAME_GAP) {
    if (bodyLen !== 20) return null;
    return {
      kind: "gap",
      mode,
      flags,
      seq,
      baseUs,
      fromSeq: Number(view.getBigUint64(o, true)),
      toSeq: Number(view.getBigUint64(o + 8, true)),
      droppedRecords: view.getUint32(o + 16, true),
    };
  }

  if (frameType === FRAME_KEYFRAME) {
    if (bodyLen < 8) return null;
    const cols = view.getUint16(o, true);
    const rows = view.getUint16(o + 2, true);
    const lcount = view.getUint16(o + 4, true);
    const sceneId = view.getUint16(o + 6, true);
    const boardLen = cols * rows * 4;
    if (bodyLen !== 8 + boardLen + lcount * LINEAGE_SUMMARY_LEN) return null;
    const board = bytes.slice(o + 8, o + 8 + boardLen);
    const base = o + 8 + boardLen;
    const lineages: LineageSummary[] = new Array(lcount);
    for (let i = 0; i < lcount; i++) {
      const p = base + i * LINEAGE_SUMMARY_LEN;
      lineages[i] = {
        tile: view.getUint16(p, true),
        r: view.getUint8(p + 2),
        g: view.getUint8(p + 3),
        b: view.getUint8(p + 4),
        phase: view.getUint8(p + 5),
        flags: view.getUint8(p + 6),
        gen: view.getUint32(p + 8, true),
        lastPid: view.getUint32(p + 12, true),
        prevPid: view.getUint32(p + 16, true),
        snapshotUs: view.getUint32(p + 20, true),
        chainPrefixHex: hexBytes(bytes, p + 24, 8),
      };
    }
    return { kind: "keyframe", mode, flags, seq, baseUs, cols, rows, sceneId, board, lineages };
  }

  return null;
}

/** Total microsecond timing breakdown derived from one `VmRecord`. */
export function recordTimingsUs(rec: VmRecord): {
  readyUs: number;
  armWaitUs: number;
  pongRttUs: number;
  startToPongUs: number;
  teardownUs: number;
  totalUs: number;
} {
  const readyUs = rec.dReadyUs;
  const armWaitUs = rec.dPingUs;
  const pongRttUs = rec.dPongUs;
  const startToPongUs = readyUs + armWaitUs + pongRttUs;
  const teardownUs = rec.dGoneUs;
  return {
    readyUs,
    armWaitUs,
    pongRttUs,
    startToPongUs,
    teardownUs,
    totalUs: startToPongUs + teardownUs,
  };
}
