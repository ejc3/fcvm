import { afterEach, describe, expect, it } from "vitest";
import WebSocket from "ws";
import { decodeStreamFrame, type VmRecord } from "../../core/starts-proto.ts";
import { FULL_BOARD_SCENE } from "../../core/starts-scenes.ts";
import { MockStartsHost } from "../starts-host.ts";

const hosts: MockStartsHost[] = [];
afterEach(async () => {
  for (const h of hosts.splice(0)) await h.stop();
});

const isDab = (r: VmRecord) => r.r === 1 && r.g === 2 && r.b === 3;

describe("the mock Starts host, as the host: dabs on a Full board", () => {
  it("takes at most every other start for them, one for each flap", async () => {
    const host = new MockStartsHost(200);
    hosts.push(host);
    const ws = new WebSocket(await host.start());
    const dabbed: VmRecord[] = [];
    const ticks: { dabs: number; all: number }[] = [];
    let sent = false;
    await new Promise<void>((resolve, reject) => {
      ws.once("error", reject);
      ws.on("open", () => ws.send(JSON.stringify({ type: "scene", scene_id: FULL_BOARD_SCENE })));
      ws.on("message", (data: Buffer, binary) => {
        const frame = binary ? decodeStreamFrame(new Uint8Array(data)) : null;
        if (frame?.kind === "keyframe" && frame.sceneId === FULL_BOARD_SCENE && !sent) {
          sent = true;
          // One flap over and over, then thirty others.
          const dab = (tile: number) => ws.send(JSON.stringify({ type: "inject_color", tile, r: 1, g: 2, b: 3 }));
          for (let i = 0; i < 100; i++) dab(0);
          for (let tile = 1; tile <= 30; tile++) dab(tile);
        }
        if (frame?.kind !== "tick") return;
        const dabs = frame.records.filter(isDab);
        if (dabs.length === 0) return;
        dabbed.push(...dabs);
        ticks.push({ dabs: dabs.length, all: frame.records.length });
        if (dabbed.some((r) => r.tile === 30)) resolve();
      });
    });
    ws.close();
    for (const t of ticks) expect(t.dabs).toBeLessThanOrEqual(Math.ceil(t.all / 2));
    // A flap dabbed again while it waits is started once, not a hundred times.
    expect(dabbed.filter((r) => r.tile === 0).length).toBeLessThan(10);
  }, 120_000);
});
