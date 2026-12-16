import { describe, expect, it } from "vitest";
import {
  BOARD_COLS,
  BOARD_ROWS,
  BOARD_TILES,
  decodeStreamFrame,
  encodeStreamFrame,
  fnv64Init,
  fnv64UpdateBytes,
  REC_FLAG_FAILED,
  REC_FLAG_REMEMBER_GET_OK,
  REC_FLAG_VERIFIED_MAC,
  VM_RECORD_LEN,
  writeVmRecord,
  type StreamFrame,
  type VmRecord,
} from "../starts-proto.ts";
import { diffBoardFrames, renderSceneFrame, SHOW_SCENES } from "../starts-scenes.ts";
import {
  advancePlayout,
  buildHudSnapshot,
  createStartsState,
  DEFAULT_PLAYOUT_DELAY_MS,
  ingestStreamFrame,
  tileToVisualCell,
  visualCellToTile,
} from "../starts.ts";

function sampleRec(overrides: Partial<VmRecord> = {}): VmRecord {
  return {
    tile: 421,
    r: 230,
    g: 57,
    b: 70,
    glyph: 88, // 'X'
    hostIdx: 2,
    flags: REC_FLAG_VERIFIED_MAC,
    vmSeq: 987_654,
    gen: 12,
    tStartDu: -35_000,
    dReady10us: 3_600,
    dPing10us: 15,
    dPongUs: 210,
    dGone10us: 3_400,
    macTag: 0xdeadbeef,
    nonceLo: 0xcafebabe,
    ...overrides,
  };
}

describe("starts binary protocol", () => {
  it("round-trips tick, summary, gap, and keyframe frames identically", () => {
    const rec = sampleRec();
    const tick: StreamFrame = {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 101,
      baseUs: 1_700_000_000_000_000,
      records: [rec],
    };
    const encoded = encodeStreamFrame(tick);
    expect(encoded.byteLength).toBe(24 + 2 + VM_RECORD_LEN);
    expect(decodeStreamFrame(encoded)).toEqual(tick);

    const summary: StreamFrame = {
      kind: "summary",
      mode: "show",
      flags: 2,
      seq: 102,
      baseUs: 1_700_000_001_000_000,
      summary: {
        secUnix: 1_700_000_001,
        verifiedCount: 1000,
        failedCount: 0,
        p50StartToPongUs: 37_200,
        p99StartToPongUs: 51_800,
        p50PongRttUs: 240,
        beatErrP50Us: 310,
        beatErrP99Us: 1_450,
        digestFnv64: 0x123456789abcdef0n,
        activeHosts: 1,
        sceneId: 2,
      },
    };
    expect(decodeStreamFrame(encodeStreamFrame(summary))).toEqual(summary);

    const gap: StreamFrame = {
      kind: "gap",
      mode: "ping",
      flags: 0,
      seq: 105,
      baseUs: 1_700_000_002_000_000,
      fromSeq: 102,
      toSeq: 105,
      droppedRecords: 150,
    };
    expect(decodeStreamFrame(encodeStreamFrame(gap))).toEqual(gap);

    const kf: StreamFrame = {
      kind: "keyframe",
      mode: "remember",
      flags: 4,
      seq: 106,
      baseUs: 1_700_000_003_000_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: new Uint8Array(BOARD_TILES * 4).fill(0x22),
      lineages: [
        {
          tile: 12,
          r: 42,
          g: 157,
          b: 143,
          phase: 2,
          flags: 3,
          gen: 7,
          lastPid: 4100,
          prevPid: 3980,
          snapshotUs: 185_000,
          chainPrefixHex: "0102030405060708",
        },
      ],
    };
    expect(decodeStreamFrame(encodeStreamFrame(kf))).toEqual(kf);
  });

  it("holds events until exact playout delay t_pong + D and verifies FNV-64 digest", () => {
    const state = createStartsState();
    const rec = sampleRec({
      tile: 7,
      tStartDu: 0,
      dReady10us: 3500, // 35 ms
      dPing10us: 0,
      dPongUs: 250, // 0.25 ms -> t_pong = base + 35.25 ms
    });
    const baseUs = 10_000_000; // 10,000 ms
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 1,
      baseUs,
      records: [rec],
    });

    // Before t_pong + 300 ms = 10,335.25 ms: nothing is revealed yet.
    expect(advancePlayout(state, 10_335.0)).toBe(0);
    expect(state.totalVerified).toBe(0);
    expect(state.tiles[7]!.hasReceipt).toBe(false);

    // At 10,335.3 ms (>= t_pong + D): strictly revealed.
    expect(advancePlayout(state, 10_335.3)).toBe(1);
    expect(state.totalVerified).toBe(1);
    expect(state.tiles[7]!.hasReceipt).toBe(true);
    expect(state.tiles[7]!.r).toBe(230);
    expect(state.tiles[7]!.lastReceipt?.verifiedMac).toBe(true);
    expect(DEFAULT_PLAYOUT_DELAY_MS).toBe(300);

    // Verify FNV-64 digest match on 1 Hz summary.
    const raw = new Uint8Array(VM_RECORD_LEN);
    writeVmRecord(new DataView(raw.buffer), 0, rec);
    const expectedDigest = fnv64UpdateBytes(fnv64Init(), raw, 0, VM_RECORD_LEN);
    ingestStreamFrame(state, {
      kind: "summary",
      mode: "ping",
      flags: 0,
      seq: 2,
      baseUs: baseUs + 1_000_000,
      summary: {
        secUnix: 10,
        verifiedCount: 1,
        failedCount: 0,
        p50StartToPongUs: 35_250,
        p99StartToPongUs: 35_250,
        p50PongRttUs: 250,
        beatErrP50Us: 0,
        beatErrP99Us: 0,
        digestFnv64: expectedDigest,
        activeHosts: 1,
        sceneId: 0,
      },
    });
    expect(state.digestsMatched).toBe(1);
    expect(state.digestsMismatched).toBe(0);
  });

  it("refuses unverified or failed records and keeps Remember tiles outline-only until GET ok", () => {
    const state = createStartsState();
    const baseUs = 5_000_000;
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "remember",
      flags: 0,
      seq: 1,
      baseUs,
      records: [
        sampleRec({ tile: 10, flags: REC_FLAG_FAILED }),
        sampleRec({ tile: 11, flags: REC_FLAG_VERIFIED_MAC }), // Remember without GET_OK -> outline
        sampleRec({ tile: 12, flags: REC_FLAG_VERIFIED_MAC | REC_FLAG_REMEMBER_GET_OK }),
      ],
    });
    advancePlayout(state, 6_000);
    expect(state.totalFailed).toBe(1);
    expect(state.totalVerified).toBe(2);
    expect(state.tiles[10]!.hasReceipt).toBe(false);
    expect(state.tiles[11]!.outlineOnly).toBe(true);
    expect(state.tiles[12]!.outlineOnly).toBe(false);

    state.selectedTile = 12;
    const hud = buildHudSnapshot(state);
    expect(hud.selectedReceipt?.tile).toBe(12);
    expect(hud.selectedReceipt?.rememberGetOk).toBe(true);
  });

  it("computes sparse scene deltas and invertible landscape/portrait tile mapping", () => {
    for (const scene of SHOW_SCENES) {
      const f0 = renderSceneFrame(scene.id, 0);
      const f1 = renderSceneFrame(scene.id, 1);
      expect(f0.byteLength).toBe(BOARD_TILES * 4);
      if (scene.fps > 0) {
        const deltas = diffBoardFrames(f0, f1);
        expect(deltas.length).toBeGreaterThan(0);
        expect(deltas.length).toBeLessThan(BOARD_TILES);
      }
    }
    for (let tile = 0; tile < BOARD_TILES; tile += 17) {
      const l = tileToVisualCell(tile, false);
      expect(visualCellToTile(l.col, l.row, false)).toBe(tile);
      const p = tileToVisualCell(tile, true);
      expect(visualCellToTile(p.col, p.row, true)).toBe(tile);
    }
  });
});
