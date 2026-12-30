import type { AddressInfo } from "node:net";
import { describe, expect, it } from "vitest";
import { WebSocket as NodeWebSocket, WebSocketServer } from "ws";
import { StartsClient, startsSocketUrl } from "../../app/_wall/starts-client.ts";
import { BOARD_COLS, BOARD_ROWS, BOARD_TILES, encodeStreamFrame, STREAM_FLAG_RESET } from "../starts-proto.ts";

/**
 * A host as `serve_ws` is one: it sends its keyframe at subscribe, before any sync is answered, and
 * another when it takes a mode. It starts in `mode` on `sceneId`. `scenes` is what its answer to a
 * sync says it draws, or nothing, as a host from before Full board says.
 */
async function standIn(mode: "show" | "ping", sceneId: number, scenes: number | undefined) {
  const wss = new WebSocketServer({ host: "127.0.0.1", port: 0 });
  await new Promise<void>((r) => wss.on("listening", r));
  const asked: unknown[] = [];
  wss.on("connection", (ws) => {
    let seq = 0;
    let now: "show" | "ping" = mode;
    const keyframe = () =>
      ws.send(
        encodeStreamFrame({
          kind: "keyframe",
          mode: now,
          // The page is alone on it, which the first keyframe of its socket says.
          flags: seq === 0 ? STREAM_FLAG_RESET : 0,
          seq: (seq += 1),
          baseUs: 5_000_000,
          cols: BOARD_COLS,
          rows: BOARD_ROWS,
          sceneId,
          board: new Uint8Array(BOARD_TILES * 4),
          lineages: [],
        }),
      );
    keyframe();
    ws.on("message", (data) => {
      const msg = JSON.parse(String(data)) as Record<string, unknown>;
      if (msg["type"] === "scene") asked.push(msg["scene_id"]);
      if (msg["type"] === "mode") {
        now = msg["mode"] as "show" | "ping";
        keyframe();
      }
      if (msg["type"] === "sync") {
        ws.send(JSON.stringify({ type: "sync_reply", id: msg["id"], t_client_ms: msg["t_client_ms"], t_coord_ms: 1, scenes }));
      }
    });
  });
  const url = `ws://127.0.0.1:${(wss.address() as AddressInfo).port}/starts/v1`;
  const close = () => {
    for (const ws of wss.clients) ws.terminate();
    return new Promise((r) => wss.close(r));
  };
  return { url, asked, close };
}

/** The next HUD update at which `done` holds. */
const hudWhere = (client: StartsClient, done: () => boolean) =>
  new Promise<void>((resolve) => {
    const off = client.subscribeHud(() => {
      if (!done()) return;
      off();
      resolve();
    });
  });

describe("moving to another Starts host", () => {
  it.each([
    ["in the viewer's mode", "show" as const],
    ["in another mode", "ping" as const],
  ])("takes the scene of a new host %s that does not draw the viewer's", async (_, mode) => {
    const prevWs = globalThis.WebSocket;
    globalThis.WebSocket = NodeWebSocket as unknown as typeof WebSocket;
    const full = await standIn("show", 5, 6);
    const old = await standIn(mode, 0, undefined);
    const client = new StartsClient(full.url, null, 200);
    try {
      const onFull = hudWhere(client, () => client.state.sceneId === 5 && client.state.sceneCount === 6);
      client.start();
      await onFull;
      const taken = hudWhere(
        client,
        () => client.url === startsSocketUrl(old.url) && client.state.holdIdentity === null && client.state.sceneId === 0,
      );
      client.setHosts([{ host: "old", urls: [old.url] }]);
      await taken;
      expect(client.state.mode).toBe("show");
      expect(old.asked).toEqual([]);
    } finally {
      client.stop();
      globalThis.WebSocket = prevWs;
      await full.close();
      await old.close();
    }
  }, 120_000);
});
