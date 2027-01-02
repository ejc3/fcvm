// The moves demo (`?mode=moves`, docs/fleet/moves.md): what the director's and the VM's
// WebSocket messages say, the count of the browser's own lines and the silences it measured,
// and every sentence the page shows about them. The sockets, the timer and the drawing are
// app/_wall/Moves.tsx's; time comes in as `at`, the browser's milliseconds.

export type MovesHost = "a" | "b";
export type StepKind = "move" | "upgrade" | "kill";
export type ProxyState = "carries" | "ready" | "starting" | "gone";
export type VmState = "running" | "moving" | "starting";

export interface Step {
  kind: StepKind;
  /** Proxy 1 or 2 (an upgrade or a kill). */
  proxy: 1 | 2 | null;
  /** A move's hosts, or an upgrade's builds. */
  from: string | null;
  to: string | null;
}

export interface DirectorState {
  now: number;
  vm: { at: MovesHost; state: VmState; since: number };
  hosts: Record<MovesHost, { up: boolean }>;
  /** `build` is null while the proxy's machine does not answer. */
  /** How long the last migration that worked took, also when something else came after it. */
  moved_ms: number | null;
  proxies: readonly { state: ProxyState; build: string | null }[];
  step: (Step & { since: number }) | null;
  next: { kind: StepKind; at: number } | null;
  last: (Step & { ok: boolean; took_ms: number }) | null;
  refused: Partial<Record<StepKind, string>>;
}

export type DirectorMsg = { kind: "state"; state: DirectorState } | { kind: "no"; why: string };

export interface VmStatus {
  conn: string;
  out: { conn: string; up: boolean; lines: number; lost: number; age_ms: number };
}

export type VmMsg = { kind: "line"; n: number } | { kind: "status"; status: VmStatus };

/** The two sockets' addresses, or null when either is not set: the mode is then not offered. */
export interface MovesUrls {
  director: string;
  vm: string;
  /** Starts the machines when two days without a visitor have stopped them. */
  wake?: string;
}

export function movesUrls(env: Record<string, string | undefined>): MovesUrls | null {
  const url = (v: string | undefined) => {
    const s = v?.trim() ?? "";
    return /^wss?:\/\/[^\s/?#]+/i.test(s) ? s : null;
  };
  const director = url(env["FLEET_MOVES_URL"]);
  const vm = url(env["FLEET_MOVES_VM_URL"]);
  const wake = env["FLEET_MOVES_WAKE_URL"]?.trim() ?? "";
  return director !== null && vm !== null ? { director, vm, ...(/^https?:\/\/[^\s/?#]+/i.test(wake) ? { wake } : {}) } : null;
}

// ---- parsing: anything that is not the whole message of docs/fleet/moves.md is null --------

type Obj = Record<string, unknown>;

const obj = (v: unknown): Obj | null => (typeof v === "object" && v !== null && !Array.isArray(v) ? (v as Obj) : null);
const count = (v: unknown): number | null => (typeof v === "number" && Number.isSafeInteger(v) && v >= 0 ? v : null);
const text = (v: unknown, max: number): string | null => (typeof v === "string" && v.length > 0 && v.length <= max ? v : null);
const bool = (v: unknown): boolean | null => (typeof v === "boolean" ? v : null);
const oneOf = <T extends string>(v: unknown, all: readonly T[]): T | null => (all.includes(v as T) ? (v as T) : null);

const KINDS: readonly StepKind[] = ["move", "upgrade", "kill"];

function json(raw: string): Obj | null {
  if (raw.length > 16_384) return null;
  try {
    const m = obj(JSON.parse(raw));
    return m !== null && m["v"] === 1 ? m : null;
  } catch {
    return null;
  }
}

function step(v: Obj): Step | null {
  const kind = oneOf(v["kind"], KINDS);
  if (kind === null) return null;
  const proxy = v["proxy"] === 1 || v["proxy"] === 2 ? v["proxy"] : null;
  const from = text(v["from"], 40);
  const to = text(v["to"], 40);
  if (kind === "move" ? from === null || to === null : proxy === null) return null;
  if (kind === "upgrade" && (from === null || to === null)) return null;
  return { kind, proxy: kind === "move" ? null : proxy, from, to };
}

export function parseDirector(raw: string): DirectorMsg | null {
  const m = json(raw);
  if (m === null) return null;
  if ("no" in m) {
    const why = text(m["no"], 200);
    return why === null ? null : { kind: "no", why };
  }
  const now = count(m["now"]);
  const vm = obj(m["vm"]);
  const hosts = obj(m["hosts"]);
  const proxies = m["proxies"];
  const refused = obj(m["refused"]);
  if (now === null || vm === null || hosts === null || refused === null || !Array.isArray(proxies) || proxies.length !== 2) return null;
  const at = oneOf(vm["at"], ["a", "b"] as const);
  const state = oneOf(vm["state"], ["running", "moving", "starting"] as const);
  const since = count(vm["since"]);
  const upA = bool(obj(hosts["a"])?.["up"]);
  const upB = bool(obj(hosts["b"])?.["up"]);
  if (at === null || state === null || since === null || upA === null || upB === null) return null;
  const parsed: DirectorState["proxies"][number][] = [];
  for (const p of proxies) {
    const s = oneOf(obj(p)?.["state"], ["carries", "ready", "starting", "gone"] as const);
    const build = text(obj(p)?.["build"], 40);
    if (s === null || (build === null && obj(p)?.["build"] !== null)) return null;
    parsed.push({ state: s, build });
  }
  let stepNow: DirectorState["step"] = null;
  if (m["step"] !== null) {
    const o = obj(m["step"]);
    const s = o === null ? null : step(o);
    const started = count(o?.["since"]);
    if (s === null || started === null) return null;
    stepNow = { ...s, since: started };
  }
  let next: DirectorState["next"] = null;
  if (m["next"] !== null) {
    const o = obj(m["next"]);
    const kind = oneOf(o?.["kind"], KINDS);
    const when = count(o?.["at"]);
    if (kind === null || when === null) return null;
    next = { kind, at: when };
  }
  let last: DirectorState["last"] = null;
  if (m["last"] !== null && m["last"] !== undefined) {
    const o = obj(m["last"]);
    const s = o === null ? null : step(o);
    const ok = bool(o?.["ok"]);
    const took = count(o?.["took_ms"]);
    if (s === null || ok === null || took === null) return null;
    last = { ...s, ok, took_ms: took };
  }
  const no: DirectorState["refused"] = {};
  for (const k of KINDS) {
    if (refused[k] === undefined) continue;
    const why = text(refused[k], 200);
    if (why === null) return null;
    no[k] = why;
  }
  return {
    kind: "state",
    state: { now, vm: { at, state, since }, hosts: { a: { up: upA }, b: { up: upB } }, proxies: parsed, step: stepNow, next, last, moved_ms: count(m["moved_ms"]), refused: no },
  };
}

export function parseVm(raw: string): VmMsg | null {
  if (/^(0|[1-9]\d{0,14})$/.test(raw)) return { kind: "line", n: Number(raw) };
  const m = json(raw);
  const out = obj(m?.["out"]);
  if (m === null || out === null) return null;
  const conn = text(m["conn"], 64);
  // Empty until the VM's first connection out is open.
  const outConn = out["conn"] === "" ? "" : text(out["conn"], 64);
  const up = bool(out["up"]);
  const lines = count(out["lines"]);
  const lost = count(out["lost"]);
  const age = count(out["age_ms"]);
  if (conn === null || outConn === null || up === null || lines === null || lost === null || age === null) return null;
  return { kind: "status", status: { conn, out: { conn: outConn, up, lines, lost, age_ms: age } } };
}

// ---- the browser's own end ---------------------------------------------------------------

/** Between two returned lines, longer than this is a silence. */
export const SILENCE_MS = 250;
export const SEND_EVERY_MS = 100;
/** The VM closes a connection that is 400 behind: past this many unreturned lines none is sent. */
export const MAX_OUTSTANDING = 300;
/**
 * How far outside a step's start and end a gap still counts for it. The director and the VM are
 * different servers, so a step's messages and the silence it caused reach the browser at different
 * times, and lines held up by a move can arrive after the director has said it is done. A step's
 * bar is drawn once a line has come back this long after its end: no later gap can reach it.
 */
export const STEP_SLACK_MS = 1500;
/** How long the director's socket stays open in a hidden tab: the director counts it as a viewer. */
export const HIDDEN_CLOSE_MS = 60_000;
/** Gaps are kept this long, for a step the director reports after its silence. */
const GAPS_MS = 60_000;
export const BARS = 16;

interface Line {
  openedAt: number;
  sent: number;
  /** The number expected back next. */
  next: number;
  back: number;
  lost: number;
  firstBackAt: number | null;
  lastBackAt: number | null;
  status: VmStatus | null;
}

/** One step as this browser saw it: when, and the longest gap between returned lines around it. */
interface StepWindow {
  kind: StepKind;
  /** The director's time of its beginning, by which it is told from the next one. */
  since: number;
  from: number;
  to: number | null;
  /** How the director said it ended. */
  told: DirectorState["last"];
  longest: number | null;
  /** The connection was counting from before the step until now, so `longest` is all of it. */
  whole: boolean;
  /** No later gap can change `longest`. */
  settled: boolean;
  /** The lines lost before it, and during it. */
  before: number;
  lost: number;
  /** The VM has reported since it settled, so `lost` is all of it. */
  counted: boolean;
}

interface Gap {
  from: number;
  to: number;
}

const near = (g: Gap, w: StepWindow) => g.from <= (w.to ?? Infinity) + STEP_SLACK_MS && g.to >= w.from - STEP_SLACK_MS;
const widest = (a: number | null, g: Gap) => Math.max(a ?? 0, g.to - g.from);

export interface Bar {
  kind: StepKind;
  ms: number;
}

export type Socket = "connecting" | "open" | "down";

export class MovesModel {
  director: Socket = "connecting";
  state: DirectorState | null = null;
  vm: Socket = "connecting";
  /** The code of the VM socket's last close. */
  vmCode: number | null = null;
  /** This connection, or the one that closed. */
  line: Line | null = null;
  /** The last status the VM reported, kept while no connection is open. */
  out: VmStatus["out"] | null = null;
  /** A connection to the VM was opened again, or the VM opened its own again, and its count began again. */
  private reopenedIn = false;
  /** The machines were stopped, and start for this page. */
  private waking = false;
  private reopenedOut = false;
  /** The last connection out that the VM named. */
  private outConn: string | null = null;
  private vmLost = false;
  private refusal: string | null = null;
  /** When the page heard that the VM was stopped for the migration that is on. */
  private stoppedAt = 0;
  /** When the state in hand arrived, by the browser's clock. */
  private stateAt = 0;
  private took: number | null = null;
  /** When the page heard that the VM had moved. */
  private movedAt = -Infinity;
  private windows: StepWindow[] = [];
  private gaps: Gap[] = [];
  /** The state in hand is from before the director's socket closed. */
  private stale = false;
  private tickAt: number | null = null;
  /** When this page last sent late: a gap around that may be the page's own, so it is not counted. */
  private stalledAt = -Infinity;

  vmOpened(at: number): void {
    // An attempt that the VM turned away had no lines, and does not take the notice back.
    this.reopenedIn ||= this.line !== null && this.line.back > 0;
    this.vm = "open";
    this.vmCode = null;
    // The silences of another connection.
    this.gaps = [];
    this.line = { openedAt: at, sent: 0, next: 0, back: 0, lost: 0, firstBackAt: null, lastBackAt: null, status: null };
  }

  vmClosed(code: number): void {
    this.vm = "down";
    this.vmCode = code;
    // A silence that ends with the connection is never measured.
    for (const w of this.windows) if (!w.settled) w.whole = false;
  }

  /** Called ten times a second; the line to send now, or null. */
  tick(at: number): string | null {
    if (this.tickAt !== null && at - this.tickAt > SILENCE_MS) this.stalledAt = at;
    this.tickAt = at;
    const l = this.line;
    if (this.vm !== "open" || l === null || l.sent - l.next >= MAX_OUTSTANDING) return null;
    return String(l.sent++);
  }

  vmText(raw: string, at: number): boolean {
    const m = parseVm(raw);
    const l = this.line;
    if (m === null || l === null || this.vm !== "open") return false;
    if (m.kind === "line") {
      // A number that was never sent, or came back before, counts for nothing.
      if (m.n < l.next || m.n >= l.sent) return false;
      l.lost += m.n - l.next;
      this.count();
      l.next = m.n + 1;
      l.back++;
      // The page's late tick may come after this line.
      const late = this.tickAt !== null && at - this.tickAt > SILENCE_MS;
      if (l.lastBackAt !== null && !late && this.stalledAt <= l.lastBackAt) this.gap({ from: l.lastBackAt, to: at });
      l.firstBackAt ??= at;
      l.lastBackAt = at;
      for (const w of this.windows) if (w.to !== null && at > w.to + STEP_SLACK_MS) w.settled = true;
      return true;
    }
    const s = m.status;
    if (l.status !== null && l.status.conn !== s.conn) {
      // The VM calls this a new connection: its count starts again.
      this.line = { openedAt: at, sent: l.sent, next: l.sent, back: 0, lost: 0, firstBackAt: null, lastBackAt: null, status: s };
      this.gaps = [];
      this.reopenedIn = true;
    } else {
      l.status = s;
    }
    if (s.out.conn !== "") {
      if (this.outConn !== null && this.outConn !== s.out.conn) this.reopenedOut = true;
      this.outConn = s.out.conn;
    }
    this.out = s.out;
    this.count();
    for (const w of this.windows) if (w.settled) w.counted = true;
    return true;
  }

  directorOpened(): void {
    this.director = "open";
    this.waking = false;
  }

  /** The director's socket closed (`down`), or was closed because the tab stayed hidden. */
  directorClosed(why: "down" | "hidden" = "down"): void {
    this.director = why === "down" ? "down" : "connecting";
    this.refusal = null;
    this.stale = this.state !== null;
    // A step whose end will not be heard is not measured.
    this.windows = this.windows.filter((w) => w.to !== null);
  }

  /** What starts the machines answered. */
  woken(raw: string): boolean {
    const state = json(raw)?.["state"];
    this.waking = state === "starting" && this.director !== "open";
    return state === "starting" || state === "running";
  }

  /** A command was sent: an earlier refusal no longer answers it. */
  asked(): void {
    this.refusal = null;
  }

  directorText(raw: string, at: number): boolean {
    const m = parseDirector(raw);
    if (m === null) return false;
    if (m.kind === "no") {
      this.refusal = m.why;
      return true;
    }
    const s = m.state;
    const before = this.state;
    // After a gap in the director's messages, what ended meanwhile was not watched.
    const followed = before !== null && !this.stale;
    // A director of an older bundle sends no moved_ms.
    if (s.moved_ms !== null) this.took = s.moved_ms;
    else if (s.last?.kind === "move") this.took = s.last.ok ? s.last.took_ms : null;
    let open = this.windows.find((w) => w.to === null);
    if (open !== undefined && s.step !== null && s.step.since !== open.since) {
      // The end of that one was never heard, so it is not measured.
      this.windows = this.windows.filter((w) => w !== open);
      open = undefined;
    }
    const changed = before !== null && JSON.stringify(before.last) !== JSON.stringify(s.last);
    if (s.step !== null) {
      if (open === undefined) this.addWindow(s.step.kind, s.step.since, at - Math.max(0, s.now - s.step.since), null, null);
      this.refusal = null;
    } else if (open !== undefined) {
      open.to = at;
      open.told = s.last;
    } else if (followed && changed && s.last !== null) {
      // The step began and ended between two messages.
      this.addWindow(s.last.kind, 0, at - s.last.took_ms, at, s.last);
    }
    if (changed) {
      if (s.last?.kind === "move" && s.last.ok) this.movedAt = at;
      this.refusal = null;
      this.vmLost = false;
    }
    // A director that started again knows a VM only from when it found it.
    if (followed && before.vm.since !== 0 && before.vm.since !== s.vm.since) this.vmLost = true;
    if (s.vm.state === "moving" && before?.vm.state !== "moving") this.stoppedAt = before === null && s.step !== null ? at - Math.max(0, s.now - s.step.since) : at;
    this.state = s;
    this.stale = false;
    this.stateAt = at;
    return true;
  }

  private gap(g: Gap): void {
    this.gaps = [...this.gaps.filter((x) => x.to > g.to - GAPS_MS), g];
    for (const w of this.windows) if (!w.settled && near(g, w)) w.longest = widest(w.longest, g);
  }

  private lostNow(): number {
    return (this.line?.lost ?? 0) + (this.out?.lost ?? 0);
  }

  /** Puts the lines lost by now down to the steps that they can be from. */
  private count(): void {
    for (const w of this.windows) if (!w.counted) w.lost = Math.max(w.lost, this.lostNow() - w.before);
  }

  private addWindow(kind: StepKind, since: number, from: number, to: number | null, told: DirectorState["last"]): void {
    const first = this.line?.firstBackAt ?? null;
    const w: StepWindow = { kind, since, from, to, told, longest: null, whole: this.vm === "open" && first !== null && first <= from, settled: false, before: this.lostNow(), lost: 0, counted: false };
    for (const g of this.gaps) if (near(g, w)) w.longest = widest(w.longest, g);
    this.windows = [...this.windows, w].slice(-BARS * 2);
  }

  /** This browser's longest silence around each finished step, oldest first. */
  bars(): Bar[] {
    return this.windows.flatMap((w) => (w.settled && w.whole && w.longest !== null ? [{ kind: w.kind, ms: w.longest }] : [])).slice(-BARS);
  }

  view(at: number): MovesView {
    const s = this.state;
    const l = this.line;
    const open = this.vm === "open";
    const silent = !open || l === null || l.lastBackAt === null || at - l.lastBackAt > SILENCE_MS;
    const moving = s?.vm.state === "moving";
    const running = s?.step ?? null;
    const proxies = [0, 1].map((i): ProxyView => {
      const p = s?.proxies[i];
      const mine = running?.proxy === i + 1 ? running.kind : null;
      return {
        label: `Proxy ${i + 1}`,
        state:
          p === undefined
            ? "not known yet"
            : p.state === "carries"
              ? "carries the traffic"
              : p.state === "ready"
                ? "ready to take over"
                : p.state === "gone"
                  ? "gone"
                  : mine === "kill"
                    ? "restarting"
                    : mine === "upgrade"
                      ? "upgrading"
                      : "starting",
        // By the route that the router uses. The director reads no MED, so the page names none.
        bgp: p === undefined ? "BGP" : p.state === "carries" ? "BGP, route in use" : p.state === "ready" ? "BGP, standby route" : "BGP, not in use",
        build: p && p.build !== null ? `build ${p.build}` : "",
        on: p?.state === "carries",
        off: p?.state === "starting" || p?.state === "gone",
      };
    });
    const carries = s === null ? -1 : s.proxies.findIndex((p) => p.state === "carries");
    const carrier = carries < 0 ? null : carries;
    const actions = (["move", "upgrade", "kill"] as const).map((kind) => ({
      kind,
      disabled: this.director !== "open" || s === null || running !== null || s.refused[kind] !== undefined,
    }));

    let next: string;
    if (this.waking) next = "Nobody was here for two days, so the hosts were stopped. They are starting, which takes a minute or two.";
    else if (this.director === "down") next = "The director cannot be reached. Trying again.";
    else if (s === null || this.stale) next = "Connecting to the director.";
    else if (this.refusal !== null) next = sentence(this.refusal);
    else if (running !== null) next = stepSentence(running);
    else if (s.next !== null) {
      // The director's clock, read against this browser's at the message that carried it.
      const left = Math.max(1, Math.ceil((s.next.at - s.now - (at - this.stateAt)) / 1000));
      next = `Next: ${NEXT[s.next.kind]} in ${left} s`;
    } else next = "Nothing migrates by itself now.";

    const notes: string[] = [];
    if (s?.vm.state === "starting" && s.refused.move !== undefined) notes.push(sentence(s.refused.move));
    if (this.vmLost) notes.push(s?.vm.state === "starting" ? "The VM was lost. A new one is starting." : "The VM was lost and a new one started.");
    else if (s?.vm.state === "starting") notes.push("A new VM is starting.");
    if (s !== null && this.director === "open") {
      for (const why of new Set(Object.values(s.refused))) notes.push(sentence(why));
    }
    if (s !== null && s.last !== null && !s.last.ok) notes.push(s.vm.state === "running" ? `The last ${NOUN[s.last.kind]} failed. The VM runs on.` : `The last ${NOUN[s.last.kind]} failed.`);

    const inNote = !open
      ? this.vmCode === 1013
        ? "The VM is full. Trying again."
        : this.vmCode === 1008
          ? "The VM closed the connection: too many lines. Opening another."
          : this.vm === "down"
            ? "The connection to the VM closed. Opening another."
            : "Connecting to the VM."
      : `lines echoed, ${l!.lost.toLocaleString("en-US")} lost. Open for ${clock(at - l!.openedAt)}.${this.reopenedIn ? " A new connection: the count started again." : ""}`;

    const o = this.out;
    const outNote =
      o === null
        ? "Nothing from the VM yet."
        : `${o.up ? "" : "The connection to the server is down. "}lines echoed, ${o.lost.toLocaleString("en-US")} lost. ${
            open ? `Open for ${clock(o.age_ms)}.` : "As last reported."
          }${this.reopenedOut ? " A new connection was opened: the count started again." : ""}`;

    return {
      proxies,
      carrier,
      // A VM that is starting is on neither machine yet.
      vmAt: s === null || s.vm.state === "starting" ? null : s.vm.at,
      moving,
      hosts: s === null ? null : { a: s.hosts.a.up, b: s.hosts.b.up },
      inWaiting: silent || moving,
      outWaiting: o === null || !o.up || !open || moving,
      actions,
      next,
      // One at a time, the most pressing: its room is kept, so nothing below it moves.
      notes: notes.slice(0, 1),
      inCount: (l?.back ?? 0).toLocaleString("en-US"),
      inNote,
      outCount: o === null ? "none yet" : o.lines.toLocaleString("en-US"),
      outNote,
      bars: this.bars(),
      lastText: this.lastText(),
      took: this.took === null ? null : seconds(this.took),
      play: this.play(at),
      aria: describe(s, carrier),
    };
  }

  /** Which step of a migration is on. The director says when one begins and ends; between, its parts are reckoned. */
  private play(at: number): Play | null {
    const s = this.state;
    if (s === null || s.vm.state === "starting") return null;
    const here = s.vm.at;
    if (s.step?.kind === "move") {
      // Without the director nobody knows how far it is.
      if (this.stale) return null;
      const to: MovesHost = s.step.to === "b" ? "b" : "a";
      // It looks at both hosts first, and the VM runs on.
      if (s.vm.state !== "moving") return { step: 0, from: otherHost(to), to, done: true };
      const part = (at - this.stoppedAt) / (this.took ?? USUAL_MS);
      return { step: part < SAVED ? 1 : part < SENT ? 2 : 3, from: otherHost(to), to, done: false };
    }
    const last = s.step === null && s.last?.kind === "move" && s.last.ok && s.last.to === here && at - this.movedAt < LINGER_MS;
    return last ? { step: 3, from: otherHost(here), to: here, done: true } : { step: 0, from: here, to: otherHost(here), done: true };
  }

  private lastText(): string {
    // The latest step that can be spoken of: measured, or a proxy step whose silence cannot be.
    const seen = this.windows.filter((w) => w.told?.ok === true && (w.whole ? w.settled && w.longest !== null : w.kind !== "move")).at(-1);
    // Before any step was watched, the director's word for a proxy step.
    const last = seen?.told ?? (this.windows.length === 0 ? (this.state?.last ?? null) : null);
    const measured = seen?.whole ? seen.longest : null;
    const lost = seen?.lost ?? 0;
    const kept = lost === 0 ? "No line was lost." : `${lost.toLocaleString("en-US")} lines were lost.`;
    const waiting = "Waiting to see a migration.";
    if (last === null || !last.ok) return waiting;
    const silence = measured === null ? "" : ` A gap of ${seconds(measured)}. ${kept}`;
    if (last.kind === "upgrade") return `Proxy ${last.proxy}: ${last.from} to ${last.to}.${silence}`;
    if (last.kind === "kill") return `Proxy ${last.proxy}: killed and started again.${silence}`;
    return measured === null ? waiting : `The last migration: a gap of ${seconds(measured)}. ${kept}`;
  }
}

export interface ProxyView {
  label: string;
  state: string;
  /** Its BGP route to the VM, as the router that chooses between the two sees it. */
  bgp: string;
  build: string;
  on: boolean;
  off: boolean;
}

/** A migration's step as the page tells it: it runs, it is stopped and saved, the changes go over, it starts there. */
export interface Play {
  step: 0 | 1 | 2 | 3;
  from: MovesHost;
  to: MovesHost;
  /** Whether the director has said that the VM runs where this has it. */
  done: boolean;
}

export const otherHost = (h: MovesHost): MovesHost => (h === "a" ? "b" : "a");

/** The parts of a migration's time after which the VM is saved and the changes are sent, timed in eight of fleet/moves/lab.py's. */
const SAVED = 0.4;
const SENT = 0.57;
/** Until one has been timed. */
const USUAL_MS = 950;
/** The last step stays lit, to be read. */
const LINGER_MS = 2500;

export interface MovesView {
  proxies: ProxyView[];
  /** The proxy that the router sends to, as its index, or null while it has none. */
  carrier: number | null;
  vmAt: MovesHost | null;
  moving: boolean;
  hosts: Record<MovesHost, boolean> | null;
  inWaiting: boolean;
  outWaiting: boolean;
  actions: { kind: StepKind; disabled: boolean }[];
  /** What comes next, or why nothing can be said about it. */
  next: string;
  notes: string[];
  inCount: string;
  inNote: string;
  outCount: string;
  outNote: string;
  bars: Bar[];
  lastText: string;
  /** How long the last migration took, from stopping the VM to seeing it run, once one is known. */
  took: string | null;
  play: Play | null;
  aria: string;
}

const NEXT: Record<StepKind, string> = { move: "the VM migrates", upgrade: "a proxy gets a new version", kill: "a proxy is killed" };
const NOUN: Record<StepKind, string> = { move: "migration", upgrade: "upgrade", kill: "kill" };

const hostName = (h: string | null) => (h ?? "").toUpperCase();

function stepSentence(s: Step): string {
  if (s.kind === "move") return `The VM is migrating from host ${hostName(s.from)} to ${hostName(s.to)}.`;
  if (s.kind === "kill") return `Proxy ${s.proxy} was killed and is starting again.`;
  return `Proxy ${s.proxy} is getting a new version.`;
}

const sentence = (s: string) => (/[.!?]$/.test(s) ? s : `${s}.`);

export const seconds = (ms: number) => `${(ms / 1000).toFixed(2)} s`;

export function clock(ms: number): string {
  const q = Math.max(0, Math.floor(ms / 1000));
  const two = (n: number) => String(n).padStart(2, "0");
  return q < 3600 ? `${Math.floor(q / 60)}:${two(q % 60)}` : `${Math.floor(q / 3600)}:${two(Math.floor(q / 60) % 60)}:${two(q % 60)}`;
}

function describe(s: DirectorState | null, carrier: number | null): string {
  const what = "Your browser and a server on the internet, each connected through a proxy to the VM, which is on one of two hosts.";
  if (s === null) return what;
  const where = s.vm.state === "starting" ? "starting" : s.vm.state === "moving" ? `migrating to host ${hostName(s.vm.at)}` : `on host ${hostName(s.vm.at)}`;
  return `${what} ${carrier === null ? "The router has no route to the VM yet." : `Proxy ${carrier + 1} carries the traffic.`} The VM is ${where}.`;
}

/** Whether this is an IPv4 address and not a name. */
export const isAddress = (s: string): boolean => /^[\d.]+$/.test(s);
