// The mock director and VM refuse, count and answer as the real ones do (docs/fleet/moves.md).

import { EventEmitter } from "node:events";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { WebSocket } from "ws";
import { parseDirector, type DirectorState } from "../../core/moves.ts";
import { MockMoves } from "../moves.ts";

class Peer extends EventEmitter {
  readonly got: string[] = [];
  send(text: string): void {
    this.got.push(text);
  }
  say(text: string): void {
    this.emit("message", Buffer.from(text));
  }
  state(): DirectorState {
    const last = this.got.map(parseDirector).filter((m) => m?.kind === "state").at(-1);
    if (last?.kind !== "state") throw new Error("no state");
    return last.state;
  }
}

describe("the mock moves demo", () => {
  let mock: MockMoves;
  let page: Peer;
  beforeEach(() => {
    vi.useFakeTimers();
    mock = new MockMoves(0);
    page = new Peer();
    mock.connectDirector(page as unknown as WebSocket);
    vi.advanceTimersByTime(5000);
  });
  afterEach(() => vi.useRealTimers());

  it.each([
    [1, "No proxy has the way to the VM"],
    [2, "Proxy 2 is not ready"],
  ])("refuses a proxy step while proxy %i is gone, and still moves", (gone, why) => {
    mock.admin({ gone });
    for (const what of ["upgrade", "kill"]) {
      page.say(JSON.stringify({ do: what }));
      expect(page.got.at(-1)).toBe(JSON.stringify({ v: 1, no: why }));
    }
    expect(page.state()).toMatchObject({ step: null, refused: { upgrade: why, kill: why } });
    // The fourth step by itself would be an upgrade.
    mock.admin({ auto_ms: 1000 });
    const kinds: string[] = [];
    for (let i = 0; i < 5; i++) {
      kinds.push(page.state().next!.kind);
      vi.advanceTimersByTime(1000 + 1500);
    }
    expect(kinds).toEqual(Array(5).fill("move"));
  });

  it("says how long a step took", () => {
    for (const [what, ms] of [["move", 1500], ["upgrade", 1560], ["kill", 1560]] as const) {
      mock.admin({ do: what });
      mock.admin({ move_ms: 1500 });
      vi.advanceTimersByTime(5000);
      expect(page.state().last).toMatchObject({ kind: what, took_ms: ms });
    }
  });

  it("returns the lines it held when it is reset", () => {
    const visitor = new Peer();
    mock.connectVm(visitor as unknown as WebSocket);
    mock.admin({ do: "move" });
    visitor.say("0");
    mock.admin({ reset: true });
    visitor.say("1");
    expect(visitor.got.filter((text) => /^\d+$/.test(text))).toEqual(["0", "1"]);
  });
});
