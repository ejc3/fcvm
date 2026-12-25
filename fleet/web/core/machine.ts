// The machine panel (PROTOCOL.md, "Machine reports"): what each host that runs a mode is, and
// how busy it is now. The words and the numbers are made here; app/_wall/Machine.tsx draws them.
// Nothing is guessed: a fact the report does not carry is not shown.

import type { MachineHost, Tile } from "./protocol.ts";

export type MachineMode = "wall" | "phones" | "potato" | "windows" | "minecraft" | "pages" | "starts";

/** A reading older than this says how old it is. The agents report every 5 s. */
export const MACHINE_STALE_MS = 12_000;
/** How old a reading is shown at all: the coordinator's `fleet_core::machine::EXPIRE_MS`. */
export const MACHINE_EXPIRE_MS = 20_000;
/** CPU readings kept per host for the sparkline: five minutes of them. */
export const MACHINE_HISTORY = 60;

export interface MachineHistory {
  /** CPU percent, oldest first. */
  cpu: number[];
  /** The latest reading's time, on the coordinator's clock. */
  at: number;
}

export interface MachinesState {
  hosts: MachineHost[];
  history: Record<string, MachineHistory>;
}

export const NO_MACHINES: MachinesState = { hosts: [], history: {} };

/** The next state after a `machines` message. A host that is gone takes its history with it. */
export function machinesReceived(s: MachinesState, hosts: MachineHost[]): MachinesState {
  const history: Record<string, MachineHistory> = {};
  for (const h of hosts) {
    const was = s.history[h.key];
    const r = h.reading;
    if (r === null || (was !== undefined && r.at <= was.at)) {
      if (was !== undefined) history[h.key] = was;
      continue;
    }
    const cpu = r.cpu_pct === null ? (was?.cpu ?? []) : [...(was?.cpu ?? []), r.cpu_pct].slice(-MACHINE_HISTORY);
    history[h.key] = { cpu, at: r.at };
  }
  return { hosts, history };
}

export function gib(mib: number): string {
  const g = mib / 1024;
  return g < 10 ? `${Math.round(g * 10) / 10} GiB` : `${Math.round(g).toLocaleString("en-US")} GiB`;
}

/** Network speed in decimal units, as network speeds are quoted. */
export function byteRate(bps: number): string {
  if (bps < 1000) return `${Math.round(bps)} B/s`;
  if (bps < 1e6) return `${Math.round(bps / 1000)} KB/s`;
  if (bps < 1e9) return `${(bps / 1e6).toFixed(bps < 1e7 ? 1 : 0)} MB/s`;
  return `${(bps / 1e9).toFixed(1)} GB/s`;
}

const count = (n: number, one: string) => `${n} ${one}${n === 1 ? "" : "s"}`;

function age(ms: number): string {
  const s = Math.round(ms / 1000);
  if (s < 90) return `${s} s`;
  return `${Math.round(s / 60)} min`;
}

/** "g4dn.metal: 96 CPUs, 384 GiB, 8 Tesla T4 GPUs", with whatever of it is known. */
export function machineName(h: MachineHost): string | null {
  const parts: string[] = [];
  if (h.cpus !== null) parts.push(count(h.cpus, "CPU"));
  if (h.mem_total_mib !== null) parts.push(gib(h.mem_total_mib));
  if (h.gpus !== null && h.gpus > 0) parts.push(count(h.gpus, h.gpu_name === null ? "GPU" : `${h.gpu_name} GPU`));
  const what = parts.join(", ");
  if (h.instance_type !== null) return what === "" ? h.instance_type : `${h.instance_type}: ${what}`;
  return what === "" ? null : what;
}

export interface MachineMeter {
  key: "cpu" | "memory" | "gpu";
  label: string;
  /** 0 to 1. */
  fraction: number;
  text: string;
}

export interface MachineRow {
  key: string;
  name: string;
  /** "CPU 12%", or null with no reading to show. */
  cpu: string | null;
  meters: MachineMeter[];
  facts: { label: string; value: string }[];
  /** Set when the reading is old or gone: how old. */
  stale: string | null;
  /** CPU percent over the last few minutes, oldest first. */
  history: number[];
}

export interface MachineView {
  /** The one line always on the page. */
  line: string;
  lineCpu: string | null;
  rows: MachineRow[];
  /** The other hardware the wall uses, as far as the fleet's state says. */
  also: string[];
}

const PROCESSORS: Record<string, string> = { x86_64: "x86-64", aarch64: "Arm64" };

function row(h: MachineHost, name: string, mode: MachineMode, history: MachineHistory | undefined, now: number): MachineRow {
  // A dropped connection leaves the page its last message: a reading ends here as it does at
  // the coordinator, the facts do not.
  const r = h.reading !== null && now - h.reading.at <= MACHINE_EXPIRE_MS ? h.reading : null;
  const readAt = h.reading?.at ?? history?.at ?? null;
  const old = readAt === null ? null : Math.max(0, now - readAt);
  const stale = r === null ? (old === null ? null : `No reading for ${age(old)}`) : old !== null && old > MACHINE_STALE_MS ? `Read ${age(old)} ago` : null;
  const meters: MachineMeter[] = [];
  const facts: MachineRow["facts"] = [];
  if (r !== null) {
    if (r.cpu_pct !== null) meters.push({ key: "cpu", label: "CPU", fraction: r.cpu_pct / 100, text: `${Math.round(r.cpu_pct)}%` });
    if (r.mem_used_mib !== null && h.mem_total_mib !== null) {
      meters.push({ key: "memory", label: "Memory", fraction: r.mem_used_mib / h.mem_total_mib, text: `${gib(r.mem_used_mib)} of ${gib(h.mem_total_mib)}` });
    }
    if (r.gpu_pct !== null) meters.push({ key: "gpu", label: "GPU", fraction: r.gpu_pct / 100, text: `${Math.round(r.gpu_pct)}%` });
    if (r.load1 !== null) facts.push({ label: "Load, last minute", value: r.load1.toFixed(1) });
    if (r.net_rx_bps !== null) facts.push({ label: "Network in", value: byteRate(r.net_rx_bps) });
    if (r.net_tx_bps !== null) facts.push({ label: "Network out", value: byteRate(r.net_tx_bps) });
  }
  const vms = h.modes.find((m) => m.mode === mode)?.vms ?? null;
  if (vms !== null) facts.push({ label: "This demo's VMs here", value: vms.toLocaleString("en-US") });
  if (h.cpu_model !== null) facts.push({ label: "Processor", value: h.cpu_model });
  else if (h.arch !== null) facts.push({ label: "Processor", value: PROCESSORS[h.arch] ?? h.arch });
  if (h.kernel !== null) facts.push({ label: "Linux kernel", value: h.kernel });
  return {
    key: h.key,
    name,
    cpu: r?.cpu_pct === null || r?.cpu_pct === undefined ? null : `CPU ${Math.round(r.cpu_pct)}%`,
    meters,
    facts,
    stale,
    history: history?.cpu ?? [],
  };
}

/** The wall's other half, named only from what the state says of it. */
function otherHardware(tiles: readonly Tile[]): string[] {
  const out: string[] = [];
  const ec2 = tiles.filter((t) => t.half === "ec2" && t.vm !== null);
  if (ec2.length > 0) {
    const names = [...new Set(ec2.map((t) => t.gpu?.name).filter((n): n is string => n !== undefined && n !== ""))];
    const gpu = names.length === 1 ? ` (${names[0]})` : "";
    out.push(`${count(ec2.length, "EC2 GPU instance")}${gpu}`);
  }
  const lambda = tiles.filter((t) => t.half === "lambda" && t.vm !== null);
  if (lambda.length > 0) out.push(count(lambda.length, "AWS Lambda function"));
  return out;
}

/** The `key` of the machine that serves a page's Starts board, `host`: what `machineView` takes
 * as `serving`. Null when the hosts listed have keys and none is `host` (it drains, or lost its
 * agent, with the stream still open): no machine is named then. Undefined when none has a key,
 * from a coordinator older than `key`: every Starts machine is. */
export function boardKey(hosts: readonly { host: string; key?: string }[], host: string | null): string | null | undefined {
  if (!hosts.some((h) => h.key !== undefined)) return undefined;
  return hosts.find((h) => h.host === host)?.key ?? null;
}

/** What the page shows of the machines that run `mode`; null when the fleet has told it of none. */
export function machineView(input: { machines: MachinesState; mode: MachineMode; serving?: string | null; tiles?: readonly Tile[]; now: number }): MachineView | null {
  const { machines, mode, now } = input;
  const rows: MachineRow[] = [];
  for (const h of machines.hosts) {
    if (!h.modes.some((m) => m.mode === mode)) continue;
    // The key of the host that serves this page's board: that machine and no other.
    if (input.serving !== undefined && h.key !== input.serving) continue;
    const name = machineName(h);
    if (name === null) continue;
    rows.push(row(h, name, mode, machines.history[h.key], now));
  }
  if (rows.length === 0) return null;
  const first = rows[0]!;
  let line = first.name;
  let lineCpu = first.stale !== null && first.cpu !== null ? `${first.cpu}, ${first.stale.toLowerCase()}` : (first.cpu ?? first.stale);
  if (rows.length > 1) {
    // Several machines: each kind once, with how many of it, and the range of their CPU use.
    const kinds = new Map<string, number>();
    for (const r of rows) kinds.set(r.name, (kinds.get(r.name) ?? 0) + 1);
    const list = [...kinds].map(([name, n]) => (n > 1 ? `${n} × ${name}` : name)).join("; ");
    line = kinds.size === 1 ? `${rows.length} machines, each ${first.name}` : `${rows.length} machines: ${list}`;
    const busy = machines.hosts
      .filter((h) => rows.some((r) => r.key === h.key && r.stale === null))
      .map((h) => h.reading?.cpu_pct)
      .filter((v): v is number => v !== null && v !== undefined)
      .map(Math.round);
    lineCpu = busy.length === 0 ? null : Math.min(...busy) === Math.max(...busy) ? `CPU ${busy[0]}%` : `CPU ${Math.min(...busy)} to ${Math.max(...busy)}%`;
  }
  return { line, lineCpu, rows, also: mode === "wall" ? otherHardware(input.tiles ?? []) : [] };
}

/** The sparkline's points in a 100 by 100 box, newest at the right; "" with fewer than two readings. */
export function sparkPoints(cpu: readonly number[], slots = MACHINE_HISTORY): string {
  if (cpu.length < 2) return "";
  const step = 100 / (slots - 1);
  const from = 100 - (cpu.length - 1) * step;
  return cpu.map((v, i) => `${(from + i * step).toFixed(2)},${(100 - Math.min(100, Math.max(0, v))).toFixed(2)}`).join(" ");
}
