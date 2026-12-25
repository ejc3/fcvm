import { readFileSync } from "node:fs";
import { createServer, type Server } from "node:http";
import type { AddressInfo, Socket } from "node:net";
import { describe, expect, it } from "vitest";
import { WebSocket as NodeWebSocket, WebSocketServer } from "ws";
import { StartsAudioEngine } from "../../app/_wall/starts-audio.ts";
import { startsAuditUrl, StartsClient, startsSocketUrl } from "../../app/_wall/starts-client.ts";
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
  REC_FLAG_STALE_BOARD,
  REC_FLAG_VERIFIED_MAC,
  STREAM_FLAG_SIMULATED,
  VM_RECORD_LEN,
  writeVmRecord,
  type StreamFrame,
  type VmRecord,
} from "../starts-proto.ts";
import { diffBoardFrames, FLAP_PALETTE, renderSceneFrame, SHOW_SCENES } from "../starts-scenes.ts";
import {
  advancePlayout,
  buildHudSnapshot,
  contrastRatioRgb,
  createStartsState,
  DEFAULT_PLAYOUT_DELAY_MS,
  fmtVmDuration,
  ingestStreamFrame,
  markStartsReconnect,
  pickContrastInk,
  pinSpecificReceipt,
  pinTileSelection,
  rebaseStartsClock,
  setFollowSelectedTile,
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
    dReadyUs: 36_000,
    dPingUs: 150,
    dPongUs: 210,
    dGoneUs: 34_000,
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
      dReadyUs: 35_000, // 35 ms
      dPingUs: 0,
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

  it("does not count partial pre-connect or connect-second summaries as digest mismatches", () => {
    const state = createStartsState();
    // Client connects mid-second S=100 (at 100.400s).
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "ping",
      flags: 0,
      seq: 1,
      baseUs: 100_400_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: new Uint8Array(BOARD_TILES * 4),
      lineages: [],
    });
    // Late record from S-1=99 arrives, followed by S-1 summary covering more records from before connect.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 2,
      baseUs: 100_420_000,
      records: [sampleRec({ tStartDu: -490_000, dReadyUs: 30_000, dPongUs: 200 })],
    });
    ingestStreamFrame(state, {
      kind: "summary",
      mode: "ping",
      flags: 0,
      seq: 3,
      baseUs: 100_420_000,
      summary: {
        secUnix: 99,
        verifiedCount: 50,
        failedCount: 0,
        p50StartToPongUs: 30_200,
        p99StartToPongUs: 40_000,
        p50PongRttUs: 200,
        beatErrP50Us: 0,
        beatErrP99Us: 0,
        digestFnv64: 0xdeadbeefn,
        activeHosts: 1,
        sceneId: 0,
      },
    });
    // Now partial second S=100 (where client only saw records from .400..999) closes.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 4,
      baseUs: 100_500_000,
      records: [sampleRec({ tStartDu: -40_000, dReadyUs: 30_000, dPongUs: 200 })],
    });
    ingestStreamFrame(state, {
      kind: "summary",
      mode: "ping",
      flags: 0,
      seq: 5,
      baseUs: 101_200_000,
      summary: {
        secUnix: 100,
        verifiedCount: 60,
        failedCount: 0,
        p50StartToPongUs: 30_200,
        p99StartToPongUs: 40_000,
        p50PongRttUs: 200,
        beatErrP50Us: 0,
        beatErrP99Us: 0,
        digestFnv64: 0xcafebaben,
        activeHosts: 1,
        sceneId: 0,
      },
    });
    expect(state.digestsMismatched).toBe(0);

    // A full post-connect second S=101 MUST still detect a real digest mismatch.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 6,
      baseUs: 101_500_000,
      records: [sampleRec({ tStartDu: -40_000, dReadyUs: 30_000, dPongUs: 200 })],
    });
    ingestStreamFrame(state, {
      kind: "summary",
      mode: "ping",
      flags: 0,
      seq: 7,
      baseUs: 102_200_000,
      summary: {
        secUnix: 101,
        verifiedCount: 1,
        failedCount: 0,
        p50StartToPongUs: 30_200,
        p99StartToPongUs: 40_000,
        p50PongRttUs: 200,
        beatErrP50Us: 0,
        beatErrP99Us: 0,
        digestFnv64: 0x12345678n,
        activeHosts: 1,
        sceneId: 0,
      },
    });
    expect(state.digestsMismatched).toBe(1);
  });

  it("preserves measured durations above 655 ms and 65.5 ms without saturation", () => {
    const rec = sampleRec({
      dReadyUs: 1_250_000, // 1.25 s
      dPingUs: 900_000,
      dPongUs: 120_456, // 120.456 ms
      dGoneUs: 2_300_000, // 2.3 s
    });
    const frame: StreamFrame = {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 1,
      baseUs: 20_000_000,
      records: [rec],
    };
    const decoded = decodeStreamFrame(encodeStreamFrame(frame));
    expect(decoded).toEqual(frame);
  });

  it("skips board pixel writes for stale-board-rev completions while counting verified receipts", () => {
    const state = createStartsState();
    const baseUs = 5_000_000;
    // Current scene paints tile 15 green.
    state.tiles[15]!.r = 46;
    state.tiles[15]!.g = 196;
    state.tiles[15]!.b = 134;
    // Superseded scene completion arrives with red + REC_FLAG_STALE_BOARD.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "show",
      flags: 0,
      seq: 1,
      baseUs,
      records: [
        sampleRec({
          tile: 15,
          r: 235,
          g: 75,
          b: 65,
          flags: REC_FLAG_VERIFIED_MAC | REC_FLAG_STALE_BOARD,
        }),
      ],
    });
    advancePlayout(state, 6_000);
    expect(state.totalVerified).toBe(1);
    expect(state.tiles[15]!.r).toBe(46);
    expect(state.tiles[15]!.g).toBe(196);
    expect(state.tiles[15]!.b).toBe(134);
  });

  it("falls back from a refused or stalled direct socket to the same-origin proxy URL", async () => {
    const makeStandIn = async (mode: "ok" | "refuse" | "hang") => {
      const sockets = new Set<Socket>();
      const server: Server = createServer((_req, res) => res.writeHead(404).end());
      server.on("connection", (s) => {
        sockets.add(s);
        s.on("close", () => sockets.delete(s));
      });
      const wss = new WebSocketServer({ noServer: true });
      server.on("upgrade", (req, socket, head) => {
        if (mode === "refuse") {
          socket.end("HTTP/1.1 302 Found\r\nContent-Length: 0\r\n\r\n");
          return;
        }
        if (mode === "hang") return;
        wss.handleUpgrade(req, socket, head, (ws) => {
          ws.send(
            encodeStreamFrame({
              kind: "keyframe",
              mode: "ping",
              flags: 0,
              seq: 1,
              baseUs: 1_000_000,
              cols: BOARD_COLS,
              rows: BOARD_ROWS,
              sceneId: 0,
              board: new Uint8Array(BOARD_TILES * 4),
              lineages: [],
            }),
          );
        });
      });
      await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
      const port = (server.address() as AddressInfo).port;
      return {
        coordUrl: `ws://127.0.0.1:${port}/live`,
        close: async () => {
          for (const s of sockets) s.destroy();
          await new Promise<void>((r) => server.close(() => r()));
        },
      };
    };

    for (const directMode of ["refuse", "hang"] as const) {
      const direct = await makeStandIn(directMode);
      const proxy = await makeStandIn("ok");
      const client = new StartsClient(proxy.coordUrl, direct.coordUrl, 200);
      client.start();
      try {
        const deadline = Date.now() + 3000;
        while (!client.connected && Date.now() < deadline) {
          await new Promise((r) => setTimeout(r, 25));
        }
        expect(client.connected).toBe(true);
        expect(client.auditBaseCoordUrl).toBe(proxy.coordUrl);
      } finally {
        client.stop();
        await direct.close();
        await proxy.close();
      }
    }
  });

  it("reconciles buffered pending events on mode or scene keyframe without overwriting newer pixels", () => {
    const state = createStartsState();
    // Hydrate initial Ping board.
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "ping",
      flags: 0,
      seq: 1,
      baseUs: 5_000_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: new Uint8Array(BOARD_TILES * 4),
      lineages: [],
    });
    // Buffer a Ping receipt for tile 20 (red) scheduled for reveal at 5300 ms.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 2,
      baseUs: 5_000_000,
      records: [sampleRec({ tile: 20, r: 235, g: 75, b: 65, tStartDu: -36_210 })],
    });
    // Before reveal, mode switches to Show (scene 1) with a green board keyframe.
    const nextBoard = new Uint8Array(BOARD_TILES * 4);
    nextBoard[20 * 4] = 46;
    nextBoard[20 * 4 + 1] = 196;
    nextBoard[20 * 4 + 2] = 134;
    nextBoard[20 * 4 + 3] = 32;
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "show",
      flags: 0,
      seq: 3,
      baseUs: 5_050_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 1,
      board: nextBoard,
      lineages: [],
    });
    // Advance playout past the old Ping receipt's reveal time.
    advancePlayout(state, 5_600);
    // Accounting still counts the verified receipt, but the Show tile stays green.
    expect(state.totalVerified).toBe(1);
    expect([state.tiles[20]!.r, state.tiles[20]!.g, state.tiles[20]!.b]).toEqual([46, 196, 134]);

    // Routine Remember keyframe must not jump tile colors ahead of buffered reveal timestamps.
    const remBoard0 = new Uint8Array(BOARD_TILES * 4);
    remBoard0[30 * 4] = 10;
    remBoard0[30 * 4 + 1] = 20;
    remBoard0[30 * 4 + 2] = 30;
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "remember",
      flags: 0,
      seq: 4,
      baseUs: 6_000_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 1,
      board: remBoard0,
      lineages: [],
    });
    // Buffer a Remember completion for tile 30 (gold) due at 6300 ms.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "remember",
      flags: 0,
      seq: 5,
      baseUs: 6_000_000,
      records: [
        sampleRec({
          tile: 30,
          r: 250,
          g: 215,
          b: 68,
          flags: REC_FLAG_VERIFIED_MAC | REC_FLAG_REMEMBER_GET_OK,
          tStartDu: -36_210,
        }),
      ],
    });
    // Routine Remember keyframe (same mode & scene) arrives at 6050 ms carrying the new gold color.
    const remBoard1 = new Uint8Array(BOARD_TILES * 4);
    remBoard1[30 * 4] = 250;
    remBoard1[30 * 4 + 1] = 215;
    remBoard1[30 * 4 + 2] = 68;
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "remember",
      flags: 0,
      seq: 6,
      baseUs: 6_050_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 1,
      board: remBoard1,
      lineages: [
        {
          tile: 30,
          r: 250,
          g: 215,
          b: 68,
          phase: 2,
          flags: 1,
          gen: 2,
          lastPid: 200,
          prevPid: 100,
          snapshotUs: 100_000,
          chainPrefixHex: "0102030405060708",
        },
      ],
    });
    // At 6100 ms (before 6300 ms playout reveal), tile 30 must still hold its prior color (10,20,30).
    advancePlayout(state, 6_100);
    expect([state.tiles[30]!.r, state.tiles[30]!.g, state.tiles[30]!.b]).toEqual([10, 20, 30]);
    // At 6400 ms (after playout reveal), tile 30 flips to gold (250,215,68).
    advancePlayout(state, 6_400);
    expect([state.tiles[30]!.r, state.tiles[30]!.g, state.tiles[30]!.b]).toEqual([250, 215, 68]);
  });

  it("applies Remember lineage visuals only in Remember mode", () => {
    const state = createStartsState();
    const showBoard = new Uint8Array(BOARD_TILES * 4);
    showBoard[40 * 4] = 46;
    showBoard[40 * 4 + 1] = 196;
    showBoard[40 * 4 + 2] = 134;
    showBoard[41 * 4] = 42;
    showBoard[41 * 4 + 1] = 168;
    showBoard[41 * 4 + 2] = 224;
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "show",
      flags: 0,
      seq: 1,
      baseUs: 7_000_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 1,
      board: showBoard,
      lineages: [
        {
          tile: 40,
          r: 235,
          g: 75,
          b: 65,
          phase: 2,
          flags: 1,
          gen: 4,
          lastPid: 400,
          prevPid: 300,
          snapshotUs: 100_000,
          chainPrefixHex: "1122334455667788",
        },
        {
          tile: 41,
          r: 235,
          g: 75,
          b: 65,
          phase: 1,
          flags: 0,
          gen: 4,
          lastPid: 401,
          prevPid: 301,
          snapshotUs: 0,
          chainPrefixHex: "8877665544332211",
        },
      ],
    });
    expect([state.tiles[40]!.r, state.tiles[40]!.g, state.tiles[40]!.b]).toEqual([46, 196, 134]);
    expect(state.tiles[41]!.outlineOnly).toBe(false);
    expect([state.tiles[41]!.r, state.tiles[41]!.g, state.tiles[41]!.b]).toEqual([42, 168, 224]);
  });

  it("prevents late out-of-order receipts from rolling back newer reveals on the same tile", () => {
    const state = createStartsState();
    const baseUs = 10_000_000;
    // Deliver newer PONG (green, vmSeq=20, tPong=10_050_000) BEFORE older PONG (red, vmSeq=10, tPong=10_010_000).
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 1,
      baseUs,
      records: [
        sampleRec({
          tile: 55,
          r: 46,
          g: 196,
          b: 134,
          vmSeq: 20,
          tStartDu: 50_000 - 36_210,
        }),
      ],
    });
    advancePlayout(state, 10_400);
    expect(state.totalVerified).toBe(1);
    expect([state.tiles[55]!.r, state.tiles[55]!.g, state.tiles[55]!.b]).toEqual([46, 196, 134]);
    expect(state.tiles[55]!.lastReceipt?.vmSeq).toBe(20);

    // Now the older receipt (slow teardown) arrives late and becomes eligible.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 2,
      baseUs: baseUs + 100_000,
      records: [
        sampleRec({
          tile: 55,
          r: 235,
          g: 75,
          b: 65,
          vmSeq: 10,
          tStartDu: -90_000 - 36_210, // tPong = 10_010_000 < 10_050_000
        }),
      ],
    });
    advancePlayout(state, 10_500);
    // Accounting counts both verified starts, but tile 55 keeps the newer green reveal & vmSeq=20.
    expect(state.totalVerified).toBe(2);
    expect([state.tiles[55]!.r, state.tiles[55]!.g, state.tiles[55]!.b]).toEqual([46, 196, 134]);
    expect(state.tiles[55]!.lastReceipt?.vmSeq).toBe(20);
  });

  it("re-hydrates the board after reconnect even when mode and scene are unchanged", async () => {
    let connCount = 0;
    const sockets = new Set<Socket>();
    const server: Server = createServer((_req, res) => res.writeHead(404).end());
    server.on("connection", (s) => {
      sockets.add(s);
      s.on("close", () => sockets.delete(s));
    });
    const wss = new WebSocketServer({ noServer: true });
    server.on("upgrade", (req, socket, head) => {
      wss.handleUpgrade(req, socket, head, (ws) => {
        connCount += 1;
        const board = new Uint8Array(BOARD_TILES * 4);
        if (connCount === 1) {
          board[5 * 4] = 10;
          board[5 * 4 + 1] = 20;
          board[5 * 4 + 2] = 30;
          ws.send(
            encodeStreamFrame({
              kind: "keyframe",
              mode: "show",
              flags: 0,
              seq: 1,
              baseUs: 5_000_000,
              cols: BOARD_COLS,
              rows: BOARD_ROWS,
              sceneId: 1,
              board,
              lineages: [],
            }),
          );
          setTimeout(() => ws.close(), 40);
        } else {
          board[5 * 4] = 46;
          board[5 * 4 + 1] = 196;
          board[5 * 4 + 2] = 134;
          ws.send(
            encodeStreamFrame({
              kind: "keyframe",
              mode: "show",
              flags: 0,
              seq: 10,
              baseUs: 8_000_000,
              cols: BOARD_COLS,
              rows: BOARD_ROWS,
              sceneId: 1,
              board,
              lineages: [],
            }),
          );
        }
      });
    });
    await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
    const port = (server.address() as AddressInfo).port;
    const client = new StartsClient(`ws://127.0.0.1:${port}/starts/v1`, null, 200);
    client.start();
    try {
      const deadline = Date.now() + 4000;
      while ((connCount < 2 || client.framesReceived < 2) && Date.now() < deadline) {
        await new Promise((r) => setTimeout(r, 25));
      }
      expect(connCount).toBeGreaterThanOrEqual(2);
      expect(client.framesReceived).toBeGreaterThanOrEqual(2);
      expect([
        client.state.tiles[5]!.r,
        client.state.tiles[5]!.g,
        client.state.tiles[5]!.b,
      ]).toEqual([46, 196, 134]);
    } finally {
      client.stop();
      for (const s of sockets) s.destroy();
      await new Promise<void>((r) => server.close(() => r()));
    }
  });

  it("applies transition keyframe even if a Tick carrying the new mode arrived first", () => {
    const state = createStartsState();
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "ping",
      flags: 0,
      seq: 1,
      baseUs: 5_000_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: new Uint8Array(BOARD_TILES * 4),
      lineages: [],
    });
    // Buffer a Ping receipt for tile 20 (red) due at 5300 ms.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 2,
      baseUs: 5_000_000,
      records: [sampleRec({ tile: 20, r: 235, g: 75, b: 65, tStartDu: -36_210 })],
    });
    // A Tick carrying the new mode ("show") arrives BEFORE the transition keyframe (scene still 0).
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "show",
      flags: 0,
      seq: 3,
      baseUs: 5_040_000,
      records: [],
    });
    // Now the Show transition keyframe arrives with green tile 20 and sceneId 0.
    const nextBoard = new Uint8Array(BOARD_TILES * 4);
    nextBoard[20 * 4] = 46;
    nextBoard[20 * 4 + 1] = 196;
    nextBoard[20 * 4 + 2] = 134;
    nextBoard[20 * 4 + 3] = 32;
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "show",
      flags: 0,
      seq: 4,
      baseUs: 5_050_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: nextBoard,
      lineages: [],
    });
    expect([state.tiles[20]!.r, state.tiles[20]!.g, state.tiles[20]!.b]).toEqual([46, 196, 134]);
    advancePlayout(state, 5_600);
    expect(state.totalVerified).toBe(1);
    expect([state.tiles[20]!.r, state.tiles[20]!.g, state.tiles[20]!.b]).toEqual([46, 196, 134]);
  });

  it("defers Remember phase-2 color reveal until receipt playout even when keyframe arrives before Tick", () => {
    const state = createStartsState();
    const remBoard0 = new Uint8Array(BOARD_TILES * 4);
    remBoard0[30 * 4] = 10;
    remBoard0[30 * 4 + 1] = 20;
    remBoard0[30 * 4 + 2] = 30;
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "remember",
      flags: 0,
      seq: 1,
      baseUs: 6_000_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: remBoard0,
      lineages: [],
    });
    // Routine phase-2 keyframe arrives BEFORE its Tick (pending queue is empty).
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "remember",
      flags: 0,
      seq: 2,
      baseUs: 6_020_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: remBoard0,
      lineages: [
        {
          tile: 30,
          r: 250,
          g: 215,
          b: 68,
          phase: 2,
          flags: 1,
          gen: 2,
          lastPid: 200,
          prevPid: 100,
          snapshotUs: 100_000,
          chainPrefixHex: "0102030405060708",
        },
      ],
    });
    expect([state.tiles[30]!.r, state.tiles[30]!.g, state.tiles[30]!.b]).toEqual([10, 20, 30]);
    expect(state.lineages.get(30)?.gen).toBe(2);

    // Now the Tick arrives and reveals gold only at t_pong + D.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "remember",
      flags: 0,
      seq: 3,
      baseUs: 6_020_000,
      records: [
        sampleRec({
          tile: 30,
          r: 250,
          g: 215,
          b: 68,
          gen: 2,
          flags: REC_FLAG_VERIFIED_MAC | REC_FLAG_REMEMBER_GET_OK,
          tStartDu: -36_210,
        }),
      ],
    });
    advancePlayout(state, 6_100);
    expect([state.tiles[30]!.r, state.tiles[30]!.g, state.tiles[30]!.b]).toEqual([10, 20, 30]);
    advancePlayout(state, 6_400);
    expect([state.tiles[30]!.r, state.tiles[30]!.g, state.tiles[30]!.b]).toEqual([250, 215, 68]);
  });

  it("preserves phase-1 outline for a newer Remember restore while counting an older pending receipt", () => {
    const state = createStartsState();
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "remember",
      flags: 0,
      seq: 1,
      baseUs: 6_000_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: new Uint8Array(BOARD_TILES * 4),
      lineages: [],
    });
    // Gen 1 completed and its receipt is buffered in `pending` until 6300 ms.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "remember",
      flags: 0,
      seq: 2,
      baseUs: 6_000_000,
      records: [
        sampleRec({
          tile: 30,
          r: 235,
          g: 75,
          b: 65,
          gen: 1,
          vmSeq: 10,
          flags: REC_FLAG_VERIFIED_MAC | REC_FLAG_REMEMBER_GET_OK,
          tStartDu: -36_210,
        }),
      ],
    });
    // Before 6300 ms, gen 2 starts restoring from committed gen=1 (phase 1 outline).
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "remember",
      flags: 0,
      seq: 3,
      baseUs: 6_050_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: new Uint8Array(BOARD_TILES * 4),
      lineages: [
        {
          tile: 30,
          r: 235,
          g: 75,
          b: 65,
          phase: 1,
          flags: 0,
          gen: 1,
          lastPid: 100,
          prevPid: 0,
          snapshotUs: 0,
          chainPrefixHex: "0102030405060708",
        },
      ],
    });
    // Phase-1 outline must be active immediately even though gen 1 receipt is pending.
    expect(state.tiles[30]!.outlineOnly).toBe(true);

    // Gen 1 receipt becomes due at 6300 ms: it must be counted, yet NOT clear gen 2's outline.
    advancePlayout(state, 6_350);
    expect(state.totalVerified).toBe(1);
    expect(state.tiles[30]!.outlineOnly).toBe(true);

    // Gen 2 completes and becomes due: outline clears and gen 2 color renders.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "remember",
      flags: 0,
      seq: 4,
      baseUs: 6_200_000,
      records: [
        sampleRec({
          tile: 30,
          r: 46,
          g: 196,
          b: 134,
          gen: 2,
          vmSeq: 20,
          flags: REC_FLAG_VERIFIED_MAC | REC_FLAG_REMEMBER_GET_OK,
          tStartDu: -36_210,
        }),
      ],
    });
    advancePlayout(state, 6_600);
    expect(state.totalVerified).toBe(2);
    expect(state.tiles[30]!.outlineOnly).toBe(false);
    expect([state.tiles[30]!.r, state.tiles[30]!.g, state.tiles[30]!.b]).toEqual([46, 196, 134]);
  });

  it("preserves verified and failed receipt totals when pending playout queue overflows", () => {
    const state = createStartsState();
    const records: VmRecord[] = [];
    for (let i = 0; i < 6005; i++) {
      records.push(
        sampleRec({
          tile: i % BOARD_TILES,
          vmSeq: i + 1,
          flags: REC_FLAG_VERIFIED_MAC,
          tStartDu: -36_210,
        }),
      );
    }
    for (let i = 0; i < 3; i++) {
      records.push(
        sampleRec({
          tile: i,
          vmSeq: 7000 + i,
          flags: REC_FLAG_FAILED,
          tStartDu: -36_210,
        }),
      );
    }
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 1,
      baseUs: 10_000_000,
      records,
    });
    expect(state.pending.length).toBeLessThanOrEqual(6000);
    advancePlayout(state, 11_000);
    expect(state.totalVerified).toBe(6005);
    expect(state.totalFailed).toBe(3);
  });

  it("reschedules playing music source when btOffsetMs changes", () => {
    const starts: Array<{ when: number; offset: number; stopped: boolean }> = [];
    const fakeCtx = {
      state: "running",
      currentTime: 0,
      destination: {},
      createGain: () => ({ gain: { value: 0 }, connect: () => {}, disconnect: () => {} }),
      createBufferSource: () => {
        const rec = { when: -1, offset: -1, stopped: false };
        starts.push(rec);
        return {
          buffer: null,
          loop: false,
          connect: () => {},
          disconnect: () => {},
          start: (when = 0, offset = 0) => {
            rec.when = when;
            rec.offset = offset;
          },
          stop: () => {
            rec.stopped = true;
          },
        };
      },
    };
    const engine = new StartsAudioEngine();
    const internal = engine as unknown as {
      ctx: unknown;
      masterGain: unknown;
      songs: Map<string, unknown>;
      music: { url: string; loopSec: number };
    };
    engine.enabled = true;
    internal.ctx = fakeCtx;
    internal.masterGain = { connect: () => {}, disconnect: () => {} };
    internal.music = { url: "/audio/test.mp3", loopSec: 10 };
    internal.songs.set("/audio/test.mp3", { duration: 10 });

    engine.btOffsetMs = 0;
    engine.startMusic();
    expect(starts.length).toBe(1);

    // Same btOffsetMs must not restart playback needlessly.
    engine.startMusic();
    expect(starts.length).toBe(1);

    // Adjusting btOffsetMs while playing must stop the old source and reschedule with the new offset.
    engine.btOffsetMs = 250;
    engine.startMusic();
    expect(starts.length).toBe(2);
    expect(starts[0]!.stopped).toBe(true);
    const deltaSec = (starts[1]!.offset - starts[0]!.offset + 10) % 10;
    expect(deltaSec).toBeGreaterThanOrEqual(0.2);
    expect(deltaSec).toBeLessThan(0.5);
  });

  it("anchors music playback offset to the synchronized coordinator clock minus playout delay", () => {
    const starts: Array<{ offset: number }> = [];
    const fakeCtx = {
      state: "running",
      currentTime: 0,
      destination: {},
      createGain: () => ({ gain: { value: 0 }, connect: () => {}, disconnect: () => {} }),
      createBufferSource: () => {
        const rec = { offset: -1 };
        starts.push(rec);
        return {
          buffer: null,
          loop: false,
          connect: () => {},
          disconnect: () => {},
          start: (_when = 0, offset = 0) => {
            rec.offset = offset;
          },
          stop: () => {},
        };
      },
    };
    const coordNowMs = 1_700_000_002_500;
    const playoutDelayMs = 300;
    // Two viewers with the same synchronized coordinator clock must compute the exact same phase.
    const engine = new StartsAudioEngine(() => coordNowMs - playoutDelayMs);
    const internal = engine as unknown as {
      ctx: unknown;
      masterGain: unknown;
      songs: Map<string, unknown>;
      music: { url: string; loopSec: number };
    };
    engine.enabled = true;
    engine.btOffsetMs = 150;
    internal.ctx = fakeCtx;
    internal.masterGain = { connect: () => {}, disconnect: () => {} };
    internal.music = { url: "/audio/test.mp3", loopSec: 10 };
    internal.songs.set("/audio/test.mp3", { duration: 10 });

    engine.startMusic();
    expect(starts.length).toBe(1);
    // (1_700_000_002_500 - 300 + 150) / 1000 % 10 === 2.35 s
    expect(starts[0]!.offset).toBeCloseTo(2.35, 3);
  });

  it("rechecks latest music request after deferred audio asset download completes", async () => {
    let startsCount = 0;
    const fakeCtx = {
      state: "running",
      currentTime: 0,
      destination: {},
      resume: async () => {},
      suspend: async () => {},
      decodeAudioData: async () => ({ duration: 10 }),
      createGain: () => ({ gain: { value: 0 }, connect: () => {}, disconnect: () => {} }),
      createBufferSource: () => ({
        buffer: null,
        loop: false,
        connect: () => {},
        disconnect: () => {},
        start: () => {
          startsCount += 1;
        },
        stop: () => {},
      }),
    };
    const resolvers: Array<() => void> = [];
    const origFetch = globalThis.fetch;
    globalThis.fetch = (() =>
      new Promise((resolve) => {
        resolvers.push(() =>
          resolve({
            ok: true,
            arrayBuffer: async () => new ArrayBuffer(8),
          } as Response),
        );
      })) as typeof fetch;

    try {
      const engine = new StartsAudioEngine();
      const internal = engine as unknown as { ctx: unknown; masterGain: unknown };
      internal.ctx = fakeCtx;
      internal.masterGain = { connect: () => {}, disconnect: () => {} };

      const first = engine.setEnabled(true, { url: "/audio/test.mp3", loopSec: 10 });
      // User disables Music Sync while the initial asset download is still pending.
      const second = engine.setEnabled(true, null);
      while (resolvers.length > 0) resolvers.shift()!();
      await Promise.all([first, second]);

      expect(engine.musicPlaying).toBe(false);
      expect(startsCount).toBe(0);
    } finally {
      globalThis.fetch = origFetch;
    }
  });

  it("derives Starts socket and audit URLs from pathname, ignoring query parameters", () => {
    expect(startsSocketUrl("wss://example.test/live?next=/starts/v1")).toBe("wss://example.test/starts/v1");
    expect(startsAuditUrl("wss://example.test/live?next=/starts/v1")).toBe("https://example.test/starts/audit");
    expect(startsSocketUrl("wss://example.test/starts/v1?foo=bar")).toBe("wss://example.test/starts/v1");
    expect(startsAuditUrl("wss://example.test/starts/v1?foo=bar")).toBe("https://example.test/starts/audit");
  });

  it("rebases sequence tracking when a replacement coordinator restarts from seq 1", () => {
    const state = createStartsState();
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 10_000,
      baseUs: 10_000_000,
      records: [],
    });
    expect(state.lastSeq).toBe(10_000);

    // Reconnect to a restarted coordinator whose broadcasts begin at seq 1.
    markStartsReconnect(state);
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "ping",
      flags: 0,
      seq: 0,
      baseUs: 11_000_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: new Uint8Array(BOARD_TILES * 4),
      lineages: [],
    });
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 1,
      baseUs: 11_050_000,
      records: [],
    });
    expect(state.lastSeq).toBe(1);
    const gapsBefore = state.gapCount;
    // Now an implicit gap (1 -> 3) on the new coordinator MUST be detected.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 3,
      baseUs: 11_100_000,
      records: [],
    });
    expect(state.gapCount).toBe(gapsBefore + 1);
  });

  it("preserves tile receipt watermark across same-mode reconnect so older receipts cannot roll back color", () => {
    const state = createStartsState();
    const baseUs = 10_000_000;
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "show",
      flags: 0,
      seq: 1,
      baseUs,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 4,
      board: new Uint8Array(BOARD_TILES * 4),
      lineages: [],
    });
    // Newer green receipt (tPong = 10_050_000, vmSeq = 20) plays out.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "show",
      flags: 0,
      seq: 2,
      baseUs,
      records: [sampleRec({ tile: 5, r: 46, g: 196, b: 134, vmSeq: 20, tStartDu: 50_000 - 36_210 })],
    });
    advancePlayout(state, 10_400);
    expect([state.tiles[5]!.r, state.tiles[5]!.g, state.tiles[5]!.b]).toEqual([46, 196, 134]);

    // Same-mode/same-scene reconnect keyframe restores green.
    markStartsReconnect(state);
    const greenBoard = new Uint8Array(BOARD_TILES * 4);
    greenBoard[5 * 4] = 46;
    greenBoard[5 * 4 + 1] = 196;
    greenBoard[5 * 4 + 2] = 134;
    greenBoard[5 * 4 + 3] = 32;
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "show",
      flags: 0,
      seq: 0,
      baseUs: baseUs + 60_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 4,
      board: greenBoard,
      lineages: [],
    });
    // Older red receipt (tPong = 10_010_000, vmSeq = 10) arrives without STALE_BOARD.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "show",
      flags: 0,
      seq: 3,
      baseUs: baseUs + 100_000,
      records: [sampleRec({ tile: 5, r: 235, g: 75, b: 65, vmSeq: 10, tStartDu: -90_000 - 36_210 })],
    });
    advancePlayout(state, 10_500);
    expect(state.totalVerified).toBe(2);
    expect([state.tiles[5]!.r, state.tiles[5]!.g, state.tiles[5]!.b]).toEqual([46, 196, 134]);
  });

  it("marks late Ping Tick receipts stale when appliedBoardMode is already Show", () => {
    const state = createStartsState();
    const showBoard = new Uint8Array(BOARD_TILES * 4);
    showBoard[8 * 4] = 46;
    showBoard[8 * 4 + 1] = 196;
    showBoard[8 * 4 + 2] = 134;
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "show",
      flags: 0,
      seq: 0,
      baseUs: 5_000_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 1,
      board: showBoard,
      lineages: [],
    });
    // Late Ping Tick arrives after the Show hello without REC_FLAG_STALE_BOARD.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 1,
      baseUs: 5_010_000,
      records: [sampleRec({ tile: 8, r: 235, g: 75, b: 65, tStartDu: -36_210 })],
    });
    advancePlayout(state, 5_600);
    expect(state.totalVerified).toBe(1);
    expect([state.tiles[8]!.r, state.tiles[8]!.g, state.tiles[8]!.b]).toEqual([46, 196, 134]);
  });

  it("re-hydrates Remember outlines from the resync keyframe sent after a Gap", () => {
    const state = createStartsState();
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "remember",
      flags: 0,
      seq: 1,
      baseUs: 6_000_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: new Uint8Array(BOARD_TILES * 4),
      lineages: [
        {
          tile: 30,
          r: 10,
          g: 20,
          b: 30,
          phase: 1,
          flags: 0,
          gen: 1,
          lastPid: 100,
          prevPid: 0,
          snapshotUs: 0,
          chainPrefixHex: "0102030405060708",
        },
      ],
    });
    expect(state.tiles[30]!.outlineOnly).toBe(true);

    // Client misses the Tick for gen 2 and receives a Gap followed by an authoritative resync keyframe.
    ingestStreamFrame(state, {
      kind: "gap",
      mode: "remember",
      flags: 0,
      seq: 0,
      baseUs: 6_500_000,
      fromSeq: 1,
      toSeq: 10,
      droppedRecords: 50,
    });
    const resyncBoard = new Uint8Array(BOARD_TILES * 4);
    resyncBoard[30 * 4] = 250;
    resyncBoard[30 * 4 + 1] = 215;
    resyncBoard[30 * 4 + 2] = 68;
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "remember",
      flags: 0,
      seq: 0,
      baseUs: 6_500_000,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 0,
      board: resyncBoard,
      lineages: [
        {
          tile: 30,
          r: 250,
          g: 215,
          b: 68,
          phase: 2,
          flags: 1,
          gen: 2,
          lastPid: 200,
          prevPid: 100,
          snapshotUs: 100_000,
          chainPrefixHex: "1122334455667788",
        },
      ],
    });
    expect(state.tiles[30]!.outlineOnly).toBe(false);
    expect([state.tiles[30]!.r, state.tiles[30]!.g, state.tiles[30]!.b]).toEqual([250, 215, 68]);
  });

  it("tracks STREAM_FLAG_SIMULATED provenance and pins inspected receipts immutably until follow is enabled", () => {
    const state = createStartsState();
    const baseUs = 20_000_000;
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: STREAM_FLAG_SIMULATED,
      seq: 1,
      baseUs,
      records: [sampleRec({ tile: 42, vmSeq: 1001, tStartDu: -36_210 })],
    });
    advancePlayout(state, 20_400);
    expect(buildHudSnapshot(state).simulated).toBe(true);

    // Pin tile 42 at vmSeq 1001.
    pinTileSelection(state, 42);
    expect(buildHudSnapshot(state).selectedReceipt?.vmSeq).toBe(1001);

    // A newer VM flips the same tile 42 (vmSeq 1002); pinned receipt must stay immutable at 1001.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: STREAM_FLAG_SIMULATED,
      seq: 2,
      baseUs: baseUs + 100_000,
      records: [sampleRec({ tile: 42, vmSeq: 1002, tStartDu: -36_210 })],
    });
    advancePlayout(state, 20_600);
    expect(state.tiles[42]!.lastReceipt?.vmSeq).toBe(1002);
    expect(buildHudSnapshot(state).selectedReceipt?.vmSeq).toBe(1001);

    // Opting into Follow switches the inspector to live updates on tile 42.
    setFollowSelectedTile(state, true);
    expect(buildHudSnapshot(state).selectedReceipt?.vmSeq).toBe(1002);

    // Pinning a specific historical receipt restores exact pinned inspection.
    const oldRec = { ...state.tiles[42]!.lastReceipt!, vmSeq: 777 };
    pinSpecificReceipt(state, oldRec);
    expect(buildHudSnapshot(state).selectedReceipt?.vmSeq).toBe(777);
    expect(buildHudSnapshot(state).followSelectedTile).toBe(false);
  });

  it("picks WCAG AA (>= 4.5:1) glyph ink for every Solari palette color and keeps scenes free of fabricated rates", () => {
    for (const c of FLAP_PALETTE) {
      const ink = pickContrastInk(c.r, c.g, c.b);
      const inkRgb: readonly [number, number, number] = ink === "#0d0f14" ? [13, 15, 20] : [242, 245, 240];
      const ratio = contrastRatioRgb([c.r, c.g, c.b], inkRgb);
      expect(ratio, `${c.name} (${c.hex}) with ${ink}`).toBeGreaterThanOrEqual(4.5);
    }

    const extractText = (buf: Uint8Array) => {
      let s = "";
      for (let i = 0; i < BOARD_TILES; i++) {
        s += String.fromCharCode(buf[i * 4 + 3]!);
      }
      return s;
    };
    const depText = extractText(renderSceneFrame(0, 0));
    expect(depText).not.toContain("VM/SEC");
    expect(depText).not.toContain("1000 VM/S");
    expect(depText).not.toContain("37MS P50");
    expect(depText).toContain("MILANO CENTRALE");
    expect(depText).toContain("LONDON ST PANCRAS");

    const xmasText = extractText(renderSceneFrame(1, 0));
    expect(xmasText).not.toContain("1000 VM/S");

    // Paint scene starts as a clean dark board with no text stamped inside the canvas.
    const paintText = extractText(renderSceneFrame(4, 0)).trim();
    expect(paintText).toBe("");
  });

  it("preserves tile state when pending playout eviction compacts buffered receipts", () => {
    const state = createStartsState();
    const baseUs = 30_000_000;
    // Hydrate clean Show/Paint board.
    ingestStreamFrame(state, {
      kind: "keyframe",
      mode: "show",
      flags: 0,
      seq: 1,
      baseUs,
      cols: BOARD_COLS,
      rows: BOARD_ROWS,
      sceneId: 4,
      board: renderSceneFrame(4, 0),
      lineages: [],
    });
    // Buffer one Paint update for tile 7 (red), then 6,005 updates for tile 8 (green) while paused/hidden.
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "show",
      flags: 0,
      seq: 2,
      baseUs,
      records: [sampleRec({ tile: 7, r: 235, g: 75, b: 65, vmSeq: 1, tStartDu: -36_210 })],
    });
    for (let batch = 0; batch < 121; batch++) {
      const recs: VmRecord[] = [];
      for (let j = 0; j < 50; j++) {
        const vmSeq = 2 + batch * 50 + j;
        recs.push(
          sampleRec({
            tile: 8,
            r: 46,
            g: 196,
            b: 134,
            vmSeq,
            tStartDu: -36_210 + j * 10,
          }),
        );
      }
      ingestStreamFrame(state, {
        kind: "tick",
        mode: "show",
        flags: 0,
        seq: 3 + batch,
        baseUs: baseUs + (batch + 1) * 50_000,
        records: recs,
      });
    }
    // Resume playout well past all buffered receipts.
    advancePlayout(state, 50_000);
    expect(state.totalVerified).toBe(1 + 121 * 50);
    // Evicted tile 7 update must still have painted tile 7 red.
    expect([state.tiles[7]!.r, state.tiles[7]!.g, state.tiles[7]!.b]).toEqual([235, 75, 65]);
    expect(state.tiles[7]!.lastReceipt?.vmSeq).toBe(1);
    expect([state.tiles[8]!.r, state.tiles[8]!.g, state.tiles[8]!.b]).toEqual([46, 196, 134]);
  });

  it("sends the direct admission token as the very first message when configured", async () => {
    const received: string[] = [];
    const server: Server = createServer((_req, res) => res.writeHead(404).end());
    const wss = new WebSocketServer({ noServer: true });
    server.on("upgrade", (req, socket, head) => {
      wss.handleUpgrade(req, socket, head, (ws) => {
        ws.on("message", (data) => {
          received.push(typeof data === "string" ? data : Buffer.from(data as Buffer).toString("utf8"));
        });
      });
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    const addr = server.address() as AddressInfo;
    const prevWs = globalThis.WebSocket;
    globalThis.WebSocket = NodeWebSocket as unknown as typeof WebSocket;
    try {
      const client = new (StartsClient as unknown as new (
        c: string | null,
        d: string | null,
        o?: number,
        admit?: string | null,
      ) => StartsClient)(`ws://127.0.0.1:${addr.port}/starts/v1`, null, 1000, "direct-tok-xyz");
      client.start();
      const deadline = Date.now() + 2000;
      while (received.length === 0 && Date.now() < deadline) {
        await new Promise((r) => setTimeout(r, 10));
      }
      client.stop();
      expect(received.length).toBeGreaterThanOrEqual(1);
      expect(JSON.parse(received[0]!)).toEqual({ admit: "direct-tok-xyz" });
    } finally {
      globalThis.WebSocket = prevWs;
      wss.close();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  it("reapplies audio settings on client replacement and keeps WakeCard visible while asleep with an endpoint", () => {
    const src = readFileSync(new URL("../../app/_wall/Starts.tsx", import.meta.url), "utf8");
    // Audio settings effect must depend on `client` so a newly instantiated StartsAudioEngine
    // receives the viewer's enabled sound/mode/scene settings.
    expect(src).toMatch(/audio\.btOffsetMs = btOffsetMs;[\s\S]*?\[client,\s*soundOn/);
    // WakeCard must also be rendered when fleetSleep is active alongside a published endpoint.
    expect(src).toContain("starts-sleep-bar");
  });

  it("updates admission tokens in place via setAdmitToken without rebuilding the live client", async () => {
    const received: string[] = [];
    const sockets: NodeWebSocket[] = [];
    const server: Server = createServer((_req, res) => res.writeHead(404).end());
    const wss = new WebSocketServer({ noServer: true });
    server.on("upgrade", (req, socket, head) => {
      wss.handleUpgrade(req, socket, head, (ws) => {
        sockets.push(ws);
        ws.on("message", (data) => {
          received.push(typeof data === "string" ? data : Buffer.from(data as Buffer).toString("utf8"));
        });
      });
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    const addr = server.address() as AddressInfo;
    const prevWs = globalThis.WebSocket;
    globalThis.WebSocket = NodeWebSocket as unknown as typeof WebSocket;
    const client = new StartsClient(`ws://127.0.0.1:${addr.port}/starts/v1`, null, 1000, "tok-v1");
    try {
      client.start();
      const waitFor = async (pred: () => boolean) => {
        const deadline = Date.now() + 2500;
        while (!pred() && Date.now() < deadline) {
          await new Promise((r) => setTimeout(r, 15));
        }
      };
      await waitFor(() => received.length >= 1);
      expect(JSON.parse(received[0]!)).toEqual({ admit: "tok-v1" });
      client.state.totalVerified = 42;
      // Rotate admission token while connected: socket stays open and counters stay intact.
      client.setAdmitToken("tok-v2");
      expect(client.connected).toBe(true);
      expect(client.state.totalVerified).toBe(42);
      // Force a reconnect; the next handshake must present the rotated token.
      const prevCount = received.length;
      sockets[0]!.close();
      await waitFor(() => received.length > prevCount && received.slice(prevCount).some((m) => m.includes("tok-v2")));
      const afterReconnect = received.slice(prevCount).map((m) => JSON.parse(m) as Record<string, unknown>);
      expect(afterReconnect[0]).toEqual({ admit: "tok-v2" });
    } finally {
      client.stop();
      for (const s of sockets) s.terminate();
      globalThis.WebSocket = prevWs;
      wss.close();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }

    const src = readFileSync(new URL("../../app/_wall/Starts.tsx", import.meta.url), "utf8");
    const memoMatch = src.match(/new StartsClient\([\s\S]*?\),\s*\[([^\]]*)\]/);
    expect(memoMatch).not.toBeNull();
    expect(memoMatch![1]).not.toContain("directToken");
    expect(src).toContain("client.setAdmitToken(");
  });

  it("offers reload when seat_free opens after a locked admission instead of claiming automatic retry", () => {
    const src = readFileSync(new URL("../../app/_wall/Starts.tsx", import.meta.url), "utf8");
    expect(src).not.toContain("Retrying automatically as soon as a direct stream seat opens.");
    expect(src).toContain("seat_free");
    expect(src).toContain("starts-seat-reload");
    expect(src).toContain("window.location.reload()");
  });
});

describe("the stream moves to another host", () => {
  const blankBoard = () => {
    const b = new Uint8Array(BOARD_TILES * 4);
    for (let i = 0; i < BOARD_TILES; i++) b.set([22, 24, 28, 32], i * 4);
    return b;
  };
  const keyframe = (over: Partial<Extract<StreamFrame, { kind: "keyframe" }>>): StreamFrame => ({
    kind: "keyframe",
    mode: "ping",
    flags: 0,
    seq: 1,
    baseUs: 5_000_000,
    cols: BOARD_COLS,
    rows: BOARD_ROWS,
    sceneId: 0,
    board: blankBoard(),
    lineages: [],
    ...over,
  });
  const paintedState = () => {
    const state = createStartsState();
    ingestStreamFrame(state, keyframe({}));
    ingestStreamFrame(state, { kind: "tick", mode: "ping", flags: 0, seq: 2, baseUs: 5_000_000, records: [sampleRec({ tile: 20, r: 235, g: 75, b: 65, tStartDu: -36_210 })] });
    advancePlayout(state, 6_000);
    return state;
  };

  it("leaves a tile its face when the new host's first Ping keyframe has not drawn it yet", () => {
    const state = paintedState();
    expect(state.totalVerified).toBe(1);
    markStartsReconnect(state);
    rebaseStartsClock(state);
    ingestStreamFrame(state, keyframe({ seq: 40, baseUs: 90_000_000 }));
    expect([state.tiles[20]!.r, state.tiles[20]!.g, state.tiles[20]!.b]).toEqual([235, 75, 65]);
    expect(state.tiles[21]!.r).toBe(22);
    // Only that one keyframe: a later one is the host's board again.
    const lit = keyframe({ seq: 41, baseUs: 91_000_000 });
    ingestStreamFrame(state, lit);
    expect(state.totalVerified).toBe(1);
  });

  it("takes the new host's faces where it has drawn them, and every face in Show", () => {
    const state = paintedState();
    markStartsReconnect(state);
    rebaseStartsClock(state);
    const board = blankBoard();
    board.set([10, 20, 30, 65], 20 * 4);
    ingestStreamFrame(state, keyframe({ seq: 40, baseUs: 90_000_000, board }));
    expect([state.tiles[20]!.r, state.tiles[20]!.glyph]).toEqual([10, 65]);

    const show = paintedState();
    markStartsReconnect(show);
    rebaseStartsClock(show);
    ingestStreamFrame(show, keyframe({ mode: "show", sceneId: 1, seq: 40, baseUs: 90_000_000 }));
    expect(show.tiles[20]!.r).toBe(22);
  });

  it("settles queued receipts and forgets the old host's clock, sequence and open seconds", () => {
    const state = createStartsState();
    ingestStreamFrame(state, keyframe({ seq: 100 }));
    ingestStreamFrame(state, { kind: "tick", mode: "ping", flags: 0, seq: 101, baseUs: 5_000_000, records: [sampleRec({ tile: 20, tStartDu: -36_210 })] });
    expect(state.pending.length).toBe(1);
    expect(state.accumBySec.size).toBe(1);
    markStartsReconnect(state);
    rebaseStartsClock(state);
    // The queued receipt is counted and drawn, not dropped.
    expect(state.pending.length).toBe(0);
    expect(state.totalVerified).toBe(1);
    expect(state.tiles[20]!.hasReceipt).toBe(true);
    expect(state.accumBySec.size).toBe(0);
    expect(state.latestCoordMs).toBe(0);
    // A host whose sequence starts elsewhere is no gap, and its earlier clock reveals on its tile.
    ingestStreamFrame(state, keyframe({ seq: 7, baseUs: 1_000_000 }));
    ingestStreamFrame(state, { kind: "tick", mode: "ping", flags: 0, seq: 8, baseUs: 1_000_000, records: [sampleRec({ tile: 20, r: 1, g: 2, b: 3, vmSeq: 1, tStartDu: -36_210 })] });
    advancePlayout(state, 1_600);
    expect(state.gapCount).toBe(0);
    expect(state.totalVerified).toBe(2);
    expect([state.tiles[20]!.r, state.tiles[20]!.g, state.tiles[20]!.b]).toEqual([1, 2, 3]);
  });

  it("keeps the mode the page asked a new host for until it answers in it", () => {
    const state = createStartsState();
    ingestStreamFrame(state, keyframe({ mode: "show", sceneId: 1, flags: 0 }));
    expect(state.mode).toBe("show");
    markStartsReconnect(state);
    rebaseStartsClock(state);
    state.holdIdentity = { mode: "show", sceneId: 1 };
    // The new host's board is Ping, scene 0: neither the mode nor the board changes.
    ingestStreamFrame(state, keyframe({ seq: 9, baseUs: 9_000_000 }));
    expect(state.mode).toBe("show");
    expect(state.sceneId).toBe(1);
    expect(state.appliedBoardMode).toBe("show");
    expect(state.needsHydration).toBe(true);
    // Its keyframe in Show, scene 1 ends the hold and hydrates.
    const board = blankBoard();
    board.set([1, 2, 3, 66], 5 * 4);
    ingestStreamFrame(state, keyframe({ mode: "show", sceneId: 1, seq: 10, baseUs: 9_100_000, board }));
    expect(state.holdIdentity).toBeNull();
    expect(state.needsHydration).toBe(false);
    expect(state.tiles[5]!.glyph).toBe(66);
  });

  it("keeps the page's scene and board while a new host in the same mode and another scene has not answered", () => {
    const state = createStartsState();
    ingestStreamFrame(state, keyframe({ mode: "show", sceneId: 1, flags: 0 }));
    markStartsReconnect(state);
    rebaseStartsClock(state);
    state.holdIdentity = { mode: "show", sceneId: 1 };
    const before = `${state.tiles[7]!.r},${state.tiles[7]!.g},${state.tiles[7]!.b},${state.tiles[7]!.glyph}`;
    ingestStreamFrame(state, keyframe({ mode: "show", sceneId: 0, seq: 9, baseUs: 9_000_000 }));
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "show",
      flags: 0,
      seq: 10,
      baseUs: 9_000_000,
      records: [sampleRec({ tile: 7, tStartDu: 0, dReadyUs: 35_000, dPingUs: 0, dPongUs: 250 })],
    });
    ingestStreamFrame(state, {
      kind: "summary",
      mode: "show",
      flags: 0,
      seq: 11,
      baseUs: 10_000_000,
      summary: {
        secUnix: 9,
        verifiedCount: 1,
        failedCount: 0,
        p50StartToPongUs: 0,
        p99StartToPongUs: 0,
        p50PongRttUs: 0,
        beatErrP50Us: 0,
        beatErrP99Us: 0,
        digestFnv64: 0n,
        activeHosts: 1,
        sceneId: 0,
      },
    });
    advancePlayout(state, 9_500);
    // The receipt counts; nothing of the new host's scene reaches the board or the scene.
    expect(state.totalVerified).toBe(1);
    expect(state.sceneId).toBe(1);
    expect(`${state.tiles[7]!.r},${state.tiles[7]!.g},${state.tiles[7]!.b},${state.tiles[7]!.glyph}`).toBe(before);
  });

  it("lets go of a held identity when the client stops", () => {
    const client = new StartsClient(null, null);
    client.state.holdIdentity = { mode: "show", sceneId: 1 };
    client.stop();
    expect(client.state.holdIdentity).toBeNull();
  });

  it("does not count a new host's partial first second as a mismatch while its first keyframe is held", () => {
    const state = createStartsState();
    ingestStreamFrame(state, keyframe({ mode: "show", sceneId: 1, flags: 0 }));
    ingestStreamFrame(state, summaryOf(8, 0));
    markStartsReconnect(state);
    rebaseStartsClock(state);
    state.holdIdentity = { mode: "show", sceneId: 1 };
    // The new host's first keyframe lands mid-second 9 and may not paint.
    ingestStreamFrame(state, keyframe({ mode: "show", sceneId: 0, seq: 9, baseUs: 9_500_000 }));
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "show",
      flags: 0,
      seq: 10,
      baseUs: 9_500_000,
      records: [sampleRec({ tile: 7, tStartDu: 0, dReadyUs: 35_000, dPingUs: 0, dPongUs: 250 })],
    });
    // Its summary for second 9 counts the whole second, of which the page saw one receipt.
    ingestStreamFrame(state, summaryOf(9, 3));
    expect(state.digestsMismatched).toBe(0);
  });

  it("shows a tile's lineage once it arrives when the tile was selected before it", () => {
    const state = createStartsState();
    state.auditOrigin = "ws://host-a/starts/v1";
    // Selected before the first keyframe: no receipt and no lineage to pin yet.
    pinTileSelection(state, 7);
    expect(buildHudSnapshot(state).selectedLineage).toBeNull();
    ingestStreamFrame(state, {
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq: 1,
      baseUs: 10_000_000,
      records: [sampleRec({ tile: 7, tStartDu: 0, dReadyUs: 35_000, dPingUs: 0, dPongUs: 250 })],
    });
    advancePlayout(state, 10_500);
    state.lineages.set(7, { tile: 7 } as never);
    expect(buildHudSnapshot(state).selectedReceipt).toEqual(expect.objectContaining({ tile: 7 }));
    expect(buildHudSnapshot(state).selectedLineage).toEqual(expect.objectContaining({ tile: 7 }));
    // Selected with a receipt whose lineage has not come yet.
    state.lineages.delete(7);
    pinTileSelection(state, 7);
    state.lineages.set(7, { tile: 7 } as never);
    expect(buildHudSnapshot(state).selectedLineage).toEqual(expect.objectContaining({ tile: 7 }));
  });

  it("stamps receipts with the audit endpoint of the host that produced them, and pairs no lineage across hosts", () => {
    const state = createStartsState();
    state.auditOrigin = "ws://host-a/starts/v1";
    const tick = (seq: number, baseUs: number): StreamFrame => ({
      kind: "tick",
      mode: "ping",
      flags: 0,
      seq,
      baseUs,
      records: [sampleRec({ tile: 7, tStartDu: 0, dReadyUs: 35_000, dPingUs: 0, dPongUs: 250 })],
    });
    ingestStreamFrame(state, tick(1, 10_000_000));
    advancePlayout(state, 10_500);
    state.auditOrigin = "ws://host-b/starts/v1";
    rebaseStartsClock(state);
    ingestStreamFrame(state, tick(2, 20_000_000));
    advancePlayout(state, 20_500);
    expect(state.waterfall.map((r) => r.auditOrigin)).toEqual(["ws://host-a/starts/v1", "ws://host-b/starts/v1"]);
    state.lineages.set(7, { tile: 7 } as never);
    pinSpecificReceipt(state, state.waterfall[0]!);
    // The inspector and the copied record carry no lineage for host A's receipt.
    expect(buildHudSnapshot(state).selectedLineage).toBeNull();
    // Following the live tile, whose last receipt is host B's here, pairs it with B's lineage; once the tile's receipt is A's it pairs none.
    const tileRec = state.tiles[7]!.lastReceipt!;
    state.tiles[7]!.lastReceipt = { ...tileRec, auditOrigin: "ws://host-a/starts/v1" };
    state.followSelectedTile = true;
    expect(buildHudSnapshot(state).selectedLineage).toBeNull();
    state.tiles[7]!.lastReceipt = tileRec;
    state.followSelectedTile = false;
    pinSpecificReceipt(state, state.waterfall[1]!);
    expect(buildHudSnapshot(state).selectedLineage).toEqual(expect.objectContaining({ tile: 7 }));
  });
});

function summaryOf(secUnix: number, verifiedCount: number): StreamFrame {
  return {
    kind: "summary",
    mode: "show",
    flags: 0,
    seq: 0,
    baseUs: (secUnix + 1) * 1_000_000,
    summary: {
      secUnix,
      verifiedCount,
      failedCount: 0,
      p50StartToPongUs: 0,
      p99StartToPongUs: 0,
      p50PongRttUs: 0,
      beatErrP50Us: 0,
      beatErrP99Us: 0,
      digestFnv64: 0n,
      activeHosts: 1,
      sceneId: 0,
    },
  };
}

describe("a recent VM's duration", () => {
  it("is in ms to five digits before the point, then in seconds, so it never outgrows its column", () => {
    expect(fmtVmDuration(35_000)).toBe("35.0 ms");
    expect(fmtVmDuration(99_999_900)).toBe("99999.9 ms");
    expect(fmtVmDuration(99_999_960)).toBe("100.0 s"); // would round to "100000.0 ms"
    expect(fmtVmDuration(100_000_000)).toBe("100.0 s");
    expect(fmtVmDuration(3_600_000_000)).toBe("3600.0 s");
  });
});
