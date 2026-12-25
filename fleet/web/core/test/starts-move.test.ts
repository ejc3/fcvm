import type { AddressInfo } from "node:net";
import { describe, expect, it } from "vitest";
import { WebSocket as NodeWebSocket, WebSocketServer } from "ws";
import { StartsClient, startsSocketUrl } from "../../app/_wall/starts-client.ts";
import { BOARD_COLS, BOARD_ROWS, BOARD_TILES, encodeStreamFrame } from "../starts-proto.ts";

/**
 * A host that answers a sync and only then sends its keyframe, in Show on `sceneId`. `scenes` is
 * what its answer says it draws, or nothing, as a host from before Full board says.
 */
async function standIn(sceneId: number, scenes: number | undefined) {
  const wss = new WebSocketServer({ host: "127.0.0.1", port: 0 });
  await new Promise<void>((r) => wss.on("listening", r));
  const asked: unknown[] = [];
  wss.on("connection", (ws) => {
    let shown = false;
    ws.on("message", (data) => {
      const msg = JSON.parse(String(data)) as Record<string, unknown>;
      if (msg["type"] === "scene") asked.push(msg["scene_id"]);
      if (msg["type"] !== "sync") return;
      ws.send(JSON.stringify({ type: "sync_reply", id: msg["id"], t_client_ms: msg["t_client_ms"], t_coord_ms: 1, scenes }));
      if (shown) return;
      shown = true;
      ws.send(
        encodeStreamFrame({
          kind: "keyframe",
          mode: "show",
          flags: 0,
          seq: 1,
          baseUs: 5_000_000,
          cols: BOARD_COLS,
          rows: BOARD_ROWS,
          sceneId,
          board: new Uint8Array(BOARD_TILES * 4),
          lineages: [],
        }),
      );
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
  it("does not freeze the board when the new host has said it does not draw the scene", async () => {
    const prevWs = globalThis.WebSocket;
    globalThis.WebSocket = NodeWebSocket as unknown as typeof WebSocket;
    const full = await standIn(5, 6);
    const old = await standIn(0, undefined);
    const client = new StartsClient(full.url, null, 200);
    try {
      const onFull = hudWhere(client, () => client.state.sceneId === 5 && client.state.sceneCount === 6);
      client.start();
      await onFull;
      let held: unknown = "never served";
      const moved = hudWhere(client, () => {
        if (client.url !== startsSocketUrl(old.url)) return false;
        held = client.state.holdIdentity;
        return true;
      });
      client.setHosts([{ host: "old", urls: [old.url] }]);
      await moved;
      expect(held).toBeNull();
      expect(client.state.sceneId).toBe(0);
      expect(old.asked).toEqual([]);
    } finally {
      client.stop();
      globalThis.WebSocket = prevWs;
      await full.close();
      await old.close();
    }
  }, 120_000);
});
