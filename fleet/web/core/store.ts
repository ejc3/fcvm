// The page's state and the one function that changes it. Every input (a socket
// message, a sent intent, a tick of the clock, a click) arrives as an event with
// its local time; the reducer has no clock of its own.

import {
  initialClock,
  pingSent,
  clockReceived,
  serverNow,
  type ClockState,
} from "./clock.ts";
import { addHistory, type HistoryEntry } from "./broadcast.ts";
import {
  applyPatch,
  parseState,
  ProtocolError,
  readServerMsg,
  receiptApplied,
  type Admission,
  type CameraKey,
  type Claim,
  type FleetState,
  type IntentMsg,
  type IntentName,
  type MinecraftStatusMsg,
  type ParsedState,
  type ReceiptMsg,
} from "./protocol.ts";
import type { Family, FamilyVia } from "./net.ts";
import type { LagStats } from "./lag.ts";
import { machinesReceived, NO_MACHINES, type MachinesState } from "./machine.ts";

export interface PendingIntent {
  intent: IntentMsg;
  sentAt: number;
  /** Set when the receipt arrives; the intent stays pending until a snapshot at its version does. */
  receipt: ReceiptMsg | null;
}

export interface Notice {
  id: string;
  kind: "refused" | "applied";
  intent: IntentName;
  reason: string | null;
  args: Record<string, unknown>;
  at: number;
}

export interface CameraWatch {
  id: string;
  inputAt: number;
  /** Scene t from which frames show the move: its own key's, once the page has seen it. */
  tEff: number | null;
}

export interface TileFrameStats {
  connected: boolean;
  fps: number;
  newestT: number | null;
  width: number;
  height: number;
  /** The decoded picture's height before the stream's crop (`height` is after it): a phone's whole screen. */
  fullHeight?: number;
  /** Shown dimmed: behind the common time. */
  behind: boolean;
  decodeMs: number | null;
  /** Where its frames' age goes on the page (core/lag.ts), or null before a frame arrives. */
  lag: LagStats | null;
  /** Frame message bytes received since the stream was first opened (the take-over panel's video readout). */
  bytes?: number;
  /** Sockets that closed (or missed their open deadline) since the stream last decoded a frame. */
  failures?: number;
  /** Times the renderer dropped this stream's queue and restarted it at a keyframe (core/stream.ts, RestartCounter). */
  restarts?: number;
  /** Local Unix ms the next socket opens, while the stream waits out its reconnect delay; null otherwise. */
  retryAt?: number | null;
}

export interface FrameStats {
  /** Local Unix ms when the drawer reported: the time newestT and the lag stats are as of. */
  at: number;
  T: number | null;
  tiles: Record<string, TileFrameStats>;
  drawMsP50: number;
  drawMsP95: number;
  rafMsP50: number;
  rafMsP95: number;
  /** Every region the image draws has shown a frame (the live image is whole). */
  allLive: boolean;
  /**
   * The regions behind allLive: `<source id> <base URL>` of every drawn source whose stream
   * has shown a frame. The drawer reports every 500 ms, so a snapshot can open a region
   * this list does not have yet (imageWhole in view.ts).
   */
  live: string[];
  /** The mode the drawer drew when it reported: `live` holds that mode's sources. */
  mode: StreamMode;
  /**
   * New common times drawn per second over the last 2 s: the rate the wall moves at, which is
   * its slowest renderer's (core/sync.ts shows every tile at one time).
   */
  wallFps?: number;
}

/** "broadcast": the one CDN video of the whole wall (core/broadcast.ts). */
export type StreamMode = "direct" | "aggregated" | "broadcast";

export interface UiState {
  /** How this viewer receives the image: the mode it wants (aggregated unless it asks to see every VM). */
  mode: StreamMode;
  /** The mode the canvas is drawing now; it changes when the switch is complete. */
  shownMode: StreamMode;
  focusId: string | null;
  hoverId: string | null;
  /** The tile the keyboard grid has focus on. */
  keyId: string | null;
  /** The pointer is over the image (or a long press is held). */
  pointerOverImage: boolean;
  /** When the pointer last moved over the image (local Unix ms), or null. */
  pointerMovedAt: number | null;
  /** A touch long press is held on a tile. */
  longPress: boolean;
  stats: boolean;
  lightMode: boolean;
  /** The Play drawer is open. */
  drawer: boolean;
  /** The viewer paused the moving picture. */
  paused: boolean;
  /** The wall tile whose GPU this viewer borrowed, while it comes back into the image. */
  returning: string | null;
  /** When the tab was hidden (local Unix ms), or null while it is visible. */
  hiddenSince: number | null;
  /** The frame streams are closed: the tab has been hidden for HIDDEN_PAUSE_MS. */
  suspended: boolean;
  /** The recording is on screen (from asleep until the live image has replaced it). */
  reelOn: boolean;
  /** How this viewer's next message is drawn. */
  textStyle: "lockup" | "skywriting" | "landmark";
}

/**
 * A tab hidden this long stops its frame streams; the coordinator socket stays. The pages look
 * every HIDDEN_CHECK_MS, so the streams are closed before the coordinator gives the tab's seat to
 * another viewer (SEAT_GRACE, 60 s, src/fleet/coord/admission.rs).
 */
export const HIDDEN_PAUSE_MS = 45_000;
export const HIDDEN_CHECK_MS = 10_000;

/**
 * Whether the streams should be closed: hidden for at least the limit, judged
 * from the visibilitychange time, so a throttled background timer that fires
 * late still decides correctly.
 */
export function streamsSuspended(hiddenSince: number | null, now: number, limitMs: number = HIDDEN_PAUSE_MS): boolean {
  return hiddenSince !== null && now - hiddenSince >= limitMs;
}

/** A GPU reading kept for the detail view's history. */
export interface GpuSample {
  at: number;
  temp_c: number | null;
  power_w: number | null;
  util_pct: number | null;
}

/** An action held until this connection is verified. */
export interface QueuedAction {
  name: IntentName;
  args: Record<string, unknown>;
}

export interface TurnstileState {
  /** The site key from hello; null when actions need no verification. */
  sitekey: string | null;
  verified: boolean;
  /** A token was sent and its answer has not come. */
  verifying: boolean;
  error: string | null;
  /** Actions pressed before verification, sent once it succeeds. */
  queued: QueuedAction[];
  /** How many times the widget was started again after a failed check (its React key). */
  attempt: number;
}

export interface OwnGpu {
  /** The claim_gpu intent's id, while its receipt is awaited. */
  requestId: string | null;
  /**
   * The token the page sent with that claim_gpu: the claim's token once it is made, so a page
   * that reconnects before it heard about its claim can still take it back (`resume_claim`).
   */
  requestToken: string | null;
  requestedAt: number | null;
  claim: Claim | null;
  /** Why the coordinator refused the claim. */
  refused: string | null;
  /** A claim_gpu the viewer dismissed before its claim arrived: a claim that comes for it is released. */
  abandoned: string | null;
  /** A claim to release: it arrived for the abandoned request. The client sends release_gpu, then "own-released". */
  release: string | null;
  /**
   * The token of the claim held when the connection dropped, to present on the new one
   * (`resume_claim`): a coordinator that restarted carried the claim over and gives it back;
   * otherwise it ended with the old connection and the resume is refused. Cleared once sent.
   */
  resume: string | null;
  /** The resume_claim intent's id, while its receipt is awaited. */
  resumeId: string | null;
  /**
   * The autopilot as the viewer last set it (the pause button, or a drag that takes the
   * camera), shown until a claim message agrees or the intent is refused.
   */
  autopilot: { id: string; on: boolean } | null;
}

/**
 * The tiling the canvas draws. A new layout generation is drawn only once every
 * tile of it has a frame at or after its `from_frame`; until the frame drawer says
 * so ("gen-shown"), the page lays its overlays out on the tiling still drawn.
 */
export interface ShownLayout {
  gen: number;
  tiles: FleetState["tiles"];
  aggregates: FleetState["aggregates"];
}

export interface ClientState {
  connection: "connecting" | "open" | "closed";
  accepted: FleetState | null;
  version: number;
  /**
   * What this connection has been sent: the state as it came, which the next patch changes, and
   * its version. Null until the connection's first snapshot.
   */
  live: { version: number; raw: ParsedState["raw"] } | null;
  /** What `accepted` was read from, so that a part no patch reached is not read again. */
  parsed: ParsedState | null;
  /** A patch did not fit what this page holds: connect again, which starts from a whole snapshot. */
  resync: boolean;
  pending: PendingIntent[];
  /** Receipts already handled, so a repeated receipt does nothing. */
  handled: string[];
  notices: Notice[];
  clock: ClockState;
  frames: FrameStats | null;
  cameraWatches: CameraWatch[];
  lastInputLatencyMs: number | null;
  protocolErrors: number;
  lastProtocolError: string | null;
  /** Minecraft mode: each host's last status rows (by the host's key), with when they arrived (local ms). */
  minecraftStatus: Record<string, MinecraftStatusMsg & { at: number }>;
  /** The hosts the fleet runs on, from `machines` messages, with their recent CPU use. */
  machines: MachinesState;
  /** The last message the coordinator sent as {type:"error"}. */
  serverError: string | null;
  /** This connection's viewer id, once the coordinator says it. */
  you: string | null;
  turnstile: TurnstileState;
  own: OwnGpu;
  /**
   * The address family the tiles stream over: null until the probe has answered. `probeMs`
   * is how long the winning socket took to open, when `via` is "race".
   */
  net: { family: Family | null; probeMs: number | null; via: FamilyVia | null };
  /** Recent GPU readings per tile, oldest first. */
  gpuHistory: Record<string, GpuSample[]>;
  shownLayout: ShownLayout | null;
  /** How this connection receives the image, from the coordinator's admission message. */
  admission: Admission | null;
  /** With a broadcast, the snapshots of the last HISTORY_MS and when each arrived, for the overlay. */
  history: HistoryEntry[];
  ui: UiState;
}

export type ClientEvent =
  | { type: "socket"; status: "connecting" | "open" | "closed"; at: number }
  | { type: "message"; text: string; at: number }
  | { type: "intent-sent"; intent: IntentMsg; at: number }
  | { type: "ping-sent"; at: number }
  | { type: "frame-stats"; stats: FrameStats }
  | { type: "camera-drawn"; id: string; drawnAt: number }
  | { type: "ui"; patch: Partial<UiState> }
  | { type: "notice-expired"; before: number }
  /** An action pressed before verification. */
  | { type: "queue"; action: QueuedAction }
  | { type: "verify-sent" }
  /** The queued actions were sent. */
  | { type: "queue-sent" }
  | { type: "turnstile-error"; error: string }
  /** The viewer pressed Retry after a failed check: the widget starts again. */
  | { type: "turnstile-retry" }
  /** The viewer closed its own-GPU view, or dismissed a refusal. */
  | { type: "own-closed" }
  /** The client sent release_gpu for own.release. */
  | { type: "own-released"; claim: string }
  /** The probe's answer: the family every tile streams over for this page load. */
  | { type: "family"; family: Family; probeMs: number | null; via: FamilyVia }
  /** The frame drawer now draws this layout generation. */
  | { type: "gen-shown"; gen: number };

const HANDLED_KEPT = 512;
const NOTICES_KEPT = 6;
const WATCHES_KEPT = 32;
/** GPU readings kept per tile: two minutes at the coordinator's two-second cadence. */
export const GPU_HISTORY = 60;

const NO_OWN: OwnGpu = { requestId: null, requestedAt: null, requestToken: null, claim: null, refused: null, abandoned: null, release: null, resume: null, resumeId: null, autopilot: null };
/** What the page says when its claim did not survive the dropped connection. */
export const CLAIM_DROPPED = "The connection dropped, so the GPU went back to the pool.";

/**
 * Whether the viewer's own camera is on autopilot: what the viewer last asked for until
 * the coordinator agrees, else the claim's. Null when there is no claim.
 */
export function ownAutopilot(s: ClientState): boolean | null {
  const c = s.own.claim;
  if (c === null) return null;
  return s.own.autopilot?.on ?? c.autopilot;
}

export function initialState(): ClientState {
  return {
    connection: "connecting",
    accepted: null,
    version: -1,
    live: null,
    parsed: null,
    resync: false,
    pending: [],
    handled: [],
    notices: [],
    clock: initialClock(),
    frames: null,
    cameraWatches: [],
    lastInputLatencyMs: null,
    protocolErrors: 0,
    minecraftStatus: {},
    machines: NO_MACHINES,
    lastProtocolError: null,
    serverError: null,
    you: null,
    turnstile: { sitekey: null, verified: false, verifying: false, error: null, queued: [], attempt: 0 },
    own: NO_OWN,
    net: { family: null, probeMs: null, via: null },
    gpuHistory: {},
    shownLayout: null,
    admission: null,
    history: [],
    ui: {
      mode: "aggregated",
      shownMode: "aggregated",
      focusId: null,
      hoverId: null,
      keyId: null,
      pointerOverImage: false,
      pointerMovedAt: null,
      longPress: false,
      stats: false,
      lightMode: false,
      drawer: false,
      paused: false,
      returning: null,
      hiddenSince: null,
      suspended: false,
      reelOn: false,
      textStyle: "lockup",
    },
  };
}

/** Pending intents whose receipt has been seen and whose version the page has accepted are done. */
function settle(pending: PendingIntent[], version: number): PendingIntent[] {
  return pending.filter((p) => p.receipt === null || p.receipt.version > version);
}

function appendGpu(history: Record<string, GpuSample[]>, st: FleetState, at: number): Record<string, GpuSample[]> {
  let out = history;
  for (const t of st.tiles) {
    if (!t.gpu) continue;
    const h = history[t.id] ?? [];
    const last = h[h.length - 1];
    const same = last && last.temp_c === t.gpu.temp_c && last.power_w === t.gpu.power_w && last.util_pct === t.gpu.util_pct;
    if (same) continue;
    if (out === history) out = { ...history };
    out[t.id] = [...h, { at, temp_c: t.gpu.temp_c, power_w: t.gpu.power_w, util_pct: t.gpu.util_pct }].slice(-GPU_HISTORY);
  }
  return out;
}

/**
 * When a camera intent's move shows: the key the coordinator tagged with the intent's id.
 * The page hears its claim every 200 ms (live.rs `tell_claim`) and a drag drops every key
 * after the moment it is applied, so in a fast burst only the last drag's key reaches the
 * page. A watch whose key the page never saw is dropped once a later one finds its key: its
 * move was replaced, and no other key says when it showed (a later autopilot key times it
 * seconds late, the 11.6 s staging read on 2026-10-30).
 */
function resolveWatches(watches: readonly CameraWatch[], keys: readonly CameraKey[] | null): CameraWatch[] {
  if (!keys) return [...watches];
  const resolved = watches.map((w) => {
    if (w.tEff !== null) return w;
    const k = keys.find((k) => k.intent === w.id);
    return k ? { ...w, tEff: k.t } : w;
  });
  let last = -1;
  resolved.forEach((w, i) => {
    if (w.tEff !== null) last = i;
  });
  return resolved.filter((w, i) => w.tEff !== null || i > last);
}

function protocolError(s: ClientState, err: unknown): ClientState {
  return { ...s, protocolErrors: s.protocolErrors + 1, lastProtocolError: err instanceof ProtocolError ? err.message : "unreadable message" };
}

/** The coordinator's state is now `live`. One the page cannot read leaves the last it could on screen, and the next patch still applies. */
function accept(s: ClientState, live: NonNullable<ClientState["live"]>, at: number): ClientState {
  let accepted: FleetState;
  try {
    accepted = parseState(live.raw, s.parsed);
  } catch (err) {
    return { ...protocolError(s, err), live };
  }
  // The same generation (or the first): overlays follow it at once. A newer one
  // waits until the frame drawer has swapped to it.
  const shownLayout =
    s.shownLayout === null || accepted.layout.generation <= s.shownLayout.gen
      ? { gen: accepted.layout.generation, tiles: accepted.tiles, aggregates: accepted.aggregates }
      : s.shownLayout;
  return {
    ...s,
    live,
    parsed: { raw: live.raw, state: accepted },
    accepted,
    shownLayout,
    version: live.version,
    pending: settle(s.pending, live.version),
    gpuHistory: appendGpu(s.gpuHistory, accepted, at),
    history: s.admission?.broadcast != null ? addHistory(s.history, { at: serverNow(s.clock, at), version: live.version, state: accepted }) : s.history,
  };
}

export function reduce(s: ClientState, e: ClientEvent): ClientState {
  switch (e.type) {
    case "socket":
      return {
        ...s,
        connection: e.status,
        clock: e.status === "open" ? s.clock : { ...s.clock, outstanding: null },
      };
    case "ping-sent":
      return { ...s, clock: pingSent(s.clock, e.at) };
    case "intent-sent": {
      if (s.pending.some((p) => p.intent.id === e.intent.id)) return s;
      const pending = [...s.pending, { intent: e.intent, sentAt: e.at, receipt: null }];
      const cameraWatches =
        e.intent.name === "claim_camera"
          ? [
              ...s.cameraWatches,
              { id: e.intent.id, inputAt: e.at, tEff: null },
            ].slice(-WATCHES_KEPT)
          : s.cameraWatches;
      // Pressing pause or play, or taking the camera with a drag, shows at once.
      const on =
        e.intent.name === "claim_autopilot"
          ? e.intent.args["on"] === true
          : e.intent.name === "claim_camera" && ownAutopilot(s) === true
            ? false
            : null;
      const own =
        e.intent.name === "claim_gpu"
          ? {
              ...NO_OWN,
              requestId: e.intent.id,
              requestedAt: e.at,
              requestToken: typeof e.intent.args["token"] === "string" ? e.intent.args["token"] : null,
            }
          : e.intent.name === "resume_claim"
            ? { ...s.own, resume: null, resumeId: e.intent.id }
            : on !== null
              ? { ...s.own, autopilot: { id: e.intent.id, on } }
              : s.own;
      // Asking for a GPU resumes the picture: the private view's stream has no place in a
      // paused wall's frame choice, and the view hides the Resume button.
      const ui = e.intent.name === "claim_gpu" && s.ui.paused ? { ...s.ui, paused: false } : s.ui;
      return { ...s, pending, cameraWatches, own, ui };
    }
    case "frame-stats":
      return { ...s, frames: e.stats };
    case "camera-drawn": {
      const w = s.cameraWatches.find((x) => x.id === e.id);
      if (!w) return s;
      return {
        ...s,
        cameraWatches: s.cameraWatches.filter((x) => x.id !== e.id),
        lastInputLatencyMs: Math.max(0, e.drawnAt - w.inputAt),
      };
    }
    case "ui":
      return { ...s, ui: { ...s.ui, ...e.patch } };
    case "notice-expired":
      return { ...s, notices: s.notices.filter((n) => n.at >= e.before) };
    case "queue":
      // A claim_gpu already waiting covers this click: a second token would replace the first.
      if (e.action.name === "claim_gpu" && s.turnstile.queued.some((q) => q.name === "claim_gpu")) return s;
      return { ...s, turnstile: { ...s.turnstile, queued: [...s.turnstile.queued, e.action].slice(-8), error: null } };
    case "verify-sent":
      return { ...s, turnstile: { ...s.turnstile, verifying: true, error: null } };
    case "queue-sent":
      return { ...s, turnstile: { ...s.turnstile, queued: [] } };
    case "turnstile-error":
      return { ...s, turnstile: { ...s.turnstile, verifying: false, error: e.error } };
    case "turnstile-retry":
      return { ...s, turnstile: { ...s.turnstile, verifying: false, error: null, attempt: s.turnstile.attempt + 1 } };
    case "gen-shown": {
      const st = s.accepted;
      if (!st || st.layout.generation !== e.gen) return s;
      return { ...s, shownLayout: { gen: st.layout.generation, tiles: st.tiles, aggregates: st.aggregates } };
    }
    case "own-closed":
      // Dismissed while the request is still out: the claim it may yet bring is released when it comes.
      // A resume still waiting for the Turnstile check is dropped with it: sent after the
      // close, it would take back a claim the viewer gave up.
      return {
        ...s,
        own: { ...NO_OWN, abandoned: s.own.requestId !== null && s.own.claim === null ? s.own.requestId : null },
        turnstile: { ...s.turnstile, queued: s.turnstile.queued.filter((q) => q.name !== "resume_claim") },
      };
    case "family":
      // Once per page load: the first answer stands.
      return s.net.family !== null ? s : { ...s, net: { family: e.family, probeMs: e.probeMs, via: e.via } };
    case "own-released":
      return s.own.release === e.claim ? { ...s, own: { ...s.own, release: null, abandoned: null } } : s;
    case "message": {
      let msg;
      try {
        msg = readServerMsg(e.text);
      } catch (err) {
        return protocolError(s, err);
      }
      switch (msg.type) {
        case "clock":
          return { ...s, clock: clockReceived(s.clock, msg.server_unix_ms, e.at, msg.client_unix_ms) };
        case "machines":
          return { ...s, machines: machinesReceived(s.machines, msg.hosts) };
        case "minecraft_status":
          return { ...s, minecraftStatus: { ...s.minecraftStatus, [msg.host]: { ...msg, at: e.at } } };
        case "error":
          return { ...s, serverError: msg.reason };
        case "hello": {
          // A new connection: verification belongs to the connection, so it starts over.
          // A claim the page held is presented again with its token (PROTOCOL.md,
          // `resume_claim`): a coordinator that restarted carried it over and gives it back;
          // otherwise the coordinator ended it when the old connection closed, the resume is
          // refused, and the claim shows as ended. Its frames stop until a claim message
          // says it runs again. Every connection presents it with an intent id of its own: a
          // coordinator that stored an earlier resume and then restarted again has the claim
          // waiting for a viewer once more, and answers a repeated id with its first receipt
          // without binding the claim to this connection.
          const c = s.own.claim;
          const own =
            c !== null && c.phase !== "ended"
              ? c.token !== null
                ? {
                    ...s.own,
                    claim: { ...c, phase: "restoring", frame_url: null, frame_url_v4: null },
                    resume: c.token,
                    resumeId: null,
                  }
                : { ...s.own, claim: { ...c, phase: "ended", frame_url: null, ended: CLAIM_DROPPED } }
              : // A claim asked for and not heard about yet: the coordinator may have made it and
                // restarted before telling this page. Its token takes it back; when the
                // coordinator had not stored it, the request resent on this connection makes it
                // again with the same token, and the resume finds it this connection's already.
                c === null && s.own.requestId !== null && s.own.requestToken !== null
                ? { ...s.own, resume: s.own.requestToken, resumeId: null }
                : s.own;
          return {
            ...s,
            you: msg.viewer,
            // The connection's first snapshot is taken whatever its version: a coordinator that
            // restarted may count from less than this page saw.
            live: null,
            resync: false,
            own,
            turnstile: { ...s.turnstile, sitekey: msg.turnstile, verified: false, verifying: false, error: null },
          };
        }
        case "admission": {
          const { type: _type, ...admission } = msg;
          // With Turnstile on, a connection admitted without a check is verified already: it
          // brought a seat ticket the coordinator holds, or a request that proved itself.
          const verified = s.turnstile.verified || (s.turnstile.sitekey !== null && !admission.verify);
          return { ...s, admission, turnstile: verified === s.turnstile.verified ? s.turnstile : { ...s.turnstile, verified, verifying: false, error: null } };
        }
        case "pause":
          // Hidden since long ago, so the page's own check keeps the streams closed until it is
          // shown. A page shown meanwhile is being admitted again.
          return s.ui.hiddenSince === null ? s : { ...s, ui: { ...s.ui, hiddenSince: 0, suspended: true } };
        case "verified":
          return {
            ...s,
            turnstile: { ...s.turnstile, verified: msg.ok, verifying: false, error: msg.ok ? null : msg.reason ?? "verification failed" },
          };
        case "claim": {
          // Only the claim this page asked for, or the one it holds.
          if (s.own.requestId === null && s.own.claim === null) {
            // The answer to a request the viewer dismissed: give the GPU back.
            if (s.own.abandoned !== null && s.own.release === null && msg.claim.phase !== "ended") return { ...s, own: { ...s.own, release: msg.claim.id } };
            return s;
          }
          if (s.own.claim !== null && s.own.claim.id !== msg.claim.id) return s;
          // A request's claim carries the token the request sent: a message for another claim
          // (a watcher ending an earlier session late) is not this request's answer.
          if (s.own.claim === null && s.own.requestToken !== null && msg.claim.token !== s.own.requestToken) return s;
          const agreed = s.own.autopilot !== null && msg.claim.autopilot === s.own.autopilot.on;
          const own = { ...s.own, requestId: null, claim: msg.claim, autopilot: agreed ? null : s.own.autopilot };
          const cameraWatches = resolveWatches(s.cameraWatches, msg.claim.camera);
          return { ...s, own, cameraWatches };
        }
        case "snapshot": {
          if (s.live !== null && msg.version <= s.live.version) return s; // older or repeated: dropped
          return accept(s, { version: msg.version, raw: msg.raw }, e.at);
        }
        case "patch": {
          try {
            if (s.live?.version !== msg.since) throw new ProtocolError(`a patch from version ${msg.since}, and the page holds ${s.live?.version ?? "none"}`);
            return accept(s, { version: msg.version, raw: applyPatch(s.live.raw, msg.set) }, e.at);
          } catch (err) {
            return { ...protocolError(s, err), live: null, resync: true };
          }
        }
        case "receipt": {
          if (s.handled.includes(msg.id)) return s; // a repeated receipt
          const handled = [...s.handled, msg.id].slice(-HANDLED_KEPT);
          const mine = s.pending.find((p) => p.intent.id === msg.id);
          const applied = receiptApplied(msg);
          let pending = s.pending;
          let notices = s.notices;
          if (mine) {
            pending = applied
              ? settle(
                  s.pending.map((p) => (p.intent.id === msg.id ? { ...p, receipt: msg } : p)),
                  s.version,
                )
              : s.pending.filter((p) => p.intent.id !== msg.id);
            // A word and a stop choice say what happened to them; other actions speak only when refused.
            if (!applied || mine.intent.name === "word" || mine.intent.name === "nudge") {
              notices = [
                ...s.notices,
                {
                  id: msg.id,
                  kind: applied ? ("applied" as const) : ("refused" as const),
                  intent: mine.intent.name,
                  reason: msg.reason ?? null,
                  args: mine.intent.args,
                  at: e.at,
                },
              ].slice(-NOTICES_KEPT);
            }
          }
          const cameraWatches = applied ? s.cameraWatches : s.cameraWatches.filter((w) => w.id !== msg.id);
          let own = s.own;
          if (s.own.resumeId === msg.id) {
            const c = s.own.claim;
            own = {
              ...s.own,
              resumeId: null,
              claim: !applied && c !== null ? { ...c, phase: "ended", frame_url: null, frame_url_v4: null, ended: CLAIM_DROPPED } : c,
            };
            // A request whose claim nobody holds for this page any more: it is over.
            if (!applied && c === null && s.own.requestId !== null) {
              own = { ...own, requestId: null, requestedAt: null, requestToken: null, refused: CLAIM_DROPPED };
            }
          } else if (s.own.requestId === msg.id) {
            // Applied: the claim message (which can come before or after this) ends the request.
            // A resend refused unrecorded (`verify first` on a new connection) does not end it
            // while the page takes its claim back with `resume_claim`: the claim may yet come.
            const recovering = msg.version === 0 && (s.own.resume !== null || s.own.resumeId !== null);
            if (!applied && !recovering) own = { ...s.own, requestId: null, requestedAt: null, refused: msg.reason ?? "refused" };
          } else if (s.own.abandoned === msg.id && !applied) {
            own = { ...s.own, abandoned: null };
          } else if (s.own.autopilot?.id === msg.id && !applied) {
            own = { ...s.own, autopilot: null };
          }
          return { ...s, handled, pending, notices, cameraWatches, own };
        }
      }
    }
  }
}

/** Intents to send again after the socket reopens: those with no receipt yet. */
export function intentsToResend(s: ClientState): IntentMsg[] {
  // A resume belongs to its connection: the next one sends a new one (see "hello").
  return s.pending.filter((p) => p.receipt === null && p.intent.name !== "resume_claim").map((p) => p.intent);
}

/** Camera keys the frame drawer should watch for: drawn T at or past tEff ends the watch. */
export function cameraTargets(s: ClientState): { id: string; tEff: number }[] {
  return s.cameraWatches.flatMap((w) => (w.tEff === null ? [] : [{ id: w.id, tEff: w.tEff }]));
}

/** Build an intent. The id comes from the caller (randomness is an argument). */
export function makeIntent(id: string, name: IntentName, args: Record<string, unknown> = {}): IntentMsg {
  return { type: "intent", id, name, args };
}
