// A mock of the moves demo's two sockets (docs/fleet/moves.md, "Messages"): the director at
// /moves/events and the VM at /moves/vm, with scripted states. A move holds the VM's echo back
// for `moveMs` and an upgrade or a kill for `proxyMs`, then sends what was held, as TCP would.
//
//   FLEET_MOCK_MOVES_AUTO_MS  a step starts by itself this long after the last (4000; 0: never)
//
// POST /mock/moves drives it from a test: {do}, {auto_ms}, {move_ms}, {full}, {director_down},
// {lose_vm, start_ms}, {gone: 1|2}, {new_out}, {hold_out}, {refuse: {kind: why}}, {reset}.

import { randomUUID } from "node:crypto";
import type { WebSocket } from "ws";
import type { DirectorState, MovesHost, ProxyState, StepKind } from "../core/moves.ts";

const BUILDS = ["1a2b3c4", "5d6e7f8"] as const;
/** No step starts this soon after one. */
const QUIET_MS = 2000;
/** From a step's first message to the next one. */
const LOOK_MS = 80;

interface VmClient {
  ws: WebSocket;
  conn: string;
  /** Lines that came while the VM was silent, to be returned when it answers again. */
  held: string[];
}

export class MockMoves {
  private readonly directors = new Set<WebSocket>();
  private readonly vms = new Set<VmClient>();
  private timers = new Set<ReturnType<typeof setTimeout>>();
  private statusTimer: ReturnType<typeof setInterval> | null = null;
  private autoTimer: ReturnType<typeof setTimeout> | null = null;
  private silentUntil = 0;
  private autoMs: number;
  private moveMs = 1500;
  private readonly proxyMs = 360;
  private full = false;
  private directorDown = false;
  private refused: Partial<Record<StepKind, string>> = {};
  private out = { conn: randomUUID(), from: Date.now() - 4_821_000, lines: 48_210 };
  private outHeld = false;
  private vm: DirectorState["vm"] = { at: "a", state: "running", since: Date.now() - 5 * 3600_000 };
  private proxies: { state: ProxyState; build: string | null }[] = [
    { state: "carries", build: BUILDS[0] },
    { state: "ready", build: BUILDS[1] },
  ];
  private step: DirectorState["step"] = null;
  private last: DirectorState["last"] = null;
  private next: DirectorState["next"] = null;
  private movedMs: number | null = null;
  private endedAt = 0;
  private turns = 0;

  constructor(autoMs = Number(process.env["FLEET_MOCK_MOVES_AUTO_MS"] ?? 4000)) {
    this.autoMs = autoMs;
  }

  start(): void {
    this.statusTimer = setInterval(() => {
      if (Date.now() < this.silentUntil) return;
      if (!this.outHeld) this.out.lines += 10;
      for (const c of this.vms) this.status(c);
    }, 1000);
  }

  stop(): void {
    if (this.statusTimer) clearInterval(this.statusTimer);
    if (this.autoTimer) clearTimeout(this.autoTimer);
    for (const t of this.timers) clearTimeout(t);
    for (const ws of this.directors) ws.terminate();
    for (const c of this.vms) c.ws.terminate();
  }

  connectDirector(ws: WebSocket): void {
    if (this.directorDown) return void ws.close(1013);
    this.directors.add(ws);
    ws.on("close", () => {
      this.directors.delete(ws);
      if (this.directors.size === 0) this.schedule();
    });
    ws.on("message", (data) => {
      let what: unknown;
      try {
        what = (JSON.parse(String(data)) as { do?: unknown }).do;
      } catch {
        return;
      }
      if (what !== "move" && what !== "upgrade" && what !== "kill") return;
      const no = this.no(what) ?? (this.step || Date.now() - this.endedAt < QUIET_MS ? "Something else is running" : null);
      if (no !== null) ws.send(JSON.stringify({ v: 1, no }));
      else this.run(what, "visitor");
    });
    if (this.directors.size === 1) this.schedule();
    else this.tell();
  }

  connectVm(ws: WebSocket): void {
    if (this.full) return void ws.close(1013);
    if (this.vm.state === "starting") return void ws.close(1011);
    const c: VmClient = { ws, conn: randomUUID(), held: [] };
    this.vms.add(c);
    ws.on("close", () => this.vms.delete(c));
    ws.on("message", (data) => {
      const text = String(data);
      if (Date.now() < this.silentUntil || c.held.length > 0) c.held.push(text);
      else ws.send(text);
    });
    this.status(c);
  }

  private status(c: VmClient): void {
    c.ws.send(JSON.stringify({ v: 1, conn: c.conn, out: { conn: this.out.conn, up: true, lines: this.out.lines, lost: 0, age_ms: Date.now() - this.out.from } }));
  }

  private state(): string {
    return JSON.stringify({
      v: 1,
      now: Date.now(),
      viewers: this.directors.size,
      vm: this.vm,
      hosts: { a: { up: true }, b: { up: true } },
      proxies: this.proxies,
      step: this.step,
      moved_ms: this.movedMs,
      next: this.next,
      last: this.last,
      refused: Object.fromEntries(("move upgrade kill".split(" ") as StepKind[]).map((k) => [k, this.step === null ? this.no(k) : this.refused[k]])),
    });
  }

  /** Why this cannot be done now, as the director says it. */
  private no(kind: StepKind): string | undefined {
    if (this.vm.state === "starting") return this.refused[kind] ?? "A new VM is starting";
    if (this.refused[kind] !== undefined || kind === "move") return this.refused[kind];
    const i = this.proxies.findIndex((p) => p.state === "carries");
    if (i < 0) return "No proxy has the way to the VM";
    return this.proxies[1 - i]!.state === "gone" ? `Proxy ${2 - i} is not ready` : undefined;
  }

  private tell(): void {
    const msg = this.state();
    for (const ws of this.directors) ws.send(msg);
  }

  private later(ms: number, fn: () => void): void {
    const t = setTimeout(() => {
      this.timers.delete(t);
      fn();
    }, ms);
    this.timers.add(t);
  }

  /** Announces the next step and starts it in `autoMs`: three moves, then an upgrade. */
  private schedule(): void {
    if (this.autoTimer) clearTimeout(this.autoTimer);
    this.autoTimer = null;
    this.next = null;
    if (this.autoMs > 0 && this.directors.size > 0 && this.step === null) {
      const kinds: StepKind[] = this.turns % 4 === 3 ? ["upgrade", "move"] : ["move", "upgrade"];
      const kind = kinds.find((k) => this.no(k) === undefined);
      if (kind === undefined) return this.tell();
      this.next = { kind, at: Date.now() + this.autoMs };
      this.autoTimer = setTimeout(() => {
        this.turns++;
        this.run(kind, null);
      }, this.autoMs);
    }
    this.tell();
  }

  private silence(ms: number): void {
    this.silentUntil = Date.now() + ms;
    this.later(ms, () => {
      for (const c of this.vms) {
        for (const line of c.held.splice(0)) c.ws.send(line);
        this.status(c);
      }
    });
  }

  private run(kind: StepKind, by: string | null): void {
    if (this.step !== null || this.no(kind) !== undefined) return;
    if (this.autoTimer) clearTimeout(this.autoTimer);
    this.autoTimer = null;
    this.next = null;
    const since = Date.now();
    const finish = (done: Omit<NonNullable<DirectorState["last"]>, "ok" | "took_ms">, began = since) => {
      this.step = null;
      this.last = { ...done, ok: true, took_ms: Date.now() - began, ...(by === null ? {} : { by }) };
      if (kind === "move") this.movedMs = this.last.took_ms;
      this.endedAt = Date.now();
      this.schedule();
    };
    if (kind === "move") {
      const from = this.vm.at;
      const to: MovesHost = from === "a" ? "b" : "a";
      const done = { kind, proxy: null, from, to };
      // As the director does: it says that a step is on, looks at both hosts, and then stops the VM.
      this.step = { ...done, since };
      this.tell();
      this.later(LOOK_MS, () => {
        const began = Date.now();
        this.vm = { ...this.vm, at: to, state: "moving" };
        this.silence(this.moveMs);
        this.tell();
        this.later(this.moveMs, () => {
          this.vm = { ...this.vm, state: "running" };
          finish(done, began);
        });
      });
      return;
    }
    const i = this.proxies.findIndex((p) => p.state === "carries");
    const j = 1 - i;
    const from = this.proxies[i]!.build ?? BUILDS[0];
    const to = kind === "upgrade" ? BUILDS.find((b) => b !== from)! : from;
    const done = { kind, proxy: (i + 1) as 1 | 2, from, to };
    this.step = { ...done, since };
    this.proxies[i] = { state: "starting", build: to };
    this.silence(this.proxyMs);
    this.tell();
    // For a moment the router has no route that the director knows of.
    this.later(LOOK_MS, () => {
      this.proxies[j] = { ...this.proxies[j]!, state: "carries" };
      this.tell();
    });
    this.later(this.proxyMs + 1200, () => {
      this.proxies[i] = { state: "ready", build: to };
      finish(done);
    });
  }

  /** What starts the stopped machines: the director answers again. */
  wake(): string {
    const state = this.directorDown ? "starting" : "running";
    this.directorDown = false;
    return JSON.stringify({ v: 1, state });
  }

  admin(b: Record<string, unknown>): void {
    if (b["reset"]) {
      for (const c of this.vms) for (const line of c.held.splice(0)) c.ws.send(line);
      for (const t of this.timers) clearTimeout(t);
      this.timers.clear();
      this.full = this.directorDown = false;
      this.refused = {};
      this.silentUntil = 0;
      this.step = this.last = this.movedMs = null;
      this.endedAt = 0;
      this.turns = 0;
      this.autoMs = 0;
      this.moveMs = 1500;
      this.vm = { at: "a", state: "running", since: Date.now() - 5 * 3600_000 };
      this.proxies = [
        { state: "carries", build: BUILDS[0] },
        { state: "ready", build: BUILDS[1] },
      ];
    }
    if (typeof b["move_ms"] === "number") this.moveMs = b["move_ms"];
    if (typeof b["auto_ms"] === "number") this.autoMs = b["auto_ms"];
    if (typeof b["full"] === "boolean") {
      this.full = b["full"];
      if (this.full) for (const c of this.vms) c.ws.close(1013);
    }
    if (typeof b["director_down"] === "boolean") {
      this.directorDown = b["director_down"];
      if (this.directorDown) for (const ws of this.directors) ws.close(1001);
    }
    if (typeof b["refuse"] === "object" && b["refuse"] !== null) this.refused = b["refuse"] as Partial<Record<StepKind, string>>;
    // A proxy whose machine does not answer.
    if (b["gone"] === 1 || b["gone"] === 2) this.proxies[b["gone"] - 1] = { state: "gone", build: null };
    if (b["hold_out"] !== undefined) this.outHeld = b["hold_out"] === true;
    if (b["new_out"]) this.out = { conn: randomUUID(), from: Date.now(), lines: 0 };
    if (b["lose_vm"]) {
      this.vm = { at: this.vm.at, state: "starting", since: Date.now() };
      for (const c of this.vms) c.ws.terminate();
      this.out = { conn: randomUUID(), from: Date.now(), lines: 0 };
      this.later(typeof b["start_ms"] === "number" ? b["start_ms"] : 1000, () => {
        this.vm = { ...this.vm, state: "running" };
        this.schedule();
      });
    }
    if (b["do"] === "move" || b["do"] === "upgrade" || b["do"] === "kill") this.run(b["do"], "visitor");
    else this.schedule();
  }
}
