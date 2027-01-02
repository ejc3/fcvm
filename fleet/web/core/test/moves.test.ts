import { describe, expect, it } from "vitest";
import { clock, MAX_OUTSTANDING, MovesModel, movesUrls, parseDirector, parseVm, STEP_SLACK_MS } from "../moves.ts";
import { vmAddress } from "../../app/vm-address.ts";

const director = (over: Record<string, unknown> = {}) =>
  JSON.stringify({
    v: 1,
    now: 1_798_856_798_123,
    viewers: 3,
    vm: { at: "a", state: "running", since: 1_798_851_536_000 },
    hosts: { a: { up: true }, b: { up: true } },
    proxies: [
      { state: "carries", build: "1a2b3c4" },
      { state: "ready", build: "5d6e7f8" },
    ],
    step: null,
    next: { kind: "move", at: 1_798_856_802_000 },
    last: null,
    refused: {},
    ...over,
  });

const status = (conn = "c1", out = "o1", lines = 48_210) =>
  JSON.stringify({ v: 1, conn, out: { conn: out, up: true, lines, lost: 0, age_ms: 4_821_000 } });

/** A model with an open connection that has sent and got back `n` lines, a line every 100 ms from 0. */
function flowing(n: number): MovesModel {
  const m = new MovesModel();
  m.vmOpened(0);
  m.directorOpened();
  m.directorText(director(), 0);
  for (let i = 0; i < n; i++) send(m, i * 100);
  return m;
}

function send(m: MovesModel, at: number): string | null {
  const line = m.tick(at);
  if (line !== null) m.vmText(line, at + 5);
  return line;
}

describe("the addresses", () => {
  it("needs both, and only ws or wss", () => {
    expect(movesUrls({})).toBeNull();
    expect(movesUrls({ FLEET_MOVES_URL: "wss://moves.example.test/events" })).toBeNull();
    expect(movesUrls({ FLEET_MOVES_URL: "https://moves.example.test", FLEET_MOVES_VM_URL: "wss://vm.example.test/" })).toBeNull();
    expect(movesUrls({ FLEET_MOVES_URL: " wss://moves.example.test/events ", FLEET_MOVES_VM_URL: "wss://vm.example.test/" })).toEqual({
      director: "wss://moves.example.test/events",
      vm: "wss://vm.example.test/",
    });
    const both = { FLEET_MOVES_URL: "wss://moves.example.test/events", FLEET_MOVES_VM_URL: "wss://vm.example.test/" };
    expect(movesUrls({ ...both, FLEET_MOVES_WAKE_URL: "https://wake.example.test/" })?.wake).toBe("https://wake.example.test/");
    expect(movesUrls({ ...both, FLEET_MOVES_WAKE_URL: "wake" })?.wake).toBeUndefined();
  });
});

describe("the director's messages", () => {
  it("reads the example of docs/fleet/moves.md", () => {
    const m = parseDirector(
      director({
        next: null,
        last: { kind: "upgrade", ok: true, by: "visitor", proxy: 1, from: "5d6e7f8", to: "1a2b3c4", took_ms: 410 },
        refused: { upgrade: "Proxy 2 is being replaced" },
      }),
    );
    expect(m).toMatchObject({ kind: "state", state: { last: { kind: "upgrade", proxy: 1, took_ms: 410 }, refused: { upgrade: "Proxy 2 is being replaced" } } });
    expect(parseDirector('{"v":1,"no":"Something else is running"}')).toEqual({ kind: "no", why: "Something else is running" });
    expect(parseDirector(director({ step: { kind: "move", from: "a", to: "b", since: 1 } }))).toMatchObject({ state: { step: { kind: "move", from: "a", to: "b" } } });
  });

  it("refuses what is not the whole message", () => {
    for (const raw of [
      "",
      "{",
      "[]",
      "null",
      '{"v":2,"no":"x"}',
      '{"v":1,"no":""}',
      director({ v: 2 }),
      director({ now: "1" }),
      director({ vm: { at: "c", state: "running", since: 1 } }),
      director({ vm: { at: "a", state: "gone", since: 1 } }),
      director({ hosts: { a: { up: true } } }),
      director({ proxies: [{ state: "carries", build: "x" }] }),
      director({ proxies: [{ state: "carries", build: "x" }, { state: "sleeping", build: "y" }] }),
      director({ step: { kind: "upgrade", proxy: 3, from: "a", to: "b", since: 1 } }),
      director({ step: { kind: "move", since: 1 } }),
      director({ next: { kind: "reboot", at: 1 } }),
      director({ last: { kind: "move", ok: "yes", from: "a", to: "b", took_ms: 1 } }),
      director({ refused: { move: 4 } }),
      `"${"x".repeat(20_000)}"`,
    ]) {
      expect(parseDirector(raw), raw.slice(0, 80)).toBeNull();
    }
  });
});

describe("the VM's messages", () => {
  it("reads a returned number and the status", () => {
    expect(parseVm("0")).toEqual({ kind: "line", n: 0 });
    expect(parseVm("48210")).toEqual({ kind: "line", n: 48210 });
    expect(parseVm(status())).toMatchObject({ kind: "status", status: { conn: "c1", out: { lines: 48_210 } } });
  });

  it("refuses anything else", () => {
    for (const raw of ["", "-1", "1.5", "01", "1e3", " 1", "{}", '{"v":1,"conn":"c"}', status().replace('"lost":0', '"lost":-1'), status().replace('"up":true', '"up":1')]) {
      expect(parseVm(raw), raw).toBeNull();
    }
  });
});

describe("the count", () => {
  it("counts what comes back in order, and what was skipped as lost", () => {
    const m = flowing(3);
    for (let i = 0; i < 3; i++) m.tick(300 + i * 100);
    m.vmText("4", 600);
    m.vmText("4", 601);
    m.vmText("99", 602);
    expect(m.view(700)).toMatchObject({ inCount: "4", inNote: expect.stringContaining("1 lost") });
  });

  it("stops sending before the VM would close a connection that is behind", () => {
    const m = new MovesModel();
    m.vmOpened(0);
    let sent = 0;
    for (let i = 0; i < 500; i++) if (m.tick(i * 100) !== null) sent++;
    expect(sent).toBe(MAX_OUTSTANDING);
  });

  it("starts again on a new connection and says so, and shows only what the VM reported", () => {
    const m = flowing(5);
    expect(m.view(500).outCount).toBe("none yet");
    m.vmText(status(), 500);
    expect(m.view(500).outCount).toBe("48,210");
    m.vmClosed(1006);
    expect(m.view(600).inNote).toContain("closed");
    m.vmOpened(700);
    expect(m.view(700)).toMatchObject({ inCount: "0", outCount: "48,210" });
    expect(m.view(700).inNote).toContain("the count started again");
    m.vmText(status("c2", "o2", 7), 800);
    expect(m.view(800)).toMatchObject({ outCount: "7", outNote: expect.stringContaining("A new connection was opened") });
  });

  it("takes a new VM that has no connection out yet, and names none as opened again until there is one", () => {
    const m = flowing(5);
    m.vmText(status("c1", "", 0).replace('"up":true', '"up":false'), 500);
    m.vmText(status("c1", "o1"), 550);
    expect(m.view(550).outNote).not.toContain("new connection");
    m.vmText(status("c1", "", 0).replace('"up":true', '"up":false'), 600);
    expect(m.view(600)).toMatchObject({ outCount: "0", outWaiting: true, outNote: expect.stringContaining("is down") });
    expect(m.view(600).outNote).not.toContain("new connection");
    m.vmText(status("c1", "o2", 7), 700);
    expect(m.view(700)).toMatchObject({ outCount: "7", outNote: expect.stringContaining("A new connection was opened") });
  });

  it("still says that the count started again after attempts that the VM turned away", () => {
    const m = flowing(5);
    m.vmClosed(1006);
    for (const at of [600, 700, 800]) {
      m.vmOpened(at);
      if (at < 800) m.vmClosed(1013);
    }
    expect(m.view(800).inNote).toContain("the count started again");
  });

  it("says a full VM", () => {
    const m = new MovesModel();
    m.vmClosed(1013);
    expect(m.view(0).inNote).toBe("The VM is full. Trying again.");
  });
});

describe("machines that were stopped", () => {
  it("says that they start until the director answers, and nothing when they run", () => {
    const m = new MovesModel();
    m.directorClosed();
    expect(m.woken('{"v":1,"state":"running"}')).toBe(true);
    expect(m.view(0).next).toBe("The director cannot be reached. Trying again.");
    expect(m.woken('{"v":1,"state":"starting"}')).toBe(true);
    expect(m.view(0).next).toContain("They are starting");
    m.directorClosed();
    expect(m.view(0).next).toContain("They are starting");
    m.directorOpened();
    m.directorText(director(), 0);
    expect(m.view(0).next).not.toContain("starting");
    // An answer that was on its way.
    m.woken('{"v":1,"state":"starting"}');
    m.directorClosed();
    expect(m.view(0).next).toBe("The director cannot be reached. Trying again.");
    expect(m.woken("no")).toBe(false);
  });
});

describe("silences", () => {
  /** Ten lines, a step from 1000, lines held until 2540, then flowing. */
  function moved(step: Record<string, unknown>): MovesModel {
    const m = flowing(10);
    m.directorText(director({ step: { ...step, since: 1_798_856_798_123 }, next: null }), 950);
    const held: string[] = [];
    for (let at = 1000; at < 2500; at += 100) held.push(m.tick(at)!);
    for (const l of held) m.vmText(l, 2540);
    m.directorText(director({ next: null, last: { ...step, ok: true, took_ms: 1540 } }), 2600);
    // Lines flow again until no later gap can belong to the step.
    for (let at = 2600; at <= 2600 + STEP_SLACK_MS + 100; at += 100) send(m, at);
    return m;
  }

  it("is the longest gap between two returned numbers at the time of a step", () => {
    const m = moved({ kind: "move", from: "a", to: "b" });
    expect(m.bars()).toEqual([{ kind: "move", ms: 2540 - 905 }]);
    expect(m.view(5000).lastText).toBe("The last migration: a gap of 1.64 s. No line was lost.");
  });

  it("names the builds after a proxy step", () => {
    const m = moved({ kind: "upgrade", proxy: 2, from: "1a2b3c4", to: "5d6e7f8" });
    expect(m.view(5000).lastText).toBe("Proxy 2: 1a2b3c4 to 5d6e7f8. A gap of 1.64 s. No line was lost.");
  });

  /** A move the director reports from 1000 to 1300, with the VM silent for `ms` in it. */
  function quick(ms: number, before = 10): MovesModel {
    const m = flowing(before);
    const step = { kind: "move", from: "a", to: "b" };
    m.directorText(director({ step: { ...step, since: 1_798_856_798_123 }, next: null }), 1000);
    const resume = (before - 1) * 100 + 5 + ms;
    m.tick(resume - 5);
    m.vmText(String(before), resume);
    m.directorText(director({ next: null, last: { ...step, ok: true, took_ms: 300 } }), 1300);
    for (let at = resume + 95; at <= 1300 + STEP_SLACK_MS + 200; at += 100) send(m, at);
    return m;
  }

  it("draws a bar for every finished step, however short its silence", () => {
    expect(quick(240).bars()).toEqual([{ kind: "move", ms: 240 }]);
    expect(quick(240).view(5000).lastText).toBe("The last migration: a gap of 0.24 s. No line was lost.");
    expect(quick(100).bars()).toEqual([{ kind: "move", ms: 100 }]);
  });

  it("draws the bar only once no later gap can belong to the step", () => {
    const m = flowing(10);
    const step = { kind: "move", from: "a", to: "b" };
    m.directorText(director({ step: { ...step, since: 1_798_856_798_123 }, next: null }), 1000);
    m.directorText(director({ next: null, last: { ...step, ok: true, took_ms: 300 } }), 1300);
    for (let at = 1000; at <= 2000; at += 100) send(m, at);
    // The held lines arrive after the director said the move was done.
    for (let at = 2100; at < 2900; at += 100) m.tick(at);
    expect(m.bars()).toEqual([]);
    m.vmText("21", 2900);
    expect(m.bars()).toEqual([{ kind: "move", ms: 895 }]);
  });

  it("counts no silence while the page itself stood still, whichever event it handles first", () => {
    const m = flowing(10);
    const step = { kind: "move", from: "a", to: "b" };
    m.directorText(director({ step: { ...step, since: 1_798_856_798_123 }, next: null }), 1000);
    m.tick(1000);
    m.vmText("10", 5000);
    m.tick(5001);
    m.vmText("11", 5010);
    m.directorText(director({ next: null, last: { ...step, ok: true, took_ms: 300 } }), 5020);
    for (let at = 5101; at <= 5101 + STEP_SLACK_MS + 200; at += 100) send(m, at);
    expect(Math.max(...m.bars().map((bar) => bar.ms))).toBeLessThan(200);
  });

  it("draws no bar for a silence with no step, or for a step the page did not see whole", () => {
    const m = flowing(10);
    m.tick(1000);
    m.vmText("10", 9000);
    expect(m.bars()).toEqual([]);
    // The connection opened after the step began.
    const late = new MovesModel();
    late.directorOpened();
    late.directorText(director({ step: { kind: "move", from: "a", to: "b", since: 1_798_856_798_123 } }), 0);
    late.vmOpened(50);
    for (let at = 100; at < 300; at += 100) send(late, at);
    late.directorText(director({ last: { kind: "move", ok: true, from: "a", to: "b", took_ms: 300 } }), 300);
    for (let at = 300; at < 3000; at += 100) send(late, at);
    expect(late.bars()).toEqual([]);
  });

  it("draws no bar for a step that ended while the director's socket was closed", () => {
    const m = flowing(10);
    m.directorClosed("hidden");
    expect(m.view(1000).next).toBe("Connecting to the director.");
    m.directorOpened();
    expect(m.view(1000).next).toBe("Connecting to the director.");
    m.directorText(director({ last: { kind: "move", ok: true, from: "a", to: "b", took_ms: 300 } }), 1000);
    for (let at = 1000; at < 4000; at += 100) send(m, at);
    expect(m.bars()).toEqual([]);
    expect(m.view(4000).next).toMatch(/^Next: /);
  });

  it("does not take another step's end for that of a step whose end was never heard", () => {
    const m = flowing(10);
    const step = { kind: "move", from: "a", to: "b" };
    m.directorText(director({ step: { ...step, since: 1_798_856_798_123 }, next: null }), 1000);
    for (let at = 1000; at < 5000; at += 100) send(m, at);
    const kill = { kind: "kill", proxy: 1, from: "1a2b3c4", to: "1a2b3c4" };
    m.directorText(director({ now: 1_798_856_802_123, step: { ...kill, since: 1_798_856_802_123 }, next: null }), 5000);
    for (let at = 5000; at < 5500; at += 100) send(m, at);
    m.directorText(director({ now: 1_798_856_802_623, next: null, last: { ...kill, ok: true, took_ms: 500 } }), 5500);
    for (let at = 5500; at < 8000; at += 100) send(m, at);
    expect(m.bars().map((bar) => bar.kind)).toEqual(["kill"]);
  });

  it("does not count a silence of the connection before", () => {
    const m = flowing(10);
    m.tick(1000);
    for (let at = 1100; at <= 9900; at += 100) m.tick(at);
    m.vmText("10", 9950);
    m.vmClosed(1006);
    m.vmOpened(10_000);
    for (let at = 10_000; at < 10_200; at += 100) send(m, at);
    const step = { kind: "move", from: "a", to: "b" };
    m.directorText(director({ step: { ...step, since: 1_798_856_798_123 }, next: null }), 10_200);
    for (let at = 10_200; at < 10_500; at += 100) send(m, at);
    m.directorText(director({ next: null, last: { ...step, ok: true, took_ms: 300 } }), 10_500);
    for (let at = 10_500; at < 13_000; at += 100) send(m, at);
    expect(m.bars()).toEqual([{ kind: "move", ms: 100 }]);
  });

  it("puts a lost line down to the step that it was lost in, whatever comes later", () => {
    const m = moved({ kind: "move", from: "a", to: "b" });
    m.vmText(status(), 4300);
    const said = "The last migration: a gap of 1.64 s. No line was lost.";
    expect(m.view(4300).lastText).toBe(said);
    m.tick(4400);
    const later = m.tick(4500)!;
    m.vmText(later, 4505);
    expect(m.view(4600).inNote).toContain("1 lost");
    expect(m.view(4600).lastText).toBe(said);
    const lossy = flowing(10);
    const step = { kind: "move", from: "a", to: "b" };
    lossy.directorText(director({ step: { ...step, since: 1_798_856_798_123 }, next: null }), 1000);
    lossy.tick(1000);
    send(lossy, 1100);
    lossy.directorText(director({ next: null, last: { ...step, ok: true, took_ms: 300 } }), 1300);
    for (let at = 1300; at < 4000; at += 100) send(lossy, at);
    lossy.vmText(status(), 4000);
    expect(lossy.view(4000).lastText).toContain("1 lines were lost.");
    lossy.vmClosed(1006);
    lossy.vmOpened(4100);
    expect(lossy.view(4200).lastText).toContain("1 lines were lost.");
  });

  it("keeps saying the last finished step while the next one runs", () => {
    const m = moved({ kind: "move", from: "a", to: "b" });
    const last = { kind: "move", ok: true, from: "a", to: "b", took_ms: 1540 };
    m.directorText(director({ step: { kind: "upgrade", proxy: 1, from: "1a2b3c4", to: "5d6e7f8", since: 1_798_856_798_123 }, next: null, last }), 9000);
    expect(m.view(9100).lastText).toBe("The last migration: a gap of 1.64 s. No line was lost.");
  });

  it("does not count a gap in which the page itself sent late", () => {
    const m = flowing(10);
    const step = { kind: "move", from: "a", to: "b" };
    m.directorText(director({ step: { ...step, since: 1_798_856_798_123 } }), 950);
    send(m, 5000);
    m.directorText(director({ last: { ...step, ok: true, took_ms: 300 } }), 5100);
    for (let at = 5100; at < 8000; at += 100) send(m, at);
    // Not the 4 s in which the page itself sent nothing.
    expect(m.bars()).toEqual([{ kind: "move", ms: 100 }]);
  });
});

describe("the sentences", () => {
  it("gives the outward connection's age alone", () => {
    const m = flowing(1);
    m.vmText(status(), 10);
    expect(m.view(10).outNote).toBe("lines echoed, 0 lost. Open for 1:20:21.");
  });

  it("draws no build for a proxy whose machine does not answer", () => {
    const proxies = [{ state: "carries", build: "1a2b3c4" }, { state: "gone", build: null }];
    expect(parseDirector(director({ proxies }))).not.toBeNull();
    expect(parseDirector(director({ proxies: [proxies[0], { state: "gone" }] }))).toBeNull();
    const m = flowing(1);
    m.directorText(director({ proxies }), 10);
    expect(m.view(10).proxies[1]).toMatchObject({ state: "gone", build: "" });
  });

  it("draws no VM while one is starting, and says so or why not", () => {
    const m = flowing(1);
    m.directorText(director({ vm: { at: "b", state: "starting", since: 5 } }), 10);
    expect(m.view(10)).toMatchObject({ vmAt: null, notes: ["The VM was lost. A new one is starting."] });
    expect(m.view(10).aria).toContain("The VM is starting.");
    m.directorText(director({ vm: { at: "b", state: "starting", since: 5 }, refused: { move: "Machine B cannot be reached" } }), 20);
    expect(m.view(20)).toMatchObject({ vmAt: null, notes: ["Machine B cannot be reached."] });
  });

  it("does not call a VM lost because the director started again", () => {
    const m = flowing(1);
    m.directorClosed();
    m.directorOpened();
    m.directorText(director({ vm: { at: "a", state: "starting", since: 0 } }), 10);
    m.directorText(director({ vm: { at: "a", state: "running", since: 1_798_856_798_000 } }), 20);
    expect(m.view(20).notes).toEqual([]);
    m.directorClosed();
    m.directorOpened();
    m.directorText(director({ vm: { at: "a", state: "running", since: 1_798_856_799_000 } }), 30);
    expect(m.view(30).notes).toEqual([]);
  });

  it("counts down to the next step by the director's clock", () => {
    const m = flowing(1);
    expect(m.view(0).next).toBe("Next: the VM migrates in 4 s");
    expect(m.view(2000).next).toBe("Next: the VM migrates in 2 s");
    expect(m.view(99_000).next).toBe("Next: the VM migrates in 1 s");
    m.directorText(director({ next: { kind: "upgrade", at: 1_798_856_800_123 } }), 0);
    expect(m.view(0).next).toBe("Next: a proxy gets a new version in 2 s");
  });

  it("says a refusal, a director that cannot be reached, a failed step and a lost VM", () => {
    const m = flowing(1);
    m.directorText('{"v":1,"no":"Something else is running"}', 10);
    expect(m.view(10).next).toBe("Something else is running.");
    m.directorText(director({ last: { kind: "move", ok: false, from: "a", to: "b", took_ms: 5 } }), 20);
    expect(m.view(20).notes).toContain("The last migration failed. The VM runs on.");
    m.directorText(director({ vm: { at: "a", state: "starting", since: 5 } }), 30);
    expect(m.view(30).notes).toContain("The VM was lost. A new one is starting.");
    m.directorClosed();
    expect(m.view(40).next).toBe("The director cannot be reached. Trying again.");
    expect(m.view(40).actions.every((a) => a.disabled)).toBe(true);
  });

  it("writes an age", () => {
    expect(clock(4000)).toBe("0:04");
    expect(clock(4_821_000)).toBe("1:20:21");
  });
});

describe("the steps of a migration", () => {
  it("follow the director's beginning and end, and between them the last one's time", () => {
    const m = new MovesModel();
    const move = { kind: "move", from: "a", to: "b" };
    const since = 1_798_856_798_123;
    expect(m.view(0).play).toBeNull();
    m.directorText(director({ last: { ...move, from: "b", to: "a", ok: true, took_ms: 1000 } }), 0);
    expect(m.view(10).play).toEqual({ step: 0, from: "a", to: "b", done: true });
    // The director says that a migration is on before it stops the VM, which is still where it was.
    m.directorText(director({ now: since, step: { ...move, since }, next: null }), 800);
    expect(m.view(900).play).toEqual({ step: 0, from: "a", to: "b", done: true });
    m.directorText(director({ now: since, vm: { at: "b", state: "moving", since }, step: { ...move, since }, next: null }), 1000);
    const step = (at: number) => m.view(at).play;
    expect(step(1000)).toEqual({ step: 1, from: "a", to: "b", done: false });
    const seen = [1000, 1250, 1500, 1750, 1999, 9000].map((at) => step(at)!.step);
    expect(seen).toEqual([...seen].sort());
    expect(new Set(seen)).toEqual(new Set([1, 2, 3]));
    m.directorText(director({ vm: { at: "b", state: "running", since }, last: { ...move, ok: true, took_ms: 1000 } }), 9100);
    expect(step(9200)).toEqual({ step: 3, from: "a", to: "b", done: true });
    expect(step(13_000)).toEqual({ step: 0, from: "b", to: "a", done: true });
  });

  it("do not show a migration that is over while a proxy is killed", () => {
    const m = new MovesModel();
    const last = { kind: "move", from: "b", to: "a", ok: true, took_ms: 900 };
    m.directorText(director({ last: null }), 0);
    m.directorText(director({ last }), 100);
    expect(m.view(200).play).toMatchObject({ step: 3, to: "a" });
    m.directorText(director({ last, next: null, step: { kind: "kill", proxy: 1, since: 1 } }), 2200);
    expect(m.view(2300).play).toEqual({ step: 0, from: "a", to: "b", done: true });
  });

  it("are not known when the director goes away during one", () => {
    const m = new MovesModel();
    m.directorText(director({ vm: { at: "b", state: "moving", since: 1 }, step: { kind: "move", from: "a", to: "b", since: 1 }, next: null }), 0);
    m.directorClosed();
    expect(m.view(10).play).toBeNull();
  });

  it("are not known without the director, nor while a new VM starts", () => {
    const m = new MovesModel();
    m.directorText(director({ vm: { at: "a", state: "starting", since: 1 } }), 0);
    expect(m.view(0).play).toBeNull();
  });
});

describe("how long a migration took", () => {
  it("is what the director timed from stop to start, and not the whole step", () => {
    const m = new MovesModel();
    const last = { kind: "move", ok: true, from: "a", to: "b", took_ms: 1210 };
    const said = (more: object, at: number) => (m.directorText(director({ last, ...more }), at), m.view(at).took);
    expect(m.view(0).took).toBeNull();
    expect(said({}, 10)).toBeNull();
    expect(said({ moved_ms: 936 }, 20)).toBe("0.94 s");
  });
});

describe("the drawing", () => {
  it("begins again with a migration that began while the page was not connected", () => {
    const moving = (to: string, since: number) =>
      director({ now: since + 10, vm: { at: to, state: "moving", since: 5 }, step: { kind: "move", proxy: null, from: to === "b" ? "a" : "b", to, since } });
    const m = new MovesModel();
    m.directorOpened?.();
    m.directorText(moving("b", 100_000), 1000);
    m.directorClosed();
    m.directorText(moving("a", 119_000), 20_000);
    expect(m.view(20_010).play).toMatchObject({ step: 1, to: "a" });
  });
});

describe("the VM's public address", () => {
  const urls = (name: string) => ({ director: "wss://d.example.test/events", vm: `wss://${name}/` });
  const nobody = () => Promise.reject(new Error("asked"));

  it("is what the server's resolver says for the name, and is kept for five minutes", async () => {
    const of = urls("vm1.example.test");
    expect(await vmAddress(of, () => Promise.resolve(["203.0.113.7", "203.0.113.8"]), 0)).toBe("203.0.113.7");
    expect(await vmAddress(of, nobody, 299_999)).toBe("203.0.113.7");
    expect(await vmAddress(of, () => Promise.resolve(["203.0.113.9"]), 300_000)).toBe("203.0.113.9");
  });

  it("is the name when nobody says, which is not asked again for half a minute", async () => {
    const of = urls("vm2.example.test");
    expect(await vmAddress(of, nobody, 0)).toBe("vm2.example.test");
    expect(await vmAddress(of, () => Promise.resolve(["203.0.113.7"]), 29_999)).toBe("vm2.example.test");
    expect(await vmAddress(of, () => Promise.resolve([]), 30_000)).toBe("vm2.example.test");
    expect(await vmAddress(of, () => Promise.resolve(["203.0.113.7"]), 60_000)).toBe("203.0.113.7");
  });

  it("is the last one known while nobody says another, and a late answer counts for the next page", async () => {
    const of = urls("vm3.example.test");
    await vmAddress(of, () => Promise.resolve(["203.0.113.7"]), 0);
    expect(await vmAddress(of, nobody, 300_000)).toBe("203.0.113.7");
    let say: (all: string[]) => void = () => undefined;
    const slow = new Promise<string[]>((done) => (say = done));
    expect(await vmAddress(of, () => slow, 330_000)).toBe("203.0.113.7");
    say(["203.0.113.9"]);
    await slow;
    expect(await vmAddress(of, nobody, 330_001)).toBe("203.0.113.9");
  });

  it("keeps an address that came while an earlier question failed", async () => {
    const of = urls("vm4.example.test");
    let fail: () => void = () => undefined;
    const first = vmAddress(of, () => new Promise((_, no) => (fail = () => no(new Error("late")))), 0);
    expect(await vmAddress(of, () => Promise.resolve(["203.0.113.9"]), 1)).toBe("203.0.113.9");
    fail();
    expect(await first).toBe("203.0.113.9");
    expect(await vmAddress(of, nobody, 299_999)).toBe("203.0.113.9");
  });

  it("asks nobody about an address", async () => {
    expect(await vmAddress({ ...urls("x"), vm: "ws://127.0.0.1:2/" }, nobody)).toBe("127.0.0.1");
  });

  it("sends the traffic through no proxy until the director says which has it", () => {
    const m = new MovesModel();
    const proxies = (a: string, b: string) => [{ state: a, build: "1a2b3c4" }, { state: b, build: "5d6e7f8" }];
    const kill = { kind: "kill", proxy: 1, since: 1 };
    const bgp = () => m.view(20).proxies.map((p) => p.bgp);
    m.directorText(director({ proxies: proxies("carries", "ready") }), 0);
    expect([m.view(10).carrier, ...bgp()]).toEqual([0, "BGP, route in use", "BGP, standby route"]);
    m.directorText(director({ step: kill, next: null, proxies: proxies("starting", "ready") }), 10);
    expect([m.view(20).carrier, ...bgp()]).toEqual([null, "BGP, not in use", "BGP, standby route"]);
    expect(m.view(20).aria).toContain("The router has no route to the VM yet.");
    m.directorText(director({ step: kill, next: null, proxies: proxies("starting", "carries") }), 20);
    expect([m.view(20).carrier, ...bgp()]).toEqual([1, "BGP, not in use", "BGP, route in use"]);
  });

  it("keeps the last migration's time after a proxy step", () => {
    const m = new MovesModel();
    m.directorText(director({ last: { kind: "kill", ok: true, proxy: 1, from: null, to: null, took_ms: 400 }, moved_ms: 940 }), 0);
    expect(m.view(10).took).toBe("0.94 s");
    // Others kept the demo going while this page was away.
    m.directorClosed("hidden");
    m.directorText(director({ last: { kind: "kill", ok: true, proxy: 2, from: null, to: null, took_ms: 400 }, moved_ms: 2500 }), 90_000);
    expect(m.view(90_010).took).toBe("2.50 s");
  });
});
