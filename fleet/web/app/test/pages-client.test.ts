// The page's frame socket glue (app/_wall/pages-client.ts) in Node, against a real listener: it
// connects to the names the coordinator publishes in state.renders (never the report's), and a
// connection the host's front closes without a byte (its answer to a ninth connection from one
// IPv4 source) is a failure like any other: the next name at once, then a wait and both again.
import http from "node:http";
import type { Duplex } from "node:stream";
import { afterEach, describe, expect, it } from "vitest";
import { WebSocketServer } from "ws";
import type { Renders } from "../../core/protocol.ts";
import { PagesClient } from "../_wall/pages-client.ts";

let server: http.Server | null = null;
let client: PagesClient | null = null;
afterEach(async () => {
  client?.stop();
  client = null;
  if (server) await new Promise<void>((r) => server!.close(() => r()));
  server = null;
});

async function listen(onUpgrade: (socket: Duplex, req: http.IncomingMessage, head: Buffer) => void): Promise<number> {
  server = http.createServer((_q, s) => s.writeHead(404).end());
  server.on("upgrade", (req, socket, head) => {
    socket.on("error", () => {});
    onUpgrade(socket, req, head);
  });
  await new Promise<void>((r) => server!.listen(0, "127.0.0.1", () => r()));
  return (server.address() as { port: number }).port;
}

function renders(port: number): Renders {
  return {
    host: "h1",
    pages: [{ id: "example.com", url: "https://example.com/" }],
    cpus: 40,
    confined: true,
    build: {},
    // the report's own names, which the page must not use
    report: { at: 1, frame_url: `ws://127.0.0.1:${port}/report-v6`, frame_url_v4: `ws://127.0.0.1:${port}/report-v4`, sides: {}, tiles: [], overlay_seq: null, withheld: null },
    report_at: 1,
    frame_url: `ws://127.0.0.1:${port}/frames?n=v6`,
    frame_url_v4: `ws://127.0.0.1:${port}/frames?n=v4`,
    draining: false,
    overlay: null,
    transforms: { both: [], chromium_only: [] },
    max_overlay_chars: 40,
    change_interval_s: 30,
  };
}

const until = async (pred: () => boolean, ms = 5000) => {
  const end = Date.now() + ms;
  while (!pred()) {
    if (Date.now() > end) throw new Error("condition not met in time");
    await new Promise((r) => setTimeout(r, 20));
  }
};

describe("the page's frame socket", () => {
  it("connects to state.renders' names; a close with no response moves on, waits, and tries both again", async () => {
    const paths: string[] = [];
    let accept = false;
    const wss = new WebSocketServer({ noServer: true });
    const port = await listen((socket, req, head) => {
      paths.push(req.url ?? "");
      if (!accept) {
        socket.destroy(); // closed without a byte, as the host's front does
        return;
      }
      wss.handleUpgrade(req, socket, head, (ws) => ws.send(JSON.stringify({ type: "hello", v: 1, pages: [], sides: ["fcvm", "kitesurf"], shot: "/shot/{side}/{page}/{sha256}.jpg" })));
    });
    client = new PagesClient();
    client.update(renders(port));
    await until(() => client!.getState().link.phase === "waiting");
    expect(client.opens.map((o) => o.family)).toEqual(["v6", "v4"]);
    expect(paths).toEqual(["/frames?n=v6", "/frames?n=v4"]);
    // the wait is over: both names again, from the first
    accept = true;
    await until(() => client!.getState().link.phase === "open");
    expect(client.opens.at(-1)).toEqual({ family: "v6", url: `ws://127.0.0.1:${port}/frames?n=v6` });
    expect(paths.every((p) => p.startsWith("/frames"))).toBe(true);
    wss.close();
  });
});
