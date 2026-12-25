// One mock Starts host for the tests that move a page between hosts: a `/starts/v1` WebSocket
// server of its own on a port the kernel picks, with the messages and connections it saw.

import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { WebSocketServer, type WebSocket } from "ws";
import { MockStarts } from "./starts.ts";

export class MockStartsHost {
  /** Every text message a page sent, in order, over every connection. */
  readonly received: Record<string, unknown>[] = [];
  /** Connections accepted so far, and how many are open now. */
  accepted = 0;
  open = 0;
  private readonly sockets = new Set<WebSocket>();
  private readonly engine: MockStarts;
  private readonly server: Server;
  private readonly wss = new WebSocketServer({ noServer: true });
  port = 0;

  /**
   * With `silent` the host accepts connections and sends nothing, as one whose stream has not begun.
   * With `answerFirst` a connection's frames are held until its first `sync_reply` has been sent.
   */
  constructor(rate: number, opts: NonNullable<ConstructorParameters<typeof MockStarts>[1]> & { silent?: boolean; answerFirst?: boolean } = {}) {
    this.engine = new MockStarts(rate, opts);
    const silent = opts.silent === true;
    const answerFirst = opts.answerFirst === true;
    this.server = createServer((req, res) => {
      if (req.url === "/starts/audit") this.engine.serveAudit(req, res);
      else res.writeHead(404).end();
    });
    this.server.on("upgrade", (req, socket, head) => {
      this.wss.handleUpgrade(req, socket, head, (ws) => {
        this.accepted += 1;
        this.open += 1;
        this.sockets.add(ws);
        ws.on("message", (raw, isBinary) => {
          if (isBinary) return;
          try {
            this.received.push(JSON.parse(raw.toString()) as Record<string, unknown>);
          } catch {
            // Not JSON: the engine ignores it too.
          }
        });
        ws.on("close", () => {
          this.open -= 1;
          this.sockets.delete(ws);
        });
        if (answerFirst) holdUntilAnswered(ws);
        if (!silent) this.engine.connect(ws);
      });
    });
  }

  /**
   * Listen (on a port the kernel picks unless one is given) and start the engine; the stream URL.
   * With `stream: false` the board stays blank and sends nothing until `beginStream`.
   */
  async start(host = "127.0.0.1", port = 0, { stream = true }: { stream?: boolean } = {}): Promise<string> {
    await new Promise<void>((resolve) => this.server.listen(port, host, resolve));
    this.port = (this.server.address() as AddressInfo).port;
    if (stream) this.engine.start();
    return this.url(host);
  }

  /** Another viewer's choice, applied at once. */
  choose(msg: Record<string, unknown>): void {
    this.engine.choose(msg);
  }

  beginStream(): void {
    this.engine.start();
  }

  url(host = "127.0.0.1"): string {
    return `ws://${host}:${this.port}/starts/v1`;
  }

  /** Close every connection, as a draining host does; it still accepts new ones. */
  dropConnections(): void {
    for (const ws of this.sockets) ws.close();
  }

  async stop(): Promise<void> {
    this.engine.stop();
    for (const ws of this.sockets) ws.terminate();
    await new Promise<void>((resolve) => this.server.close(() => resolve()));
  }
}

/** Keep the socket's binary frames back until a `sync_reply` has gone out, then send them in order. */
function holdUntilAnswered(ws: WebSocket): void {
  const send = ws.send.bind(ws) as (data: string | Uint8Array) => void;
  let held: Uint8Array[] | null = [];
  ws.send = ((data: string | Uint8Array) => {
    if (held !== null && typeof data !== "string") {
      held.push(data);
      return;
    }
    send(data);
    if (held === null || typeof data !== "string" || (JSON.parse(data) as { type?: unknown }).type !== "sync_reply") return;
    const frames = held;
    held = null;
    for (const frame of frames) send(frame);
  }) as WebSocket["send"];
}
