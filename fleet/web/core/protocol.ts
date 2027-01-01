// Wire types for the coordinator's /live socket and the renderer's frame socket,
// and parsers that refuse anything that does not match. The coordinator and the
// renderer are the authority on these shapes (fleet/PROTOCOL.md); this file is the
// browser's reading of them. core/test/contract.test.ts parses the coordinator's own
// snapshot states (#1146, fleet/core/tests/vectors) with it.

/** A side of the image: fcvm's GPUs on the left, AWS's on the right. */
export type Half = "fcvm" | "ec2";

/**
 * What a tile runs on: an fcvm VM, an EC2 instance, or a Lambda execution environment. The
 * AWS half holds both its EC2 tiles and its Lambda tiles, each timed apart in a race.
 */
export type Backing = Half | "lambda";

/** The side of the image a tile of that backing is on. */
export function sideOf(b: Backing): Half {
  return b === "fcvm" ? "fcvm" : "ec2";
}

/** A rectangle of the whole image, in fractions of its width and height (0..1). */
export interface Rect {
  x: number;
  y: number;
  w: number;
  h: number;
}

/** Timings of a tile's last relaunch, in Unix milliseconds. */
export interface LastRelaunch {
  clicked_at: number;
  first_frame_at: number | null;
  /** Milliseconds spent in each phase, in the order the phases ran. */
  phases: Record<string, number>;
}

export interface GpuInfo {
  name: string;
  temp_c: number | null;
  power_w: number | null;
  util_pct: number | null;
  /** GPU memory in use and its size, in MB, when the renderer reports them. */
  mem_used_mb: number | null;
  mem_total_mb: number | null;
  /** Unix ms the readings were taken, when the coordinator says; null from one that does not. */
  at: number | null;
}

/** A phone VM's CPU use (percent of its vCPUs), read on its host; `at` is the coordinator's receipt time. */
export interface VmStats {
  cpu_pct: number;
  vcpus: number;
  at: number | null;
}

/** Why a tile is not running when that is a fault: `relaunch_failed` (the VM did not come back; the agent retries at `retry_at`). */
export interface Failure {
  kind: string;
  message: string;
  retry_at: number | null;
}

export interface Tile {
  /** The tile's place, as the coordinator names it (`fcvm:3`, `ec2:2`, `lambda:1`). */
  id: string;
  /** What it runs on, the coordinator's `half`. */
  half: Backing;
  /** The side of the image it is on (`sideOf(half)`), the page's reading. */
  side: Half;
  rect: Rect;
  phase: string;
  /** The slot behind the place (`slot-3`, `ec2-2`), when the coordinator names one. */
  slot: string | null;
  /** The VM's name (`fleet-slot-3`), when it has one. */
  vm: string | null;
  /** How many times this slot has been started. */
  generation: number | null;
  /** The renderer's own frames per second, when reported. */
  fps: number | null;
  error: string | null;
  failure: Failure | null;
  /**
   * The renderer's frame socket over IPv6 (`wss://<label>.<zone>/frames`). Null while the
   * tile has no renderer to connect to, and until the coordinator has published its DNS.
   */
  frame_url: string | null;
  /** The same renderer over IPv4 (`wss://<label>-v4.<zone>[:port]/frames`), null alike. */
  frame_url_v4: string | null;
  gpu: GpuInfo | null;
  /** The phone VM's CPU use; null from a coordinator or agent that does not report them. */
  vm_stats: VmStats | null;
  host: string | null;
  /** Where the tile runs, worded for a viewer (`EC2 in us-east-1`); null until the slot reports it. */
  place: string | null;
  last_relaunch: LastRelaunch | null;
  /**
   * Lent to a visitor as their own GPU until this time; it sits out races meanwhile. A phone
   * also names the borrow: its `session` (what `phone_action` and `release_phone` pass back as
   * `claim`), the `viewer` holding it and when it was taken.
   */
  borrowed: { until: number; session?: string; viewer?: string; since?: number } | null;
}

/** A phone: a Tile with the take-over actions it accepts (those its host carries out). */
export interface PhoneTile extends Tile {
  actions: string[];
  /**
   * The app in front, as the actions the coordinator accepted for the phone's current launch
   * leave it: Robot Park (`app`) or the web browser. Taps reach a phone only while it is `app`.
   * Null from a coordinator that does not say.
   */
  front: "app" | "browser" | null;
}

export interface CameraKey {
  /** Scene seconds since scene.epoch_unix_ms. */
  t: number;
  /** The intent that produced this key, when one did. */
  intent?: string;
  /** `pos`, `look` ([x, altitude, z] km), `fov_deg`, or a mock's own fields. */
  [field: string]: number | string | number[] | undefined;
}

export interface Word {
  text: string;
}

export interface Light {
  /** Where the coordinator placed it in the world; the page only counts lights. */
  pos: unknown;
  /** A CSS colour, from a string or linear RGB in 0..1. */
  color: string;
}

export interface Scene {
  epoch_unix_ms: number;
  camera: CameraKey[];
  /** Fraction of the day, 0..1 (0.25 sunrise, 0.5 noon, 0.75 sunset). */
  time_of_day: number;
  words: Word[];
  lights: Light[];
}

export interface RelaunchAll {
  started_at: number;
  /** The viewer that pressed restart, or `schedule` for the owner's cadence. */
  by: string;
  fcvm_done_at: number | null;
  ec2_done_at: number | null;
  /** Tiles still to reach their first frame. */
  fcvm_pending: number | null;
  ec2_pending: number | null;
  /** GPUs restarted in each half. */
  fcvm_gpus: number | null;
  ec2_gpus: number | null;
  /** Time the EC2 half has waited for spot capacity so far, not counted in its time. */
  ec2_capacity_wait_ms: number;
  /** When the EC2 half's current wait for capacity began, or null. */
  ec2_waiting_since: number | null;
  /** Each half's measured time once it is back (the coordinator's, capacity waits excluded per tile), or null. */
  fcvm_ms: number | null;
  ec2_ms: number | null;
  /**
   * The AWS half's Lambda tiles, timed apart from its EC2 tiles, in the same shape; all null
   * (the wait 0) in a race without Lambda tiles. The capacity wait is a GPU instance Lambda
   * had to launch, kept out of `lambda_ms` as EC2's spot wait is out of `ec2_ms`.
   */
  lambda_done_at?: number | null;
  lambda_pending?: number | null;
  lambda_gpus?: number | null;
  lambda_capacity_wait_ms?: number;
  lambda_waiting_since?: number | null;
  lambda_ms?: number | null;
}

/** One half's measured restart times. Every number is the coordinator's. */
export interface HalfScore {
  /** Median click-to-last-first-frame over the races kept, capacity waits excluded. */
  median_ms: number;
  /** The last race's time, capacity wait excluded. */
  last_ms: number;
  /** Races the median is over. */
  races: number;
  /** GPUs the last race restarted in this half. */
  measured_on: number;
  /** How long the last race waited for spot capacity (EC2), not counted above. */
  last_capacity_wait_ms: number;
}

export interface Scoreboard {
  fcvm: HalfScore | null;
  ec2: HalfScore | null;
  /** The Lambda tiles' own row; null (or absent) until a race with Lambda tiles has timed them. */
  lambda?: HalfScore | null;
}

/** A stop the open vote is among, with its votes. */
export interface NudgeTarget {
  id: string;
  label: string;
  votes: number;
  /** When the camera gets there if it wins the open vote. */
  arrive_at: number | null;
}

/**
 * The directed camera. The vote is always open, for the first hold not yet decided: `next`
 * while it is null, else the hold after it.
 */
export interface Nudges {
  targets: NudgeTarget[];
  /** The target the camera holds on now, or null while it flies, and its label. */
  holding: string | null;
  holding_label: string | null;
  /** When the camera leaves for the next hold. */
  next_hold_at: number | null;
  /** The next hold once decided, its label, and when the camera gets there. */
  next: string | null;
  next_label: string | null;
  arrive_next_at: number | null;
  /** The target that wins if the open vote closed now. */
  leading: string | null;
  /** When the open vote opened and when it closes. */
  opened_at: number | null;
  closes_at: number | null;
}

export interface Host {
  name: string;
  draining: boolean;
}

/** The steps a host goes through when the fleet wakes, in order. */
export const WAKE_PHASES = ["instance_pending", "booted", "store_ready", "agent_connected", "tiles_rendering"] as const;

/** One host's progress through a wake: each phase it has reached, with when. */
export interface HostWake {
  host: string;
  phases: { phase: string; at: number }[];
}

/**
 * The fleet scales to zero with no viewers, or with no new viewer for an hour, and wakes when
 * one arrives or a connected page asks (`fleet.power`).
 */
export interface Power {
  state: "asleep" | "waking" | "awake";
  asleep_since: number | null;
  woke_at: number | null;
  /** The last arrival: a new viewer connection or a page's `wake`. */
  last_arrival_at: number | null;
  /** When the fleet sleeps if nobody new arrives first; null when it does not. */
  sleep_without_arrival_at: number | null;
  hosts: HostWake[];
  /** The last completed wake: when it began, when every GPU was rendering, how many GPUs. */
  last_wake: Wake | null;
  /** The last completed wakes, oldest first (the coordinator keeps 20). */
  wakes: Wake[];
  /** `budget` while the day's spend ceiling holds the fleet asleep until 00:00 UTC, `warm` while a warm window holds it awake (the page shows it as any awake fleet); else null. */
  reason?: string | null;
}

export interface Wake {
  started_at: number;
  awake_at: number;
  gpus: number;
}

/** One half of a finished or running race, as `races[]` keeps it. */
export interface RaceHalf {
  done_at: number | null;
  /** Click to the half's last first frame, capacity waits excluded. */
  time_ms: number | null;
  capacity_wait_ms: number;
}

/** A race the coordinator kept (`races`, the last 10). */
export interface RaceRecord {
  id: number;
  started_at: number;
  by: string;
  fcvm: RaceHalf | null;
  ec2: RaceHalf | null;
  lambda?: RaceHalf | null;
}

function parseWake(v: unknown, where: string): Wake | null {
  if (!isObj(v)) return null;
  return { started_at: num(v, "started_at", where), awake_at: num(v, "awake_at", where), gpus: num(v, "gpus", where) };
}

function parseRaceHalf(v: unknown, where: string): RaceHalf | null {
  if (!isObj(v)) return null;
  return {
    done_at: numOrNull(v, "done_at", where),
    time_ms: numOrNull(v, "time_ms", where),
    capacity_wait_ms: numOrNull(v, "capacity_wait_ms", where) ?? 0,
  };
}

function parseRaces(v: unknown): RaceRecord[] {
  if (!Array.isArray(v)) return [];
  return v.flatMap((r, i) => {
    const where = `races[${i}]`;
    if (!isObj(r)) return [];
    return [
      {
        id: num(r, "id", where),
        started_at: num(r, "started_at", where),
        by: strOrNull(r, "by", where) ?? "",
        fcvm: parseRaceHalf(r["fcvm"], `${where}.fcvm`),
        ec2: parseRaceHalf(r["ec2"], `${where}.ec2`),
        lambda: parseRaceHalf(r["lambda"], `${where}.lambda`),
      },
    ];
  });
}

function parsePower(v: unknown): Power {
  // A coordinator that does not scale to zero sends nothing: always awake.
  if (!isObj(v)) return { state: "awake", asleep_since: null, woke_at: null, last_arrival_at: null, sleep_without_arrival_at: null, hosts: [], last_wake: null, wakes: [] };
  const w = "fleet.power";
  const state = str(v, "state", w);
  if (state !== "asleep" && state !== "waking" && state !== "awake") throw new ProtocolError(`${w}.state is ${state}`);
  const lw = v["last_wake"];
  return {
    state,
    asleep_since: numOrNull(v, "asleep_since", w),
    woke_at: numOrNull(v, "woke_at", w),
    last_arrival_at: numOrNull(v, "last_arrival_at", w),
    sleep_without_arrival_at: numOrNull(v, "sleep_without_arrival_at", w),
    hosts: arr(v, "hosts", w).flatMap((h) =>
      isObj(h) && typeof h["host"] === "string"
        ? [
            {
              host: h["host"],
              phases: arr(h, "phases", `${w}.hosts`).flatMap((p) =>
                isObj(p) && typeof p["phase"] === "string" && typeof p["at"] === "number" ? [{ phase: p["phase"], at: p["at"] }] : [],
              ),
            },
          ]
        : [],
    ),
    last_wake: parseWake(lw, `${w}.last_wake`),
    wakes: arr(v, "wakes", w).flatMap((x, i) => {
      const wk = parseWake(x, `${w}.wakes[${i}]`);
      return wk ? [wk] : [];
    }),
    reason: strOrNull(v, "reason", w),
  };
}

/** Wall GPUs lent to visitors: at most `cap` at once; the next comes back at `next_return_at`. */
export interface Borrow {
  cap: number;
  lent: number;
  next_return_at: number | null;
}

/** Running totals the coordinator keeps: GPU VMs restored, the last hour's, GPU memory scrubs agents reported. */
export interface Counters {
  restores: number;
  restores_last_hour: number;
  scrubs: number;
}

/**
 * What is wrong beyond one tile: `host_reclaimed` (a spot notice, or the host's agent
 * went away; its tiles have already left the tiling), `coordinator_degraded`,
 * `gpu_quarantined`, `host_replacing` (a GPU of the host left the PCIe link, and another
 * host takes its place). Each carries what its kind names; the page reads these.
 */
export interface FleetFailure {
  kind: string;
  host: string | null;
  since: number | null;
  /** `gpu_quarantined`: the GPU's PCI address and the error that took it out.
   * `host_replacing` has the address alone, and names the host being replaced or, once that
   * one is kept, the replacement that leaves. */
  sbdf: string | null;
  error: string | null;
}

export interface Action {
  at: number;
  /** The viewer id of the connection that acted (`schedule` for the owner's cadence). */
  viewer: string | null;
  /** The intent's id. */
  id: string | null;
  name: string;
  /** The intent's arguments, when the coordinator includes them. */
  args: Record<string, unknown> | null;
  /** The coordinator's own one-line summary. */
  summary: string | null;
  outcome: string | null;
}

/** A region one aggregator serves: its tiles joined at one t, in the renderer's frame protocol. */
export interface Aggregate {
  id: string;
  half: Half;
  host: string | null;
  rect: Rect;
  /** The host's aggregator over IPv6, and over IPv4: null while it is not serving browsers. */
  frame_url: string | null;
  frame_url_v4: string | null;
  tiles: string[];
}

/**
 * Which tiling of the image this is: a new generation each time GPUs join or leave
 * and the image is re-tiled, and the frame number (on the renderers' t = k/30 grid)
 * from which the renderers draw the new rectangles. Frames before it are drawn with
 * the old ones.
 */
export interface Layout {
  generation: number;
  from_frame: number;
  /** The AWS half's rectangle; absent when the coordinator gives that half none. */
  ec2?: Rect;
}

/** Renderer frames per second: frame k is drawn at t = k / FRAME_RATE. */
export const FRAME_RATE = 30;

/**
 * Phones mode (PROTOCOL.md, "Phones mode"): phones laid out in an image of their own, never
 * part of the wall. A phone is a Tile, with the borrow named in `borrowed`.
 */
export interface Phones {
  /** Width over height of the phones' image: one row of up to six phones, then rows of equal length. */
  image_aspect: number;
  /** How long a borrow lasts, seconds. */
  claim_secs: number;
  borrow: Borrow;
  /** Zoomed out for every viewer: the phones show their app's own interface, apart in bezels. */
  zoomed_out: boolean;
  /** Unix ms at which the current zoom state took effect, or null before the first change. */
  zoom_at: number | null;
  tiles: PhoneTile[];
}

/** A Windows sandbox: a Tile with the take-over actions it accepts (those its host carries out, and `reset`). */
export interface WindowTile extends Tile {
  actions: string[];
}

/** The gold snapshot every sandbox is cloned from. */
export type WindowsGold = "building" | "ready" | "failed";

/** The Windows image behind the sandboxes (PROTOCOL.md, "Windows mode": `image`). */
export interface WindowsImage {
  id: string;
  edition: string;
  build: string;
  installed_at: string;
  eval_expires: string;
  /** Whole days since the installation. */
  age_days: number;
  /** From 150 days after the installation. */
  warning: string | null;
  /** Set once the agent refuses to start sandboxes from this image. */
  refused: string | null;
  gold: WindowsGold;
  /** Why the gold snapshot failed. */
  gold_error: string | null;
}

/** The last committed reset of every sandbox. */
export interface WindowsResetAll {
  clicked_at: number;
  /** `viewer:<id>`, or whatever else the coordinator names. */
  by: string;
  sandboxes: number;
}

/**
 * Windows mode (PROTOCOL.md, "Windows mode"): disposable Windows sandboxes laid out in an image
 * of their own, never part of the wall. A sandbox is a Tile, with the borrow named in `borrowed`.
 */
export interface Windows {
  /** The line every tile and the take-over panel show. */
  label: string;
  /** Width over height of the sandboxes' image: one row of up to four, then rows of equal length. */
  image_aspect: number;
  /** How long a borrow lasts, seconds. */
  claim_secs: number;
  borrow: Borrow;
  image: WindowsImage | null;
  last_reset_all: WindowsResetAll | null;
  tiles: WindowTile[];
}

/** A Minecraft server: a Tile with the address Java Edition players join and the server it was copied from. */
export interface MinecraftTile extends Tile {
  /** The host name Java Edition players connect to (port 25565); null when the view socket is not `wss://` on a DNS name. */
  join: string | null;
  /** The slot whose running server the current launch is a copy of; null for a launch from the gold snapshot. */
  forked_from: string | null;
}

/** The last committed reset of every server. */
export interface MinecraftResetAll {
  clicked_at: number;
  /** `viewer:<id>`, or whatever else the coordinator names. */
  by: string;
  servers: number;
  /** How many of those servers are back from this reset; absent from a coordinator that does not count them. */
  back?: number;
  /** The click to the last of them back, ms; null while none is. */
  took_ms?: number | null;
}

/** The last fork that reached `running`, with the agent's times. */
export interface MinecraftFork {
  from: string;
  to: string;
  clicked_at: number;
  by: string;
  first_chunk_at: number | null;
  /** The source's `fcvm snapshot create`. */
  snapshot_ms: number | null;
  /** The copy's `fcvm snapshot run` until its view answered. */
  restore_ms: number | null;
  /** The click to the copy's first chunk. */
  total_ms: number | null;
}

/**
 * Minecraft mode (PROTOCOL.md, "Minecraft mode"): Pumpkin servers, one per VM, laid out in an
 * image of their own (square tiles: one row of up to four, then rows of equal length), never
 * part of the wall.
 */
export interface Minecraft {
  /** The server's name and version, as the first host says (`Pumpkin 3ea7d281 (Java Edition 26.3)`). */
  server: string | null;
  image_aspect: number;
  claim_secs: number;
  borrow: Borrow;
  last_reset_all: MinecraftResetAll | null;
  last_fork: MinecraftFork | null;
  /** Every server of a small fleet; of a large one, the first 16 and every lent one. */
  tiles: MinecraftTile[];
  /** With more servers than are listed as tiles: every server, by host (PROTOCOL.md, "Many servers"). */
  field: MinecraftField | null;
}

/** One host's servers, in the order of its status rows. */
export interface MinecraftFieldHost {
  /** `minecraft_status.host`. */
  key: string;
  /** The servers' numbers (`mc-<n>`). */
  servers: number[];
  /** Each one's view URL, and its IPv4 one; null for a server with none now. */
  frames: (string | null)[];
  frames_v4: (string | null)[];
}

export interface MinecraftField {
  servers: number;
  hosts: MinecraftFieldHost[];
}

/**
 * A host's Minecraft servers as its agent last read them (PROTOCOL.md, "Many servers"): sent
 * about once a second to a page whose `visibility` said `minecraft`. `rows` is base64, 8 bytes a
 * server (core/minecraft-field.ts reads them).
 */
export interface MinecraftStatusMsg {
  type: "minecraft_status";
  host: string;
  /** The coordinator's clock when the report reached it; null from a coordinator that does not say. */
  received_at: number | null;
  t: number;
  rows: string;
  cpus: number | null;
  busy: number | null;
  mem_total_mib: number | null;
  mem_used_mib: number | null;
}

/** One mode's running VMs on a host; null for pages and Starts mode, which the state does not count. */
export interface MachineModeVms {
  mode: string;
  vms: number | null;
}

/** A host's latest reading; `at` is the coordinator's clock when it came. */
export interface MachineReading {
  at: number;
  cpu_pct: number | null;
  mem_used_mib: number | null;
  load1: number | null;
  net_rx_bps: number | null;
  net_tx_bps: number | null;
  gpu_pct: number | null;
}

/** A host the fleet runs on (PROTOCOL.md, "Machine reports"). `key` names no machine. */
export interface MachineHost {
  key: string;
  modes: MachineModeVms[];
  instance_type: string | null;
  cpu_model: string | null;
  cpus: number | null;
  mem_total_mib: number | null;
  arch: string | null;
  gpus: number | null;
  gpu_name: string | null;
  kernel: string | null;
  /** Null once the host's last report is over 20 s old. */
  reading: MachineReading | null;
}

export interface MachinesMsg {
  type: "machines";
  at: number;
  hosts: MachineHost[];
}

/**
 * Potato mode (PROTOCOL.md, "Potato mode"; fleet/core/src/potato.rs, `PotatoView`): a ladder of
 * rings of CPU-only player VMs passing a ball. Absent until a host has run players.
 */
export interface PotatoFlight {
  from: number;
  to: number;
  /** When `from` threw (the host's Unix ms). */
  at: number;
}

export interface PotatoRound {
  id: number;
  size: number;
  /** The players, in the order the ball goes round. */
  ring: number[];
  started_at: number;
  /** The latest catch, or null before the first. */
  seq: number | null;
  lap: number;
  /** The hold the ball carries now, and the hold the round started at. */
  hold_ms: number;
  start_hold_ms: number;
  min_hold_ms: number;
  /** How long a thrower keeps trying a catcher that does not accept. */
  flight_ms: number;
  /** A viewers' cap on the hold (`potato_faster`), or null. */
  pace_ms: number | null;
  /** (size - 1) holds: the time a player has between its throw and its next catch. */
  turnaround_ms: number;
  holder: number | null;
  last_catch_at: number | null;
  /** The ball in the air, or null once caught. */
  flight: PotatoFlight | null;
  /** The shortest hold of a lap this round completed. */
  best_lap_hold_ms: number | null;
  /**
   * What the coordinator and the host agent measure for the density page. Every one is null or
   * empty when the coordinator or the agent does not send it, and the page then draws nothing for
   * it (fleet POTATO-FIELDS): catches per second over the last lap, the best of the round,
   * the completed laps, and the agent's CPU counts.
   */
  pace: number | null;
  best_pace: number | null;
  laps: PotatoLap[];
  cpus_in_use: number | null;
  cpus_peak: number | null;
  asleep: number | null;
  lead: number | null;
  slowest_wake_ms: number | null;
  cpus_busy: number | null;
  /** Which machine holds each CPU, as of the latest catch. */
  cpu_slots: PotatoSlot[] | null;
}

export interface PotatoLap {
  lap: number;
  /** Null when the lap's stamps put it faster than its holds allow: no point is drawn. */
  pace: number | null;
  hold_ms: number | null;
  cpus_peak: number | null;
  cpus_busy: number | null;
}

export interface PotatoSlot {
  player: number;
  /** `ball`, `ready`, `waking`, `saving` or `booting`. */
  phase: string;
}

export interface PotatoPlayer {
  player: number;
  /** An index into `colours` hues. */
  colour: number;
  counter: number;
  /** `awake`, `asleep`, `waking` or `failed`. */
  phase: string;
  since: number;
  last_sleep_ms: number | null;
  last_wake_ms: number | null;
  /** How long its latest wake waited for a free CPU, and how long before its catch it was ready; null when not sent. */
  cpu_wait_ms: number | null;
  ready_margin_ms: number | null;
}

export interface PotatoDrop {
  at: number;
  round: number;
  size: number;
  /** `not_listening`, `proof`, `wake_failed`, `sleep_failed`, `boot_failed`, `kickoff_failed`, `deadline` or `host_gone`. */
  reason: string;
  player: number | null;
  thrower: number | null;
  seq: number;
  lap: number;
  hold_ms: number;
  /** The late stage and how long the player had been in it when the ball dropped. */
  stage: string;
  stage_ms: number;
  /** When the catcher did start accepting, ms after the drop. */
  listening_after_ms: number | null;
  sleep_stages: Record<string, number>;
  wake_stages: Record<string, number>;
  detail: string;
  /** What was measured: `waking`, `cpu_wait`, `saving` or `proof`; null when none of these. */
  cause: string | null;
  /** The cause's measurement, ms (for `waking`, how long after the drop the catcher accepted). */
  cause_ms: number | null;
  /** How long the catcher's wake had waited for a CPU, ms, when sent. */
  cpu_wait_ms: number | null;
  /** The pace of the last completed lap when the ball dropped. */
  pace: number | null;
}

export interface PotatoRung {
  size: number;
  /** The fastest pace, in catches per second, a round of this size held for one full lap. */
  record_pace: number | null;
  record_pace_at: number | null;
  /** The record that stood before this one; null until a record of this size has been beaten. */
  record_prev_pace: number | null;
  /** What ended its latest round. */
  broke: PotatoDrop | null;
  rounds: number;
}

export interface PotatoRecord {
  value: number;
  size: number;
  player: number | null;
  at: number;
}

export interface Potato {
  ladder: PotatoRung[];
  /** The size being played, or the next one. */
  size: number | null;
  round: PotatoRound | null;
  players: PotatoPlayer[];
  records: { fastest_cycle_ms: PotatoRecord | null; longest_round: PotatoRecord | null };
  last_drop: PotatoDrop | null;
  /** When the next round starts, while none is being played. */
  next_round_at: number | null;
  colours: number;
  /** The players the potato host runs; 0 while none is connected. */
  capacity: number;
  /**
   * What the host does for the snapshot every player starts from (`boot`: a machine is
   * starting, `save`: it is being saved, `retry`: that failed and is tried again), since `at`.
   * Null once the snapshot is there; no player runs before.
   */
  snapshot: { step: string; at: number } | null;
  /** The CPU allotment the ladder was played under; null when the agent reports none. */
  cpus: number | null;
  /** True: a cpuset of exactly `cpus` host CPUs. False: only a cap on machines not asleep. */
  confined: boolean | null;
}

/**
 * Dual-stack viewer endpoints for Starts mode (`/starts/v1`), when a host serves it
 * (fleet/core/src/view.rs, `StartsView`). `host`, `url` and `v4_url` name the first of `hosts`.
 */
export interface StartsEndpoint {
  host: string | null;
  url: string | null;
  v4_url: string | null;
  /** Every host that serves the board, in the order the page tries them. */
  hosts: StartsHost[];
}

/** One host that serves the Starts board: a host of its own (`starts`) or one of the wall's GPU hosts. */
export interface StartsHost {
  host: string;
  /** The host's `key` in a `machines` message; absent from an older coordinator. */
  key?: string;
  kind: "starts" | "gpu";
  url: string | null;
  v4_url: string | null;
  /** The starts a second its demo is set to; null from a host that does not report it. */
  rate: number | null;
}

/** How far the Starts machine on its way has got. */
export interface StartsBoot {
  since: number;
  /** `instance_pending`, `booted` or `agent_connected`. */
  step: string;
}

/**
 * Pages mode (PROTOCOL.md, "Pages mode"; fleet/core/src/renders.rs, `RendersView`): one renders
 * host renders a fixed set of replayed web pages on two sides, `fcvm` and `kitesurf`, and reports
 * what it measured. Absent while no host runs the mode.
 */
export interface RendersPage {
  id: string;
  /** The live site the tile's name links to. */
  url: string;
}

export interface RendersBackOff {
  from: number;
  /** `render_time`, `cpu_pressure` or `failed`. */
  cause: string;
  ratio: number | null;
  pressure: number | null;
  /** The host's clock (Unix ms). */
  at: number;
}

export interface RendersCurvePoint {
  in_flight: number;
  renders_per_s: number;
  render_ms: number;
}

export interface RendersSearch {
  in_flight: number;
  /** `starting`, `adding` or `holding`. */
  phase: string;
  backed_off: RendersBackOff | null;
  /** While holding: when the hold ends (Unix ms, the host's clock); null from a host that does not say. */
  hold_until: number | null;
  limit: number | null;
  curve: RendersCurvePoint[];
}

export interface RendersSide {
  search: RendersSearch;
  renders_per_s: number;
  /** The mean over the pages of each page's median render time. */
  render_ms: number | null;
  cpus_busy: number;
  cpu_ms_per_render: number | null;
  done: number;
  failed: number;
  since: number;
  engines: number | null;
  recycles: number | null;
  /** The live values of the side's `Setup` list, by name. */
  setup: Record<string, string>;
}

export interface RendersTile {
  page: string;
  side: string;
  /** `waiting`, `rendering`, `stopped` or `unsupported`. */
  state: string;
  /** The host's words, for a tile that is not rendering. */
  reason: string | null;
  renders_per_s: number;
  last_ms: number | null;
  /** The host's clock (Unix ms). */
  last_at: number | null;
  done: number;
  failed: number;
}

/** The host's summary: in `/live` (`state.renders.report`) and in the frame socket's `stats`. */
export interface RendersReport {
  /** The host's clock (Unix ms). */
  at: number;
  frame_url: string | null;
  frame_url_v4: string | null;
  sides: Record<string, RendersSide>;
  tiles: RendersTile[];
  overlay_seq: number | null;
  /** Why the host renders nothing, when it does not: the host's words. */
  withheld: string | null;
}

export interface RendersOverlay {
  text: string | null;
  transform: string | null;
  /** The transform is in the `fcvm` side's pages only: nothing is compared across the sides. */
  chromium_only: boolean;
  /** The coordinator's clock (Unix ms). */
  until: number;
  seq: number;
}

export interface Renders {
  host: string;
  pages: RendersPage[];
  /** Pinned CPUs a side. */
  cpus: number;
  confined: boolean;
  build: Record<string, string>;
  report: RendersReport | null;
  /** When the coordinator received `report`, by its clock. */
  report_at: number | null;
  /**
   * The host's frame socket and its IPv4-only name, as the coordinator publishes them (the names
   * under its subzone, else the report's): the page connects to these, never to the report's.
   */
  frame_url: string | null;
  frame_url_v4: string | null;
  /** The host reported a spot interruption notice. */
  draining: boolean;
  overlay: RendersOverlay | null;
  transforms: { both: string[]; chromium_only: string[] };
  max_overlay_chars: number;
  change_interval_s: number;
}

export interface FleetState {
  layout: Layout;
  tiles: Tile[];
  /** Width over height of the whole image. */
  image_aspect: number;
  fleet: { hosts: Host[]; gpus: number; n: number; max_tiles: number | null; power: Power; starts_class: boolean; starts_shortage: { since: number } | null; starts_boot: StartsBoot | null; starts_machine_rate: number | null };
  borrow: Borrow | null;
  counters: Counters | null;
  failures: FleetFailure[];
  scene: Scene;
  relaunch_all: RelaunchAll | null;
  /** The last races the coordinator kept, oldest first. */
  races: RaceRecord[];
  /** When the owner's cadence restarts everything next. */
  next_race_at: number | null;
  /** A viewer's `restart_now` is refused until then. */
  cooldown_until: number | null;
  scoreboard: Scoreboard;
  nudges: Nudges | null;
  /** Connections, and those whose tab is visible (`active`): the page shows `active`. */
  viewers: { count: number; active: number };
  actions: Action[];
  aggregates: Aggregate[];
  /** Null when the fleet runs no phones. */
  phones: Phones | null;
  /** Null until a host has run potato players. */
  potato: Potato | null;
  /** Null when the fleet runs no Windows sandboxes. */
  windows: Windows | null;
  /** Null when the fleet runs no Minecraft servers. */
  minecraft: Minecraft | null;
  /** Null while no host runs pages mode. */
  renders: Renders | null;
  /** Null when no fleet host serves Starts mode. */
  starts?: StartsEndpoint | null;
}

export interface SnapshotMsg {
  type: "snapshot";
  version: number;
  state: FleetState;
}

/** A snapshot as it came: the page keeps it for the patches that follow (parseState reads it). */
export interface RawSnapshotMsg {
  type: "snapshot";
  version: number;
  raw: Record<string, unknown>;
}

/** What changed after version `since`, to a page that asked for patches in its seat message. */
export interface PatchMsg {
  type: "patch";
  version: number;
  since: number;
  set: PatchSet[];
}

/** The first message on a connection: who it acts as, and the Turnstile site key when actions need one. */
export interface HelloMsg {
  type: "hello";
  viewer: string;
  turnstile: string | null;
}

/** The answer to a `verify`. */
export interface VerifiedMsg {
  type: "verified";
  ok: boolean;
  reason: string | null;
}

/** A viewer's own GPU, borrowed from a wall tile, sent only to the connection that claimed it. */
export interface Claim {
  id: string;
  /** The wall tile whose GPU it borrowed. */
  tile: string | null;
  /** `restoring`, `running`, or `ended`. */
  phase: string;
  /** The private VM's frames over IPv6, and over IPv4. */
  frame_url: string | null;
  frame_url_v4: string | null;
  clicked_at: number;
  first_frame_at: number | null;
  /** When the GPU goes back to the pool. */
  expires_at: number | null;
  gpu: string | null;
  phases: Record<string, number>;
  camera: CameraKey[];
  /** The camera flies the coordinator's autopilot loop (true) or is the viewer's (false). */
  autopilot: boolean;
  /** Why it ended, once it has. */
  ended: string | null;
  /** The session token, sent to the claiming page alone: the page presents it after a
   * reconnect (`resume_claim`) to take the claim back from a coordinator that restarted. */
  token: string | null;
}

export interface ClaimMsg {
  type: "claim";
  claim: Claim;
}

/** A credential and when it stops working (unix ms). */
export interface Token {
  value: string;
  expires_at: number;
}

/**
 * How this connection receives the image (PROTOCOL.md, "admission"): a seat (direct streams,
 * and the broadcast if the viewer switches) or, for a viewer that came when every seat was
 * held, the broadcast alone.
 */
export interface Admission {
  /** The seat ticket, sent as the first /live message after a reconnect; null when late. */
  seat: string | null;
  /** The broadcast is forced on. */
  locked: boolean;
  reason: string | null;
  /** The token every frame socket sends as its first message; null when late. */
  direct: Token | null;
  /** The broadcast's playback URL; null when the fleet runs none. */
  broadcast: Token | null;
  /** A late viewer: a new connection would get a seat now. */
  seat_free: boolean;
  /** A late viewer: another tab of this browser holds a seat, which `take_seat` moves here. */
  movable: boolean;
  capacity: number | null;
  /**
   * The connection must pass Turnstile before it is seated: until then it has no seat and no
   * direct token, and watches the broadcast when there is one.
   */
  verify: boolean;
}

export interface AdmissionMsg extends Admission {
  type: "admission";
}

export interface ReceiptMsg {
  type: "receipt";
  id: string;
  outcome: string;
  reason?: string;
  version: number;
}

export interface ClockMsg {
  type: "clock";
  server_unix_ms: number;
  /** Echo of the ping this answers, when the coordinator sends it. */
  client_unix_ms?: number;
}

export interface ErrorMsg {
  type: "error";
  reason: string;
}

/** To a hidden page whose seat another tab of its browser now holds: close the direct streams. */
export interface PauseMsg {
  type: "pause";
}

export type ServerMsg = SnapshotMsg | PatchMsg | ReceiptMsg | ClockMsg | ErrorMsg | HelloMsg | VerifiedMsg | ClaimMsg | AdmissionMsg | PauseMsg | MinecraftStatusMsg | MachinesMsg;

export const DEFAULT_IMAGE_ASPECT = 16 / 9;

/** The intents the page sends, by the coordinator's names (PROTOCOL.md, "Intents"). */
export const INTENT_NAMES = ["relaunch", "restart_now", "nudge", "word", "light", "claim_gpu", "claim_camera", "claim_autopilot", "release_gpu", "resume_claim", "claim_phone", "release_phone", "phone_action", "phones_zoom", "wake", "potato_faster", "potato_restart", "windows_reset", "claim_windows", "release_windows", "windows_action", "minecraft_reset", "minecraft_fork", "claim_minecraft", "release_minecraft", "renders_overlay", "renders_transform", "renders_clear"] as const;
export type IntentName = (typeof INTENT_NAMES)[number];

export interface IntentMsg {
  type: "intent";
  id: string;
  name: IntentName;
  args: Record<string, unknown>;
}

export interface PingMsg {
  type: "ping";
  client_unix_ms: number;
}

/** A Turnstile token for this connection. */
export interface VerifyMsg {
  type: "verify";
  token: string;
}

/**
 * Whether this tab is visible, sent on connect and on every change: hidden tabs do not count as
 * viewers. `minecraft` and `starts`: the page shows that mode; absent on every other page.
 */
export interface VisibilityMsg {
  type: "visibility";
  visible: boolean;
  minecraft?: boolean;
  starts?: boolean;
}

/**
 * The first message on /live: the seat ticket this tab kept, if any, and whether this page
 * connected before (a reconnect is not a new viewer arriving).
 */
export interface SeatMsg {
  type: "seat";
  ticket: string | null;
  returning: boolean;
  /** A random id every tab of this browser shares: a seat moves only between tabs with the same one. */
  browser: string | null;
  /** This page has no broadcast to show instead, so it is seated as soon as there is room. */
  waits: boolean;
  /** Send this page patches after its first snapshot. A coordinator that predates them sends snapshots. */
  patches: true;
}

/** The viewer asked for the live video in this tab: a free seat, or its other tab's. */
export interface TakeSeatMsg {
  type: "take_seat";
}

/**
 * A request for a fresh `admission`: a playback token plays once, so the broadcast player asks
 * for one before it loads again with a token it has used.
 */
export interface PlaybackMsg {
  type: "playback";
}

export type ClientMsg = IntentMsg | PingMsg | VerifyMsg | VisibilityMsg | SeatMsg | TakeSeatMsg | PlaybackMsg;

export function playbackMessage(): string {
  const m: PlaybackMsg = { type: "playback" };
  return JSON.stringify(m);
}

/**
 * The first message on /live, with the seat ticket this tab holds, if any. A URL would carry
 * the ticket into proxy and access logs.
 */
export function seatMessage(seat: string | null, returning: boolean, browser: string | null, waits: boolean): string {
  const m: SeatMsg = { type: "seat", ticket: seat, returning, browser, waits, patches: true };
  return JSON.stringify(m);
}

export function takeSeatMessage(): string {
  const m: TakeSeatMsg = { type: "take_seat" };
  return JSON.stringify(m);
}

/** Outcomes a receipt can carry that mean the intent took effect. */
export function receiptApplied(r: ReceiptMsg): boolean {
  return r.outcome === "committed" || r.outcome === "applied" || r.outcome === "accepted" || r.outcome === "ok";
}

/** Two spellings of one viewer id (`v-4`, `viewer:v-4`) name the same viewer. */
export function sameViewer(a: string | null, b: string | null): boolean {
  if (a === null || b === null) return false;
  const norm = (v: string) => v.replace(/^viewer:/, "");
  return norm(a) === norm(b);
}

// ---- parsing ---------------------------------------------------------------

export class ProtocolError extends Error {}

type Obj = Record<string, unknown>;

function isObj(v: unknown): v is Obj {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}
function num(o: Obj, k: string, where: string): number {
  const v = o[k];
  if (typeof v !== "number" || !Number.isFinite(v)) throw new ProtocolError(`${where}.${k} is not a number`);
  return v;
}
function bool(o: Obj, k: string, where: string): boolean {
  const v = o[k];
  if (typeof v !== "boolean") throw new ProtocolError(`${where}.${k} is not true or false`);
  return v;
}
function numOrNull(o: Obj, k: string, where: string): number | null {
  const v = o[k];
  if (v === null || v === undefined) return null;
  return num(o, k, where);
}
function str(o: Obj, k: string, where: string): string {
  const v = o[k];
  if (typeof v !== "string") throw new ProtocolError(`${where}.${k} is not a string`);
  return v;
}
function strOrNull(o: Obj, k: string, where: string): string | null {
  const v = o[k];
  if (v === null || v === undefined) return null;
  return str(o, k, where);
}
function obj(o: Obj, k: string, where: string): Obj {
  const v = o[k];
  if (!isObj(v)) throw new ProtocolError(`${where}.${k} is not an object`);
  return v;
}
function arr(o: Obj, k: string, where: string): unknown[] {
  const v = o[k];
  if (v === undefined) return [];
  if (!Array.isArray(v)) throw new ProtocolError(`${where}.${k} is not an array`);
  return v;
}

function parseRect(o: Obj, where: string): Rect {
  const r = { x: num(o, "x", where), y: num(o, "y", where), w: num(o, "w", where), h: num(o, "h", where) };
  if (r.w <= 0 || r.h <= 0 || r.x < 0 || r.y < 0 || r.x + r.w > 1.000001 || r.y + r.h > 1.000001) {
    throw new ProtocolError(`${where} is not inside the unit image`);
  }
  return r;
}

/** A reading, or null when absent or negative (NVML's "not available"). */
function reading(o: Obj | null, k: string): number | null {
  const v = o?.[k];
  return typeof v === "number" && Number.isFinite(v) && v >= 0 ? v : null;
}

function parseGpu(v: unknown, stats: unknown, where: string): GpuInfo | null {
  if (v === null || v === undefined) return null;
  const st = isObj(stats) ? stats : null;
  if (typeof v === "string") {
    return {
      name: v,
      temp_c: reading(st, "temp_c"),
      power_w: reading(st, "power_w"),
      util_pct: reading(st, "util_pct"),
      mem_used_mb: reading(st, "mem_used_mb"),
      mem_total_mb: reading(st, "mem_total_mb"),
      at: reading(st, "at"),
    };
  }
  if (!isObj(v)) throw new ProtocolError(`${where} is neither a name nor an object`);
  return {
    name: str(v, "name", where),
    temp_c: reading(st, "temp_c") ?? reading(v, "temp_c"),
    power_w: reading(st, "power_w") ?? reading(v, "power_w"),
    util_pct: reading(st, "util_pct") ?? reading(v, "util_pct"),
    mem_used_mb: reading(st, "mem_used_mb") ?? reading(v, "mem_used_mb"),
    mem_total_mb: reading(st, "mem_total_mb") ?? reading(v, "mem_total_mb"),
    at: reading(st, "at") ?? reading(v, "at"),
  };
}

function parseVmStats(v: unknown): VmStats | null {
  if (!isObj(v)) return null;
  const cpu = reading(v, "cpu_pct");
  const vcpus = reading(v, "vcpus");
  if (cpu === null || vcpus === null || vcpus < 1) return null;
  return { cpu_pct: cpu, vcpus: Math.round(vcpus), at: reading(v, "at") };
}

function parseLastRelaunch(v: unknown, where: string): LastRelaunch | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  const phases: Record<string, number> = {};
  const p = v["phases"];
  if (isObj(p)) {
    for (const [k, ms] of Object.entries(p)) {
      if (typeof ms === "number" && Number.isFinite(ms)) phases[k] = ms;
    }
  }
  return { clicked_at: num(v, "clicked_at", where), first_frame_at: numOrNull(v, "first_frame_at", where), phases };
}

function parseTile(v: unknown, i: number): Tile {
  const where = `tiles[${i}]`;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  const half = str(v, "half", where);
  if (half !== "fcvm" && half !== "ec2" && half !== "lambda") throw new ProtocolError(`${where}.half is ${half}`);
  return {
    id: str(v, "id", where),
    half,
    side: sideOf(half),
    rect: parseRect(obj(v, "rect", where), `${where}.rect`),
    phase: str(v, "phase", where),
    slot: strOrNull(v, "slot", where),
    vm: strOrNull(v, "vm", where),
    generation: numOrNull(v, "generation", where),
    fps: numOrNull(v, "fps", where),
    error: strOrNull(v, "error", where),
    failure: parseFailure(v["failure"], `${where}.failure`),
    frame_url: strOrNull(v, "frame_url", where),
    frame_url_v4: strOrNull(v, "frame_url_v4", where),
    gpu: parseGpu(v["gpu"], v["gpu_stats"], `${where}.gpu`),
    vm_stats: parseVmStats(v["vm_stats"]),
    host: strOrNull(v, "host", where),
    place: strOrNull(v, "place", where),
    last_relaunch: parseLastRelaunch(v["last_relaunch"], `${where}.last_relaunch`),
    borrowed: isObj(v["borrowed"]) ? parseBorrowed(v["borrowed"], `${where}.borrowed`) : null,
  };
}

function parseBorrowed(b: Obj, where: string): NonNullable<Tile["borrowed"]> {
  const out: NonNullable<Tile["borrowed"]> = { until: num(b, "until", where) };
  const session = strOrNull(b, "session", where);
  if (session !== null) out.session = session;
  const viewer = strOrNull(b, "viewer", where);
  if (viewer !== null) out.viewer = viewer;
  const since = numOrNull(b, "since", where);
  if (since !== null) out.since = since;
  return out;
}

function parsePhones(v: unknown): Phones | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError("phones is not an object");
  const w = "phones";
  const aspect = num(v, "image_aspect", w);
  if (aspect <= 0) throw new ProtocolError("phones.image_aspect is not positive");
  const b = obj(v, "borrow", w);
  const tiles: PhoneTile[] = arr(v, "tiles", w).map((t, i) => ({
    ...parseTile(t, i),
    actions: arr(t as Obj, "actions", `${w}.tiles[${i}]`).filter((x): x is string => typeof x === "string"),
    front: (t as Obj)["front"] === "app" || (t as Obj)["front"] === "browser" ? ((t as Obj)["front"] as "app" | "browser") : null,
  }));
  const ids = new Set<string>();
  for (const t of tiles) {
    if (ids.has(t.id)) throw new ProtocolError(`phone ${t.id} appears twice`);
    ids.add(t.id);
  }
  return {
    image_aspect: aspect,
    claim_secs: num(v, "claim_secs", w),
    borrow: { cap: num(b, "cap", `${w}.borrow`), lent: num(b, "lent", `${w}.borrow`), next_return_at: numOrNull(b, "next_return_at", `${w}.borrow`) },
    zoomed_out: v["zoomed_out"] === true,
    zoom_at: numOrNull(v, "zoom_at", w),
    tiles,
  };
}

const WINDOWS_GOLD: readonly WindowsGold[] = ["building", "ready", "failed"];

function parseWindowsImage(v: unknown, where: string): WindowsImage | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  const gold = str(v, "gold", where);
  const known = WINDOWS_GOLD.find((g) => g === gold);
  if (known === undefined) throw new ProtocolError(`${where}.gold is ${gold}`);
  return {
    id: str(v, "id", where),
    edition: str(v, "edition", where),
    build: str(v, "build", where),
    installed_at: str(v, "installed_at", where),
    eval_expires: str(v, "eval_expires", where),
    age_days: num(v, "age_days", where),
    warning: strOrNull(v, "warning", where),
    refused: strOrNull(v, "refused", where),
    gold: known,
    gold_error: strOrNull(v, "gold_error", where),
  };
}

function parseWindowsResetAll(v: unknown, where: string): WindowsResetAll | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  return { clicked_at: num(v, "clicked_at", where), by: str(v, "by", where), sandboxes: num(v, "sandboxes", where) };
}

function parseWindows(v: unknown): Windows | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError("windows is not an object");
  const w = "windows";
  const aspect = num(v, "image_aspect", w);
  if (aspect <= 0) throw new ProtocolError("windows.image_aspect is not positive");
  const b = obj(v, "borrow", w);
  const tiles: WindowTile[] = arr(v, "tiles", w).map((t, i) => ({
    ...parseTile(t, i),
    actions: arr(t as Obj, "actions", `${w}.tiles[${i}]`).filter((x): x is string => typeof x === "string"),
  }));
  const ids = new Set<string>();
  for (const t of tiles) {
    if (ids.has(t.id)) throw new ProtocolError(`sandbox ${t.id} appears twice`);
    ids.add(t.id);
  }
  return {
    label: str(v, "label", w),
    image_aspect: aspect,
    claim_secs: num(v, "claim_secs", w),
    borrow: { cap: num(b, "cap", `${w}.borrow`), lent: num(b, "lent", `${w}.borrow`), next_return_at: numOrNull(b, "next_return_at", `${w}.borrow`) },
    image: parseWindowsImage(v["image"], `${w}.image`),
    last_reset_all: parseWindowsResetAll(v["last_reset_all"], `${w}.last_reset_all`),
    tiles,
  };
}

function parseMinecraftResetAll(v: unknown, where: string): MinecraftResetAll | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  const r: MinecraftResetAll = { clicked_at: num(v, "clicked_at", where), by: str(v, "by", where), servers: num(v, "servers", where) };
  if (v["back"] !== undefined && v["back"] !== null) {
    r.back = num(v, "back", where);
    r.took_ms = numOrNull(v, "took_ms", where);
  }
  return r;
}

function parseMinecraftFork(v: unknown, where: string): MinecraftFork | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  return {
    from: str(v, "from", where),
    to: str(v, "to", where),
    clicked_at: num(v, "clicked_at", where),
    by: str(v, "by", where),
    first_chunk_at: numOrNull(v, "first_chunk_at", where),
    snapshot_ms: numOrNull(v, "snapshot_ms", where),
    restore_ms: numOrNull(v, "restore_ms", where),
    total_ms: numOrNull(v, "total_ms", where),
  };
}

function parseMinecraft(v: unknown): Minecraft | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError("minecraft is not an object");
  const w = "minecraft";
  const aspect = num(v, "image_aspect", w);
  if (aspect <= 0) throw new ProtocolError("minecraft.image_aspect is not positive");
  const b = obj(v, "borrow", w);
  const tiles: MinecraftTile[] = arr(v, "tiles", w).map((t, i) => ({
    ...parseTile(t, i),
    join: strOrNull(t as Obj, "join", `${w}.tiles[${i}]`),
    forked_from: strOrNull(t as Obj, "forked_from", `${w}.tiles[${i}]`),
  }));
  const ids = new Set<string>();
  for (const t of tiles) {
    if (ids.has(t.id)) throw new ProtocolError(`server ${t.id} appears twice`);
    ids.add(t.id);
  }
  return {
    server: strOrNull(v, "server", w),
    image_aspect: aspect,
    claim_secs: num(v, "claim_secs", w),
    borrow: { cap: num(b, "cap", `${w}.borrow`), lent: num(b, "lent", `${w}.borrow`), next_return_at: numOrNull(b, "next_return_at", `${w}.borrow`) },
    last_reset_all: parseMinecraftResetAll(v["last_reset_all"], `${w}.last_reset_all`),
    last_fork: parseMinecraftFork(v["last_fork"], `${w}.last_fork`),
    tiles,
    field: parseMinecraftField(v["field"]),
  };
}

/** `prefix + name + suffix` for each name; null stays null. */
function unsqueeze(v: unknown, count: number, where: string): (string | null)[] {
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  const prefix = str(v, "prefix", where);
  const suffix = str(v, "suffix", where);
  const names = arr(v, "names", where);
  if (names.length !== count) throw new ProtocolError(`${where}.names holds ${names.length} names for ${count} servers`);
  return names.map((n, i) => {
    if (n === null) return null;
    if (typeof n !== "string") throw new ProtocolError(`${where}.names[${i}] is not a string`);
    return prefix + n + suffix;
  });
}

export function parseMinecraftField(v: unknown): MinecraftField | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError("minecraft.field is not an object");
  const w = "minecraft.field";
  const seen = new Set<number>();
  const hosts = arr(v, "hosts", w).map((h, i) => {
    const hw = `${w}.hosts[${i}]`;
    if (!isObj(h)) throw new ProtocolError(`${hw} is not an object`);
    const servers = arr(h, "servers", hw).map((n) => {
      if (typeof n !== "number" || !Number.isInteger(n) || n < 1 || seen.has(n)) throw new ProtocolError(`${hw}.servers is not a list of distinct server numbers`);
      seen.add(n);
      return n;
    });
    return {
      key: str(h, "key", hw),
      servers,
      frames: unsqueeze(h["frames"], servers.length, `${hw}.frames`),
      frames_v4: h["frames_v4"] === null || h["frames_v4"] === undefined ? servers.map(() => null) : unsqueeze(h["frames_v4"], servers.length, `${hw}.frames_v4`),
    };
  });
  return { servers: num(v, "servers", w), hosts };
}

function msMap(v: unknown, where: string): Record<string, number> {
  if (v === null || v === undefined) return {};
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  const out: Record<string, number> = {};
  for (const [k, ms] of Object.entries(v)) if (typeof ms === "number" && Number.isFinite(ms)) out[k] = ms;
  return out;
}

function parsePotatoDrop(v: unknown, where: string): PotatoDrop | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  return {
    at: num(v, "at", where),
    round: num(v, "round", where),
    size: num(v, "size", where),
    reason: str(v, "reason", where),
    player: numOrNull(v, "player", where),
    thrower: numOrNull(v, "thrower", where),
    seq: num(v, "seq", where),
    lap: num(v, "lap", where),
    hold_ms: num(v, "hold_ms", where),
    stage: str(v, "stage", where),
    stage_ms: num(v, "stage_ms", where),
    listening_after_ms: numOrNull(v, "listening_after_ms", where),
    sleep_stages: msMap(v["sleep_stages"], `${where}.sleep_stages`),
    wake_stages: msMap(v["wake_stages"], `${where}.wake_stages`),
    detail: strOrNull(v, "detail", where) ?? "",
    cause: strOrNull(v, "cause", where),
    cause_ms: numOrNull(v, "cause_ms", where),
    cpu_wait_ms: numOrNull(v, "cpu_wait_ms", where),
    pace: numOrNull(v, "pace", where),
  };
}

function parsePotatoRecord(v: unknown, where: string): PotatoRecord | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  return { value: num(v, "value", where), size: num(v, "size", where), player: numOrNull(v, "player", where), at: num(v, "at", where) };
}

function players(o: Obj, k: string, where: string): number[] {
  return arr(o, k, where).map((x, i) => {
    if (typeof x !== "number" || !Number.isInteger(x) || x < 0) throw new ProtocolError(`${where}.${k}[${i}] is not a player number`);
    return x;
  });
}

function parsePotatoSnapshot(v: unknown): Potato["snapshot"] {
  if (v === null || v === undefined) return null;
  const w = "potato.snapshot";
  if (!isObj(v)) throw new ProtocolError(`${w} is not an object`);
  return { step: str(v, "step", w), at: num(v, "at", w) };
}

function parsePotatoRound(v: unknown): PotatoRound | null {
  if (v === null || v === undefined) return null;
  const w = "potato.round";
  if (!isObj(v)) throw new ProtocolError(`${w} is not an object`);
  const ring = players(v, "ring", w);
  if (new Set(ring).size !== ring.length) throw new ProtocolError(`${w}.ring names a player twice`);
  const f = v["flight"];
  let flight: PotatoFlight | null = null;
  if (f !== null && f !== undefined) {
    if (!isObj(f)) throw new ProtocolError(`${w}.flight is not an object`);
    flight = { from: num(f, "from", `${w}.flight`), to: num(f, "to", `${w}.flight`), at: num(f, "at", `${w}.flight`) };
  }
  return {
    id: num(v, "id", w),
    size: num(v, "size", w),
    ring,
    started_at: num(v, "started_at", w),
    seq: numOrNull(v, "seq", w),
    lap: num(v, "lap", w),
    hold_ms: num(v, "hold_ms", w),
    start_hold_ms: num(v, "start_hold_ms", w),
    min_hold_ms: num(v, "min_hold_ms", w),
    flight_ms: num(v, "flight_ms", w),
    pace_ms: numOrNull(v, "pace_ms", w),
    turnaround_ms: num(v, "turnaround_ms", w),
    holder: numOrNull(v, "holder", w),
    last_catch_at: numOrNull(v, "last_catch_at", w),
    flight,
    best_lap_hold_ms: numOrNull(v, "best_lap_hold_ms", w),
    pace: numOrNull(v, "pace", w),
    best_pace: numOrNull(v, "best_pace", w),
    laps: v["laps"] === undefined || v["laps"] === null ? [] : arr(v, "laps", w).map((l, i) => {
      const at = `${w}.laps[${i}]`;
      if (!isObj(l)) throw new ProtocolError(`${at} is not an object`);
      return { lap: num(l, "lap", at), pace: numOrNull(l, "pace", at), hold_ms: numOrNull(l, "hold_ms", at), cpus_peak: numOrNull(l, "cpus_peak", at), cpus_busy: numOrNull(l, "cpus_busy", at) };
    }),
    cpus_in_use: numOrNull(v, "cpus_in_use", w),
    cpus_peak: numOrNull(v, "cpus_peak", w),
    asleep: numOrNull(v, "asleep", w),
    lead: numOrNull(v, "lead", w),
    slowest_wake_ms: numOrNull(v, "slowest_wake_ms", w),
    cpus_busy: numOrNull(v, "cpus_busy", w),
    cpu_slots:
      v["cpu_slots"] === undefined || v["cpu_slots"] === null
        ? null
        : arr(v, "cpu_slots", w).map((x, i) => {
            const at = `${w}.cpu_slots[${i}]`;
            if (!isObj(x)) throw new ProtocolError(`${at} is not an object`);
            return { player: num(x, "player", at), phase: str(x, "phase", at) };
          }),
  };
}

function parsePotato(v: unknown): Potato | null {
  if (v === null || v === undefined) return null;
  const w = "potato";
  if (!isObj(v)) throw new ProtocolError(`${w} is not an object`);
  const colours = num(v, "colours", w);
  if (!Number.isInteger(colours) || colours <= 0) throw new ProtocolError(`${w}.colours is not a positive whole number`);
  const ladder: PotatoRung[] = arr(v, "ladder", w).map((r, i) => {
    const at = `${w}.ladder[${i}]`;
    if (!isObj(r)) throw new ProtocolError(`${at} is not an object`);
    return {
      size: num(r, "size", at),
      record_pace: numOrNull(r, "record_pace", at),
      record_pace_at: numOrNull(r, "record_pace_at", at),
      record_prev_pace: numOrNull(r, "record_prev_pace", at),
      broke: parsePotatoDrop(r["broke"], `${at}.broke`),
      rounds: numOrNull(r, "rounds", at) ?? 0,
    };
  });
  const list: PotatoPlayer[] = arr(v, "players", w).map((p, i) => {
    const at = `${w}.players[${i}]`;
    if (!isObj(p)) throw new ProtocolError(`${at} is not an object`);
    return {
      player: num(p, "player", at),
      colour: num(p, "colour", at),
      counter: num(p, "counter", at),
      phase: str(p, "phase", at),
      since: num(p, "since", at),
      last_sleep_ms: numOrNull(p, "last_sleep_ms", at),
      last_wake_ms: numOrNull(p, "last_wake_ms", at),
      cpu_wait_ms: numOrNull(p, "cpu_wait_ms", at),
      ready_margin_ms: numOrNull(p, "ready_margin_ms", at),
    };
  });
  const rec = isObj(v["records"]) ? v["records"] : {};
  return {
    ladder,
    size: numOrNull(v, "size", w),
    round: parsePotatoRound(v["round"]),
    players: list,
    records: {
      fastest_cycle_ms: parsePotatoRecord(rec["fastest_cycle_ms"], `${w}.records.fastest_cycle_ms`),
      longest_round: parsePotatoRecord(rec["longest_round"], `${w}.records.longest_round`),
    },
    last_drop: parsePotatoDrop(v["last_drop"], `${w}.last_drop`),
    snapshot: parsePotatoSnapshot(v["snapshot"]),
    next_round_at: numOrNull(v, "next_round_at", w),
    colours,
    capacity: numOrNull(v, "capacity", w) ?? 0,
    cpus: numOrNull(v, "cpus", w),
    confined: v["confined"] === true ? true : v["confined"] === false ? false : null,
  };
}

/** A colour as CSS: a string as given, linear RGB 0..1 converted to sRGB hex. */
export function cssColor(v: unknown): string {
  if (typeof v === "string") return v;
  if (Array.isArray(v) && v.length >= 3 && v.every((x) => typeof x === "number")) {
    const enc = (c: number) => {
      const x = Math.min(1, Math.max(0, c));
      const s = x <= 0.0031308 ? 12.92 * x : 1.055 * x ** (1 / 2.4) - 0.055;
      return Math.round(s * 255).toString(16).padStart(2, "0");
    };
    return `#${enc(v[0] as number)}${enc(v[1] as number)}${enc(v[2] as number)}`;
  }
  return "#ffffff";
}

function parseCamera(o: Obj, where: string): CameraKey[] {
  const camera: CameraKey[] = [];
  for (const [i, k] of arr(o, "camera", where).entries()) {
    if (!isObj(k)) throw new ProtocolError(`${where}.camera[${i}] is not an object`);
    const key: CameraKey = { t: num(k, "t", `${where}.camera[${i}]`) };
    for (const [f, val] of Object.entries(k)) {
      if (typeof val === "number" || typeof val === "string") key[f] = val;
      else if (Array.isArray(val) && val.every((x) => typeof x === "number")) key[f] = val as number[];
    }
    camera.push(key);
  }
  return camera;
}

function parseScene(o: Obj): Scene {
  const words: Word[] = arr(o, "words", "scene").map((w, i) => {
    const where = `scene.words[${i}]`;
    if (!isObj(w)) throw new ProtocolError(`${where} is not an object`);
    return { text: str(w, "text", where) };
  });
  const lights: Light[] = arr(o, "lights", "scene").map((l, i) => {
    if (!isObj(l)) throw new ProtocolError(`scene.lights[${i}] is not an object`);
    return { pos: l["pos"] ?? null, color: cssColor(l["color"]) };
  });
  return {
    epoch_unix_ms: num(o, "epoch_unix_ms", "scene"),
    camera: parseCamera(o, "scene"),
    time_of_day: numOrNull(o, "time_of_day", "scene") ?? 0.5,
    words,
    lights,
  };
}

function parseFailure(v: unknown, where: string): Failure | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  return { kind: str(v, "kind", where), message: strOrNull(v, "message", where) ?? "", retry_at: numOrNull(v, "retry_at", where) };
}

function parseHalfScore(v: unknown, where: string): HalfScore | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  return {
    median_ms: num(v, "median_ms", where),
    last_ms: num(v, "last_ms", where),
    races: num(v, "races", where),
    measured_on: num(v, "measured_on", where),
    last_capacity_wait_ms: numOrNull(v, "last_capacity_wait_ms", where) ?? 0,
  };
}

function parseNudges(v: unknown): Nudges | null {
  if (v === null || v === undefined) return null;
  if (!isObj(v)) throw new ProtocolError("nudges is not an object");
  return {
    targets: arr(v, "targets", "nudges").map((t, i) => {
      const where = `nudges.targets[${i}]`;
      if (!isObj(t)) throw new ProtocolError(`${where} is not an object`);
      return { id: str(t, "id", where), label: str(t, "label", where), votes: numOrNull(t, "votes", where) ?? 0, arrive_at: numOrNull(t, "arrive_at", where) };
    }),
    holding: strOrNull(v, "holding", "nudges"),
    holding_label: strOrNull(v, "holding_label", "nudges"),
    next_hold_at: numOrNull(v, "next_hold_at", "nudges"),
    next: strOrNull(v, "next", "nudges"),
    next_label: strOrNull(v, "next_label", "nudges"),
    arrive_next_at: numOrNull(v, "arrive_next_at", "nudges"),
    leading: strOrNull(v, "leading", "nudges"),
    opened_at: numOrNull(v, "opened_at", "nudges"),
    closes_at: numOrNull(v, "closes_at", "nudges"),
  };
}

function parseRelaunchAll(ra: unknown): RelaunchAll | null {
  if (ra === null || ra === undefined) return null;
  if (!isObj(ra)) throw new ProtocolError("relaunch_all is neither an object nor null");
  const w = "relaunch_all";
  return {
    started_at: num(ra, "started_at", w),
    by: strOrNull(ra, "by", w) ?? "",
    fcvm_done_at: numOrNull(ra, "fcvm_done_at", w),
    ec2_done_at: numOrNull(ra, "ec2_done_at", w),
    fcvm_pending: numOrNull(ra, "fcvm_pending", w),
    ec2_pending: numOrNull(ra, "ec2_pending", w),
    fcvm_gpus: numOrNull(ra, "fcvm_gpus", w),
    ec2_gpus: numOrNull(ra, "ec2_gpus", w),
    ec2_capacity_wait_ms: numOrNull(ra, "ec2_capacity_wait_ms", w) ?? 0,
    ec2_waiting_since: numOrNull(ra, "ec2_waiting_since", w),
    fcvm_ms: numOrNull(ra, "fcvm_ms", w),
    ec2_ms: numOrNull(ra, "ec2_ms", w),
    lambda_done_at: numOrNull(ra, "lambda_done_at", w),
    lambda_pending: numOrNull(ra, "lambda_pending", w),
    lambda_gpus: numOrNull(ra, "lambda_gpus", w),
    lambda_capacity_wait_ms: numOrNull(ra, "lambda_capacity_wait_ms", w) ?? 0,
    lambda_waiting_since: numOrNull(ra, "lambda_waiting_since", w),
    lambda_ms: numOrNull(ra, "lambda_ms", w),
  };
}

/**
 * Pages mode's caps on what a host sends, applied where it is read so nothing the page keeps or
 * draws grows with a host's lists. The wall has 14 pages; MAX_PAGES leaves four times that.
 */
export const MAX_PAGES = 64;
/** A side's search measures one point a level, and its most renders in flight defaults to 64 (renders_search.rs). */
export const MAX_CURVE_POINTS = 128;
/** The build map has nine names (PROTOCOL.md, "`build` names"); a Setup list shows fewer. */
export const MAX_SETUP_ENTRIES = 32;
/** The sides a report has. */
const RENDERS_SIDES = ["fcvm", "kitesurf"];

function strMap(v: unknown, where: string): Record<string, string> {
  if (v === null || v === undefined) return {};
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  const out: Record<string, string> = {};
  for (const [k, x] of Object.entries(v).slice(0, MAX_SETUP_ENTRIES)) {
    if (typeof x !== "string") throw new ProtocolError(`${where}.${k} is not a string`);
    out[k] = x;
  }
  return out;
}

function strList(o: Obj, k: string, where: string): string[] {
  return arr(o, k, where).map((x, i) => {
    if (typeof x !== "string") throw new ProtocolError(`${where}.${k}[${i}] is not a string`);
    return x;
  });
}

function parseRendersPage(v: unknown, where: string): RendersPage {
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  return { id: str(v, "id", where), url: str(v, "url", where) };
}

function parseRendersSide(v: unknown, where: string): RendersSide {
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  const sw = `${where}.search`;
  const se = obj(v, "search", where);
  const b = se["backed_off"];
  let backed_off: RendersBackOff | null = null;
  if (b !== null && b !== undefined) {
    const bw = `${sw}.backed_off`;
    if (!isObj(b)) throw new ProtocolError(`${bw} is not an object`);
    backed_off = { from: num(b, "from", bw), cause: str(b, "cause", bw), ratio: numOrNull(b, "ratio", bw), pressure: numOrNull(b, "pressure", bw), at: num(b, "at", bw) };
  }
  return {
    search: {
      in_flight: num(se, "in_flight", sw),
      phase: str(se, "phase", sw),
      backed_off,
      hold_until: numOrNull(se, "hold_until", sw),
      limit: numOrNull(se, "limit", sw),
      // the last levels: the highest, where the limit is
      curve: arr(se, "curve", sw).slice(-MAX_CURVE_POINTS).map((p, i) => {
        const pw = `${sw}.curve[${i}]`;
        if (!isObj(p)) throw new ProtocolError(`${pw} is not an object`);
        return { in_flight: num(p, "in_flight", pw), renders_per_s: num(p, "renders_per_s", pw), render_ms: num(p, "render_ms", pw) };
      }),
    },
    renders_per_s: num(v, "renders_per_s", where),
    render_ms: numOrNull(v, "render_ms", where),
    cpus_busy: num(v, "cpus_busy", where),
    cpu_ms_per_render: numOrNull(v, "cpu_ms_per_render", where),
    done: num(v, "done", where),
    failed: num(v, "failed", where),
    since: num(v, "since", where),
    engines: numOrNull(v, "engines", where),
    recycles: numOrNull(v, "recycles", where),
    setup: strMap(v["setup"], `${where}.setup`),
  };
}

/** The host's summary, from `/live` or from the frame socket's `stats` (PROTOCOL.md, "Pages mode"). */
export function parseRendersReport(v: unknown, where: string): RendersReport {
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  const sides: Record<string, RendersSide> = {};
  const sv = v["sides"];
  if (sv !== null && sv !== undefined) {
    if (!isObj(sv)) throw new ProtocolError(`${where}.sides is not an object`);
    for (const k of RENDERS_SIDES) if (sv[k] !== undefined && sv[k] !== null) sides[k] = parseRendersSide(sv[k], `${where}.sides.${k}`);
  }
  return {
    at: num(v, "at", where),
    frame_url: strOrNull(v, "frame_url", where),
    frame_url_v4: strOrNull(v, "frame_url_v4", where),
    sides,
    tiles: arr(v, "tiles", where).slice(0, 2 * MAX_PAGES).map((t, i) => {
      const tw = `${where}.tiles[${i}]`;
      if (!isObj(t)) throw new ProtocolError(`${tw} is not an object`);
      return {
        page: str(t, "page", tw),
        side: str(t, "side", tw),
        state: str(t, "state", tw),
        reason: strOrNull(t, "reason", tw),
        renders_per_s: num(t, "renders_per_s", tw),
        last_ms: numOrNull(t, "last_ms", tw),
        last_at: numOrNull(t, "last_at", tw),
        done: num(t, "done", tw),
        failed: num(t, "failed", tw),
      };
    }),
    overlay_seq: numOrNull(v, "overlay_seq", where),
    withheld: strOrNull(v, "withheld", where),
  };
}

export function parseRenders(v: unknown): Renders | null {
  if (v === null || v === undefined) return null;
  const w = "renders";
  if (!isObj(v)) throw new ProtocolError(`${w} is not an object`);
  const o = v["overlay"];
  let overlay: RendersOverlay | null = null;
  if (o !== null && o !== undefined) {
    const ow = `${w}.overlay`;
    if (!isObj(o)) throw new ProtocolError(`${ow} is not an object`);
    overlay = { text: strOrNull(o, "text", ow), transform: strOrNull(o, "transform", ow), chromium_only: bool(o, "chromium_only", ow), until: num(o, "until", ow), seq: num(o, "seq", ow) };
  }
  const tr = obj(v, "transforms", w);
  return {
    host: str(v, "host", w),
    pages: arr(v, "pages", w).slice(0, MAX_PAGES).map((p, i) => parseRendersPage(p, `${w}.pages[${i}]`)),
    cpus: num(v, "cpus", w),
    confined: bool(v, "confined", w),
    build: strMap(v["build"], `${w}.build`),
    report: v["report"] === null || v["report"] === undefined ? null : parseRendersReport(v["report"], `${w}.report`),
    report_at: numOrNull(v, "report_at", w),
    frame_url: strOrNull(v, "frame_url", w),
    frame_url_v4: strOrNull(v, "frame_url_v4", w),
    draining: v["draining"] === undefined || v["draining"] === null ? false : bool(v, "draining", w),
    overlay,
    transforms: { both: strList(tr, "both", `${w}.transforms`), chromium_only: strList(tr, "chromium_only", `${w}.transforms`) },
    max_overlay_chars: num(v, "max_overlay_chars", w),
    change_interval_s: num(v, "change_interval_s", w),
  };
}

type StateParts = { [K in keyof FleetState]-?: (o: Obj) => NonNullable<FleetState[K]> | Extract<FleetState[K], null> };

/** Each part of the state from the coordinator's part of the same name, and from nothing else. */
const STATE_PARTS: StateParts = {
  layout: (o) => {
    const lay = isObj(o["layout"]) ? o["layout"] : null;
    if (!lay) return { generation: 0, from_frame: 0 };
    return { generation: num(lay, "generation", "layout"), from_frame: num(lay, "from_frame", "layout"), ...(isObj(lay["ec2"]) ? { ec2: parseRect(obj(lay, "ec2", "layout"), "layout.ec2") } : {}) };
  },
  tiles: (o) => {
    const tiles = arr(o, "tiles", "state").map(parseTile);
    const ids = new Set<string>();
    for (const t of tiles) {
      if (ids.has(t.id)) throw new ProtocolError(`tile id ${t.id} appears twice`);
      ids.add(t.id);
    }
    return tiles;
  },
  image_aspect: (o) => {
    const aspect = numOrNull(o, "image_aspect", "state") ?? DEFAULT_IMAGE_ASPECT;
    if (aspect <= 0) throw new ProtocolError("image_aspect is not positive");
    return aspect;
  },
  fleet: (o) => {
    const fleet = obj(o, "fleet", "state");
    return {
      hosts: arr(fleet, "hosts", "fleet").map((h, i) => {
        const where = `fleet.hosts[${i}]`;
        if (!isObj(h)) throw new ProtocolError(`${where} is not an object`);
        return { name: str(h, "name", where), draining: h["draining"] === true };
      }),
      gpus: num(fleet, "gpus", "fleet"),
      n: num(fleet, "n", "fleet"),
      max_tiles: numOrNull(fleet, "max_tiles", "fleet"),
      power: parsePower(fleet["power"]),
      // Whether the coordinator has a Starts host class; a coordinator that predates the field has none to report.
      starts_class: fleet["starts_class"] === true,
      starts_shortage: isObj(fleet["starts_shortage"]) ? { since: num(fleet["starts_shortage"], "since", "fleet.starts_shortage") } : null,
      starts_boot: isObj(fleet["starts_boot"]) ? { since: num(fleet["starts_boot"], "since", "fleet.starts_boot"), step: str(fleet["starts_boot"], "step", "fleet.starts_boot") } : null,
      starts_machine_rate: typeof fleet["starts_machine_rate"] === "number" ? fleet["starts_machine_rate"] : null,
    };
  },
  borrow: (o) =>
    isObj(o["borrow"])
      ? {
          cap: num(o["borrow"], "cap", "borrow"),
          lent: num(o["borrow"], "lent", "borrow"),
          next_return_at: numOrNull(o["borrow"], "next_return_at", "borrow"),
        }
      : null,
  counters: (o) =>
    isObj(o["counters"])
      ? {
          restores: num(o["counters"], "restores", "counters"),
          restores_last_hour: numOrNull(o["counters"], "restores_last_hour", "counters") ?? 0,
          scrubs: numOrNull(o["counters"], "scrubs", "counters") ?? 0,
        }
      : null,
  failures: (o) =>
    arr(o, "failures", "state").map((f, i) => {
      const where = `failures[${i}]`;
      if (!isObj(f)) throw new ProtocolError(`${where} is not an object`);
      return {
        kind: str(f, "kind", where),
        host: strOrNull(f, "host", where),
        since: numOrNull(f, "since", where),
        sbdf: strOrNull(f, "sbdf", where),
        error: strOrNull(f, "error", where),
      };
    }),
  scene: (o) => parseScene(obj(o, "scene", "state")),
  relaunch_all: (o) => parseRelaunchAll(o["relaunch_all"]),
  races: (o) => parseRaces(o["races"]),
  next_race_at: (o) => numOrNull(o, "next_race_at", "state"),
  cooldown_until: (o) => numOrNull(o, "cooldown_until", "state"),
  scoreboard: (o) => {
    const sb = isObj(o["scoreboard"]) ? o["scoreboard"] : {};
    return {
      fcvm: parseHalfScore(sb["fcvm"], "scoreboard.fcvm"),
      ec2: parseHalfScore(sb["ec2"], "scoreboard.ec2"),
      lambda: parseHalfScore(sb["lambda"], "scoreboard.lambda"),
    };
  },
  nudges: (o) => parseNudges(o["nudges"]),
  viewers: (o) => {
    const viewers = isObj(o["viewers"]) ? o["viewers"] : {};
    return {
      count: typeof viewers["count"] === "number" ? viewers["count"] : 0,
      active: typeof viewers["active"] === "number" ? viewers["active"] : 0,
    };
  },
  actions: (o) =>
    arr(o, "actions", "state").flatMap((a): Action[] => {
      if (!isObj(a)) return [];
      return [
        {
          at: typeof a["at"] === "number" ? a["at"] : 0,
          viewer: typeof a["viewer"] === "string" ? a["viewer"] : null,
          id: typeof a["id"] === "string" ? a["id"] : null,
          name: typeof a["name"] === "string" ? a["name"] : "",
          args: isObj(a["args"]) ? a["args"] : null,
          summary: typeof a["summary"] === "string" ? a["summary"] : null,
          outcome: typeof a["outcome"] === "string" ? a["outcome"] : null,
        },
      ];
    }),
  aggregates: (o) =>
    arr(o, "aggregates", "state").map((a, i): Aggregate => {
      const where = `aggregates[${i}]`;
      if (!isObj(a)) throw new ProtocolError(`${where} is not an object`);
      const half = str(a, "half", where);
      if (half !== "fcvm" && half !== "ec2") throw new ProtocolError(`${where}.half is ${half}`);
      return {
        id: str(a, "id", where),
        half,
        host: strOrNull(a, "host", where),
        rect: parseRect(obj(a, "rect", where), `${where}.rect`),
        frame_url: strOrNull(a, "frame_url", where),
        frame_url_v4: strOrNull(a, "frame_url_v4", where),
        tiles: arr(a, "tiles", where).filter((x): x is string => typeof x === "string"),
      };
    }),
  phones: (o) => parsePhones(o["phones"]),
  potato: (o) => parsePotato(o["potato"]),
  windows: (o) => parseWindows(o["windows"]),
  minecraft: (o) => parseMinecraft(o["minecraft"]),
  renders: (o) => parseRenders(o["renders"]),
  starts: (o) =>
    isObj(o["starts"])
      ? {
          host: strOrNull(o["starts"], "host", "starts"),
          url: strOrNull(o["starts"], "url", "starts"),
          v4_url: strOrNull(o["starts"], "v4_url", "starts"),
          hosts: arr(o["starts"], "hosts", "starts").map(parseStartsHost),
        }
      : null,
};

/** The coordinator's state as it sent it, and what the page read from it. */
export interface ParsedState {
  raw: Obj;
  state: FleetState;
}

/**
 * Read a state. A part that is the same object as in `prev` (applyPatch keeps the ones a patch
 * did not reach) is not read again: the page keeps the object it has.
 */
export function parseState(raw: Obj, prev: ParsedState | null = null): FleetState {
  const read = <K extends keyof FleetState>(k: K): FleetState[K] =>
    prev !== null && raw[k] === prev.raw[k] ? prev.state[k] : (STATE_PARTS[k](raw) as FleetState[K]);
  return Object.fromEntries((Object.keys(STATE_PARTS) as (keyof FleetState)[]).map((k) => [k, read(k)])) as unknown as FleetState;
}

/** One value a patch replaces: the steps to it from the state, and the value. */
export type PatchSet = readonly [path: readonly (string | number)[], value: unknown];

/**
 * The state with a patch's values in their places. `raw` is left as it is, and every object the
 * patch does not reach is the same object in the result. Throws ProtocolError when a path is not
 * in the state: the page does not hold what the coordinator thinks it does.
 */
export function applyPatch(raw: Obj, set: readonly PatchSet[]): Obj {
  // The objects this patch has copied already, which it may change.
  const own = new Set<unknown>();
  const copy = (v: Obj | unknown[]): Obj | unknown[] => {
    if (own.has(v)) return v;
    const c = Array.isArray(v) ? [...v] : { ...v };
    own.add(c);
    return c;
  };
  const out = copy(raw) as Obj;
  for (const [path, value] of set) {
    const where = `patch ${JSON.stringify(path)}`;
    if (path.length === 0) throw new ProtocolError(`${where} names nothing`);
    let at: Obj | unknown[] = out;
    path.forEach((step, i) => {
      if (Array.isArray(at) ? typeof step !== "number" : typeof step !== "string") throw new ProtocolError(`${where} is not in the state`);
      if (!Object.hasOwn(at, step)) throw new ProtocolError(`${where} is not in the state`);
      const holder = at as Record<string | number, unknown>;
      if (i === path.length - 1) {
        holder[step] = value;
        return;
      }
      const next = holder[step];
      if (!isObj(next) && !Array.isArray(next)) throw new ProtocolError(`${where} is not in the state`);
      at = copy(next);
      holder[step] = at;
    });
  }
  return out;
}

function parsePatchSet(v: Obj): PatchSet[] {
  return arr(v, "set", "patch").map((e, i) => {
    if (!Array.isArray(e) || e.length !== 2 || !Array.isArray(e[0]) || !e[0].every((x) => typeof x === "string" || typeof x === "number")) {
      throw new ProtocolError(`patch.set[${i}] is not a path and a value`);
    }
    return [e[0] as (string | number)[], e[1] as unknown] as const;
  });
}

function parseStartsHost(v: unknown, i: number): StartsHost {
  const where = `starts.hosts[${i}]`;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  const kind = str(v, "kind", where);
  if (kind !== "starts" && kind !== "gpu") throw new ProtocolError(`${where}.kind is ${kind}`);
  return { host: str(v, "host", where), kind, url: strOrNull(v, "url", where), v4_url: strOrNull(v, "v4_url", where), ...(typeof v["key"] === "string" ? { key: v["key"] } : {}), rate: typeof v["rate"] === "number" ? v["rate"] : null };
}

function parseMachineHost(v: unknown, i: number): MachineHost {
  const where = `machines.hosts[${i}]`;
  if (!isObj(v)) throw new ProtocolError(`${where} is not an object`);
  const r = v["reading"];
  let reading: MachineReading | null = null;
  if (isObj(r)) {
    const w = `${where}.reading`;
    reading = {
      at: num(r, "at", w),
      cpu_pct: numOrNull(r, "cpu_pct", w),
      mem_used_mib: numOrNull(r, "mem_used_mib", w),
      load1: numOrNull(r, "load1", w),
      net_rx_bps: numOrNull(r, "net_rx_bps", w),
      net_tx_bps: numOrNull(r, "net_tx_bps", w),
      gpu_pct: numOrNull(r, "gpu_pct", w),
    };
  }
  return {
    key: str(v, "key", where),
    modes: arr(v, "modes", where).map((m, j) => {
      const w = `${where}.modes[${j}]`;
      if (!isObj(m)) throw new ProtocolError(`${w} is not an object`);
      return { mode: str(m, "mode", w), vms: numOrNull(m, "vms", w) };
    }),
    instance_type: strOrNull(v, "instance_type", where),
    cpu_model: strOrNull(v, "cpu_model", where),
    cpus: numOrNull(v, "cpus", where),
    mem_total_mib: numOrNull(v, "mem_total_mib", where),
    arch: strOrNull(v, "arch", where),
    gpus: numOrNull(v, "gpus", where),
    gpu_name: strOrNull(v, "gpu_name", where),
    kernel: strOrNull(v, "kernel", where),
    reading,
  };
}

function parseClaim(v: Obj): Claim {
  const w = "claim";
  const phases: Record<string, number> = {};
  if (isObj(v["phases"])) for (const [k, ms] of Object.entries(v["phases"])) if (typeof ms === "number" && Number.isFinite(ms)) phases[k] = ms;
  return {
    id: str(v, "id", w),
    tile: strOrNull(v, "tile", w),
    phase: str(v, "phase", w),
    frame_url: strOrNull(v, "frame_url", w),
    frame_url_v4: strOrNull(v, "frame_url_v4", w),
    clicked_at: num(v, "clicked_at", w),
    first_frame_at: numOrNull(v, "first_frame_at", w),
    expires_at: numOrNull(v, "expires_at", w),
    gpu: strOrNull(v, "gpu", w),
    phases,
    camera: parseCamera(v, "claim"),
    autopilot: bool(v, "autopilot", w),
    ended: strOrNull(v, "ended", w),
    token: strOrNull(v, "token", w),
  };
}

function parseToken(v: Obj, key: string, w: string): Token | null {
  const t = v[key];
  if (t === null || t === undefined) return null;
  if (!isObj(t)) throw new ProtocolError(`${w}.${key} is not an object`);
  return { value: str(t, "value", `${w}.${key}`), expires_at: num(t, "expires_at", `${w}.${key}`) };
}

function parseAdmission(v: Obj): AdmissionMsg {
  const w = "admission";
  const capacity = v["capacity"];
  if (capacity !== null && capacity !== undefined && !(typeof capacity === "number" && Number.isFinite(capacity))) {
    throw new ProtocolError("admission.capacity is not a number");
  }
  return {
    type: "admission",
    seat: strOrNull(v, "seat", w),
    locked: v["locked"] === true,
    reason: strOrNull(v, "reason", w),
    direct: parseToken(v, "direct", w),
    broadcast: parseToken(v, "broadcast", w),
    seat_free: v["seat_free"] === true,
    movable: v["movable"] === true,
    capacity: typeof capacity === "number" ? capacity : null,
    verify: v["verify"] === true,
  };
}

/** Parse one text message from /live, with a snapshot's state read. Throws ProtocolError on anything malformed. */
export function parseServerMsg(text: string): ServerMsg {
  const m = readServerMsg(text);
  return m.type === "snapshot" ? { type: "snapshot", version: m.version, state: parseState(m.raw) } : m;
}

/** Parse one text message from /live, with a snapshot's state as it came. Throws ProtocolError on anything malformed. */
export function readServerMsg(text: string): Exclude<ServerMsg, SnapshotMsg> | RawSnapshotMsg {
  let v: unknown;
  try {
    v = JSON.parse(text);
  } catch {
    throw new ProtocolError("message is not JSON");
  }
  if (!isObj(v)) throw new ProtocolError("message is not an object");
  switch (v["type"]) {
    case "snapshot":
      return { type: "snapshot", version: num(v, "version", "snapshot"), raw: obj(v, "state", "snapshot") };
    case "patch":
      return { type: "patch", version: num(v, "version", "patch"), since: num(v, "since", "patch"), set: parsePatchSet(v) };
    case "hello":
      return { type: "hello", viewer: str(v, "viewer", "hello"), turnstile: strOrNull(v, "turnstile", "hello") };
    case "verified":
      return { type: "verified", ok: v["ok"] === true, reason: strOrNull(v, "reason", "verified") };
    case "claim":
      return { type: "claim", claim: parseClaim(obj(v, "claim", "claim")) };
    case "admission":
      return parseAdmission(v);
    case "pause":
      return { type: "pause" };
    case "receipt": {
      const r: ReceiptMsg = {
        type: "receipt",
        id: str(v, "id", "receipt"),
        outcome: str(v, "outcome", "receipt"),
        version: num(v, "version", "receipt"),
      };
      const reason = strOrNull(v, "reason", "receipt");
      if (reason !== null) r.reason = reason;
      return r;
    }
    case "clock": {
      const c: ClockMsg = { type: "clock", server_unix_ms: num(v, "server_unix_ms", "clock") };
      const echo = numOrNull(v, "client_unix_ms", "clock");
      if (echo !== null) c.client_unix_ms = echo;
      return c;
    }
    case "error":
      return { type: "error", reason: typeof v["reason"] === "string" ? v["reason"] : "" };
    case "machines":
      return {
        type: "machines",
        at: num(v, "at", "machines"),
        hosts: arr(v, "hosts", "machines").map(parseMachineHost),
      };
    case "minecraft_status":
      return {
        type: "minecraft_status",
        host: str(v, "host", "minecraft_status"),
        received_at: numOrNull(v, "received_at", "minecraft_status"),
        t: num(v, "t", "minecraft_status"),
        rows: str(v, "rows", "minecraft_status"),
        cpus: numOrNull(v, "cpus", "minecraft_status"),
        busy: numOrNull(v, "busy", "minecraft_status"),
        mem_total_mib: numOrNull(v, "mem_total_mib", "minecraft_status"),
        mem_used_mib: numOrNull(v, "mem_used_mib", "minecraft_status"),
      };
    default:
      throw new ProtocolError(`unknown message type ${String(v["type"])}`);
  }
}
