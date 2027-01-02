// The mock director and VM refuse, count and answer as the real ones do (docs/fleet/moves.md).

import { EventEmitter } from "node:events";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { WebSocket } from "ws";
import { MovesModel, parseDirector, type DirectorState } from "../../core/moves.ts";
import { MockMoves } from "../moves.ts";

class Peer extends EventEmitter {
  readonly got: string[] = [];
  send(text: string): void {
    this.got.push(text);
  }
  close(): void {
    this.emit("close");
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
      vi.advanceTimersByTime(1000 + 80 + 1500);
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
    // The VM runs on until the director has looked at both hosts.
    vi.advanceTimersByTime(80);
    visitor.say("0");
    expect(visitor.got).not.toContain("0");
    mock.admin({ reset: true });
    visitor.say("1");
    expect(visitor.got.filter((text) => /^\d+$/.test(text))).toEqual(["0", "1"]);
  });

  it("keeps the next step's time when somebody else comes to watch", () => {
    mock.admin({ auto_ms: 4000 });
    const { at } = page.state().next!;
    vi.advanceTimersByTime(1000);
    const other = new Peer();
    mock.connectDirector(other as unknown as WebSocket);
    expect(other.state()).toMatchObject({ next: { at } });
    vi.advanceTimersByTime(3000);
    expect(page.state().step).toMatchObject({ kind: "move" });
  });

  it("lets no line pass the ones it holds", () => {
    const visitor = new Peer();
    mock.connectVm(visitor as unknown as WebSocket);
    mock.admin({ do: "move" });
    // The VM runs on until the director has looked at both hosts.
    vi.advanceTimersByTime(80);
    visitor.say("0");
    expect(visitor.got).not.toContain("0");
    // The silence is over, and what was held is not out yet.
    vi.setSystemTime(Date.now() + 1500);
    visitor.say("1");
    vi.advanceTimersByTime(1500);
    expect(visitor.got.filter((text) => /^\d+$/.test(text))).toEqual(["0", "1"]);
  });

  it("does nothing with a VM that starts, and goes on when it runs", () => {
    mock.admin({ auto_ms: 1000 });
    mock.admin({ lose_vm: true, start_ms: 60_000 });
    expect(page.state()).toMatchObject({ next: null, refused: { move: "A new VM is starting" } });
    page.say(JSON.stringify({ do: "move" }));
    expect(page.got.at(-1)).toBe(JSON.stringify({ v: 1, no: "A new VM is starting" }));
    vi.advanceTimersByTime(59_000);
    expect(page.state().vm.state).toBe("starting");
    vi.advanceTimersByTime(1000);
    expect(page.state()).toMatchObject({ vm: { state: "running" }, next: { kind: "move" } });
  });

  it("takes the step that it may when the other is refused", () => {
    mock.admin({ auto_ms: 1000, refuse: { move: "Machine B is not ready" } });
    expect(page.state().next).toMatchObject({ kind: "upgrade" });
    mock.admin({ refuse: { move: "Machine B is not ready", upgrade: "Proxy 2 is not ready" } });
    expect(page.state().next).toBeNull();
  });

  it("has the director answer again once the machines are started", () => {
    mock.admin({ director_down: true });
    const model = new MovesModel();
    expect(model.woken(mock.wake())).toBe(true);
    expect(model.view(0).next).toContain("They are starting");
    const other = new Peer();
    mock.connectDirector(other as unknown as WebSocket);
    expect(other.state().vm.state).toBe("running");
    expect(JSON.parse(mock.wake())).toEqual({ v: 1, state: "running" });
  });
});
