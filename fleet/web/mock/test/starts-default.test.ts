import { afterEach, describe, expect, it } from "vitest";
import WebSocket from "ws";
import { decodeStreamFrame, type StreamFrame } from "../../core/starts-proto.ts";
import { MockStartsHost } from "../starts-host.ts";

type Keyframe = Extract<StreamFrame, { kind: "keyframe" }>;

const hosts: MockStartsHost[] = [];
afterEach(async () => {
  for (const h of hosts.splice(0)) await h.stop();
});

async function start() {
  const host = new MockStartsHost(200);
  hosts.push(host);
  return await host.start();
}

/** A new socket and its first keyframe. */
function join(url: string): Promise<{ ws: WebSocket; kf: Keyframe }> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url);
    ws.once("error", reject);
    ws.once("message", (data: Buffer) => resolve({ ws, kf: decodeStreamFrame(new Uint8Array(data)) as Keyframe }));
  });
}

/** Close, and wait for the closing handshake: the mock has dropped the viewer by then. */
function leave(ws: WebSocket): Promise<void> {
  return new Promise((resolve) => {
    ws.once("close", () => resolve());
    ws.close();
  });
}

describe("the mock Starts host, as the host: its default board", () => {
  it("starts in Show on Christmas, and returns there for a viewer who arrives alone", async () => {
    const url = await start();
    const first = await join(url);
    expect([first.kf.mode, first.kf.sceneId]).toEqual(["show", 1]);
    const took = new Promise<void>((resolve) => {
      first.ws.on("message", (data: Buffer, binary) => {
        if (binary && decodeStreamFrame(new Uint8Array(data))?.mode === "ping") resolve();
      });
    });
    first.ws.send(JSON.stringify({ type: "mode", mode: "ping" }));
    await took;
    const second = await join(url);
    expect(second.kf.mode).toBe("ping");
    await leave(second.ws);
    await leave(first.ws);
    const third = await join(url);
    expect([third.kf.mode, third.kf.sceneId]).toEqual(["show", 1]);
    await leave(third.ws);
  });
});
