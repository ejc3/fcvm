// The check that runs against the deployed moves demo, against the mock: it passes on a demo that
// works, starts one that is stopped, and fails on each thing it is there to find.

import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { WebSocketServer } from "ws";
import type { MovesUrls } from "../../core/moves.ts";
import { smoke, urlsIn } from "../../scripts/moves-smoke.ts";
import { MockMoves } from "../moves.ts";

describe("the smoke of the moves demo", () => {
  let mock: MockMoves;
  let server: Server;
  let sockets: WebSocketServer;
  let urls: MovesUrls;
  let stopped = false;
  beforeEach(async () => {
    mock = new MockMoves(50);
    mock.start();
    mock.admin({ move_ms: 50 });
    sockets = new WebSocketServer({ noServer: true });
    server = createServer((_req, res) => {
      stopped = false;
      res.end('{"v":1,"state":"starting"}');
    });
    server.on("upgrade", (req, socket, head) => {
      if (stopped) return void socket.destroy();
      sockets.handleUpgrade(req, socket, head, (ws) => (req.url === "/vm" ? mock.connectVm(ws) : mock.connectDirector(ws)));
    });
    await new Promise<void>((up) => server.listen(0, "127.0.0.1", up));
    const at = `127.0.0.1:${(server.address() as AddressInfo).port}`;
    urls = { director: `ws://${at}/events`, vm: `ws://${at}/vm`, wake: `http://${at}/wake` };
  });
  afterEach(() => {
    mock.stop();
    sockets.close();
    server.close();
  });
  const run = () => smoke(urls, { start: 60_000, steps: 120_000 });

  it("passes after a move and an upgrade", async () => {
    const got = await run();
    expect(got.steps).toEqual(expect.arrayContaining(["move", "upgrade"]));
    expect(got.lines).toBeGreaterThan(0);
  });

  it("counts a move only when it was watched from its start", async () => {
    mock.admin({ auto_ms: 0 });
    mock.admin({ move_ms: 3_000, do: "move" });
    const said = expect(smoke(urls, { start: 60_000, steps: 8_000 })).rejects.toThrow("steps [upgrade]");
    await expect.poll(() => sockets.clients.size, { timeout: 60_000 }).toBe(2);
    const ended = new WebSocket(urls.director);
    await new Promise<void>((done) => {
      ended.onmessage = (e) => {
        if ((JSON.parse(String(e.data)) as { last: unknown }).last !== null) done();
      };
    });
    ended.close();
    mock.admin({ do: "upgrade" });
    await said;
  });

  it("sends a line after the last step", async () => {
    const got = await run();
    expect(got.lines_after).toBeGreaterThan(0);
  });

  it("starts machines that are stopped", async () => {
    stopped = true;
    await run();
    expect(stopped).toBe(false);
  });

  it("fails when a connection was opened again, or closed", async () => {
    mock.admin({ auto_ms: 0 });
    const again = run();
    const said = expect(again).rejects.toThrow("a connection was opened again");
    await expect.poll(() => sockets.clients.size, { timeout: 60_000 }).toBe(2);
    mock.admin({ new_out: true, move_ms: 50, do: "move" });
    await said;

    const closed = expect(run()).rejects.toThrow("/vm closed with");
    await expect.poll(() => sockets.clients.size, { timeout: 60_000 }).toBe(2);
    mock.admin({ lose_vm: true, start_ms: 50 });
    await closed;
  });

  it("fails when the VM's own connection stands still", async () => {
    mock.admin({ hold_out: true });
    await expect(smoke(urls, { start: 60_000, steps: 8_000 })).rejects.toThrow("the VM's own connection brought no line after the steps");
  });

  it("finds the addresses in the page that a visitor gets", () => {
    const urls = { director: "wss://moves.example/events", vm: "wss://vm.moves.example/", wake: "https://wake.example/?a=1&b=2" };
    // As Next.js writes it: a string in a script, in parts, with what could end the script escaped.
    const payload = `7:${JSON.stringify(["$", "$L8", null, { moves: urls }])}\n`;
    const part = (text: string) => `<script>self.__next_f.push([1,${JSON.stringify(text).replaceAll("&", "\\u0026")}])</script>`;
    const cut = payload.indexOf("wake.example");
    expect(urlsIn(`<script>self.__next_f.push([0])</script>${part(payload.slice(0, cut))}${part(payload.slice(cut))}`)).toEqual(urls);
    expect(() => urlsIn("<p>The wall</p>")).toThrow("does not offer the demo");
  });
});
