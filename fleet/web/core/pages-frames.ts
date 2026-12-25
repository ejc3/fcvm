// Pages mode: the renders host's frame socket, version 1 (fleet/PROTOCOL.md, "Pages mode"; until
// the frame server's PR puts the subsection there, the contract written for both PRs). Pure: the
// page's glue (app/_wall/pages-client.ts) opens the sockets, keeps the timers and fetches the
// images; every rule about them is here.

import { reconnectDelayMs } from "./net.ts";
import { MAX_PAGES, parseRendersReport, ProtocolError, type RendersPage, type RendersReport } from "./protocol.ts";

/** The two sides, in the wall's order. */
export const SIDES = ["fcvm", "kitesurf"] as const;
export type Side = (typeof SIDES)[number];

export interface HelloFrame {
  type: "hello";
  v: number;
  pages: RendersPage[];
  sides: string[];
  /** The path every image is fetched from: the grant a render carries says which. */
  shot: string;
  /** When the host sent it (Unix ms, the host's clock); null from a host that does not say. */
  at: number | null;
}

export interface RenderFrame {
  type: "render";
  side: string;
  page: string;
  /** Counts the side's renders. */
  seq: number;
  /** When the answer arrived (Unix ms, the host's clock). */
  at: number;
  ms: number;
  /** Of `ms`, the restore; null for a render with none, and from a host that does not say. */
  restoreMs: number | null;
  ok: boolean;
  sha256: string | null;
  /** What the image is fetched with, once, while this socket is open. */
  grant: string | null;
  bytes: number | null;
  /** The side's renders in flight then. */
  level: number;
  /** Renders of this tile that completed since the last one this connection was sent. */
  skipped: number;
  error: string | null;
}

export interface StatsFrame {
  type: "stats";
  at: number;
  report: RendersReport;
}

/** A tile has had a render out since `since` (Unix ms, the host's clock); null once it has none. */
export interface RenderingFrame {
  type: "rendering";
  side: string;
  page: string;
  since: number | null;
}

export type FrameMsg = HelloFrame | RenderFrame | RenderingFrame | StatsFrame;

type Obj = Record<string, unknown>;
const isObj = (v: unknown): v is Obj => typeof v === "object" && v !== null && !Array.isArray(v);
const SHA_RE = /^[0-9a-f]{64}$/;

function num(o: Obj, k: string, w: string): number {
  const v = o[k];
  if (typeof v !== "number" || !Number.isFinite(v)) throw new ProtocolError(`${w}.${k} is not a number`);
  return v;
}
function str(o: Obj, k: string, w: string): string {
  const v = o[k];
  if (typeof v !== "string") throw new ProtocolError(`${w}.${k} is not a string`);
  return v;
}

/**
 * One text message from the frame socket. Null for a `type` the page does not know (the
 * contract: either end ignores it); fields it does not know are dropped. Throws ProtocolError on a
 * known message that is malformed.
 */
export function parseFrameMsg(text: string): FrameMsg | null {
  let v: unknown;
  try {
    v = JSON.parse(text);
  } catch {
    throw new ProtocolError("frame message is not JSON");
  }
  if (!isObj(v)) throw new ProtocolError("frame message is not an object");
  switch (v["type"]) {
    case "hello": {
      const w = "hello";
      const pages = v["pages"];
      if (!Array.isArray(pages)) throw new ProtocolError("hello.pages is not an array");
      const sides = v["sides"];
      if (!Array.isArray(sides) || sides.some((s) => typeof s !== "string")) throw new ProtocolError("hello.sides is not a list of names");
      // the two sides the page knows, once each, whatever the list's length
      const known = SIDES.filter((x) => (sides as string[]).includes(x));
      return {
        type: "hello",
        v: num(v, "v", w),
        pages: pages.slice(0, MAX_PAGES).map((p, i) => {
          if (!isObj(p)) throw new ProtocolError(`hello.pages[${i}] is not an object`);
          return { id: str(p, "id", `hello.pages[${i}]`), url: str(p, "url", `hello.pages[${i}]`) };
        }),
        sides: known,
        shot: str(v, "shot", w),
        at: typeof v["at"] === "number" && Number.isFinite(v["at"]) ? v["at"] : null,
      };
    }
    case "render": {
      const w = "render";
      const ok = v["ok"];
      if (typeof ok !== "boolean") throw new ProtocolError("render.ok is not true or false");
      const sha = v["sha256"];
      if (sha !== undefined && sha !== null && (typeof sha !== "string" || !SHA_RE.test(sha))) throw new ProtocolError("render.sha256 is not 64 hex digits");
      const bytes = v["bytes"];
      const skipped = v["skipped"];
      const error = v["error"];
      const grant = v["grant"];
      const restore = v["restore_ms"];
      return {
        type: "render",
        side: str(v, "side", w),
        page: str(v, "page", w),
        seq: num(v, "seq", w),
        at: num(v, "at", w),
        ms: num(v, "ms", w),
        restoreMs: typeof restore === "number" && Number.isFinite(restore) && restore >= 0 ? restore : null,
        ok,
        sha256: ok && typeof sha === "string" ? sha : null,
        grant: ok && typeof grant === "string" && grant !== "" ? grant : null,
        bytes: typeof bytes === "number" && Number.isFinite(bytes) ? bytes : null,
        level: num(v, "level", w),
        // At most the marks a tile keeps: more would be dropped anyway, and a count is a loop.
        skipped: typeof skipped === "number" && Number.isInteger(skipped) && skipped > 0 ? Math.min(skipped, MARKS_KEPT) : 0,
        error: typeof error === "string" ? error : null,
      };
    }
    case "rendering": {
      const w = "rendering";
      return { type: "rendering", side: str(v, "side", w), page: str(v, "page", w), since: v["since"] === null ? null : num(v, "since", w) };
    }
    case "stats":
      return { type: "stats", at: num(v, "at", "stats"), report: parseRendersReport(v["report"], "stats.report") };
    default:
      return null;
  }
}

/** The viewer's one message: the least time between two `render` messages of one tile. */
export function wantMessage(perTileMs: number): string {
  return JSON.stringify({ type: "want", per_tile_ms: Math.round(perTileMs) });
}

/**
 * Where images are fetched from: the socket's host and port over HTTPS (HTTP for a `ws:` socket),
 * and the hello's path. Null for a socket address that is not ws or wss. The grant goes in a
 * header, never here: logs and caches keep addresses.
 */
export function shotUrl(socketUrl: string, path: string): string | null {
  const m = /^(wss?):\/\/([^/?#]+)/i.exec(socketUrl);
  if (!m) return null;
  const scheme = m[1]!.toLowerCase() === "wss" ? "https" : "http";
  return `${scheme}://${m[2]}${path.startsWith("/") ? path : `/${path}`}`;
}

// ---- the tile model -------------------------------------------------------------------

/** Marks kept per tile: more than the strip's window holds on the fastest page. */
export const MARKS_KEPT = 48;

export interface Mark {
  /** When the render's answer arrived, the host's clock; a skipped mark has the time of the render after it. */
  at: number;
  ms: number;
  /** Of `ms`, the restore, when the host said. */
  restoreMs: number | null;
  kind: "ok" | "failed" | "skipped";
  /** The render's image; null for a render with none. */
  sha: string | null;
}

export interface TileFrames {
  seq: number;
  at: number;
  ms: number;
  ok: boolean;
  /** The last render's image; null when it failed. */
  sha: string | null;
  /** The image of the last render that succeeded: what the tile shows. */
  lastOkSha: string | null;
  error: string | null;
  level: number;
  marks: Mark[];
}

export interface FramesState {
  hello: HelloFrame | null;
  tiles: Record<string, TileFrames>;
  /** By tile: since when its oldest render out has run (the host's clock), as this connection was told. */
  rendering: Record<string, number>;
  /** The latest `stats` report, and when it arrived (local ms). */
  stats: RendersReport | null;
  statsAt: number | null;
  /** The host's clock minus the local one, from each message's `at`: the largest is the quickest. */
  offsets: number[];
}

const OFFSETS_KEPT = 32;

export function tileKey(side: string, page: string): string {
  return `${side}/${page}`;
}

export function framesInit(): FramesState {
  return { hello: null, tiles: {}, rendering: {}, stats: null, statsAt: null, offsets: [] };
}

function withOffset(s: FramesState, hostAt: number, localNow: number): number[] {
  return [...s.offsets, hostAt - localNow].slice(-OFFSETS_KEPT);
}

/** The host's clock now, from the messages' times; null before any arrived. */
export function hostNowOf(s: FramesState, localNow: number): number | null {
  if (s.offsets.length === 0) return null;
  return localNow + Math.max(...s.offsets);
}

/**
 * One message into the model. `roster`, the coordinator's tiles (`tileKeys` in core/pages.ts),
 * drops a render for any other side or page: the host's messages add nothing the wall does not
 * show.
 */
function isRepeat(prev: TileFrames | undefined, m: RenderFrame): boolean {
  return prev !== undefined && m.seq === prev.seq && m.at === prev.at;
}

/**
 * A report or render made this long before its connection's hello was sent is one the host kept
 * (it sends its latest to every new connection, whatever its age), not news: a page that has kept
 * nothing would otherwise take a stalled host's old report for news once. The host makes a report
 * about once a second.
 */
export const KEPT_BEFORE_HELLO_MS = 5000;

function keptBeforeHello(s: FramesState, at: number): boolean {
  const sent = s.hello?.at ?? null;
  return sent !== null && at < sent - KEPT_BEFORE_HELLO_MS;
}

/**
 * Whether a message is news from the host: a report at a time other than the kept one's, or a render of a
 * roster tile that is not a repeat, made no more than KEPT_BEFORE_HELLO_MS before the connection's
 * hello. Only news keeps a socket alive and counts toward a stable one.
 */
export function frameIsFresh(s: FramesState, m: FrameMsg, roster: ReadonlySet<string> | null): boolean {
  switch (m.type) {
    case "hello":
    case "rendering":
      return false;
    case "stats":
      return (s.stats === null || m.report.at !== s.stats.at) && !keptBeforeHello(s, m.report.at);
    case "render":
      return (roster === null || roster.has(tileKey(m.side, m.page))) && !isRepeat(s.tiles[tileKey(m.side, m.page)], m) && !keptBeforeHello(s, m.at);
  }
}

export function framesReduce(s: FramesState, m: FrameMsg, localNow: number, roster: ReadonlySet<string> | null = null): FramesState {
  switch (m.type) {
    case "hello":
      // A new connection: what an earlier one sent stays until this one replaces it.
      // Not a render under way: the host says those again.
      return { ...s, hello: m, rendering: {} };
    case "rendering": {
      const key = tileKey(m.side, m.page);
      if (roster !== null && !roster.has(key)) return s;
      const { [key]: _, ...others } = s.rendering;
      return { ...s, rendering: m.since === null ? others : { ...others, [key]: m.since } };
    }
    case "stats":
      // The report it has, sent again (the host sends its latest to every new connection whatever
      // its age), renews nothing: a stalled host's report must not read as live. Any other time is
      // news, a lower one too (a replaced host's clock may be behind).
      if (s.stats !== null && m.report.at === s.stats.at) return s;
      return { ...s, stats: m.report, statsAt: localNow, offsets: withOffset(s, m.at, localNow) };
    case "render": {
      const key = tileKey(m.side, m.page);
      if (roster !== null && !roster.has(key)) return s;
      const prev = s.tiles[key];
      const marks: Mark[] = [...(prev?.marks ?? [])];
      // A render this tile already had (the host sends each tile's latest again on a new
      // connection) has its seq and its time: it adds no mark. A lower seq at a later time is a
      // new render from a host whose count started over.
      if (!isRepeat(prev, m)) {
        for (let i = 0; i < m.skipped; i++) marks.push({ at: m.at, ms: m.ms, restoreMs: null, kind: "skipped", sha: null });
        marks.push({ at: m.at, ms: m.ms, restoreMs: m.restoreMs, kind: m.ok ? "ok" : "failed", sha: m.sha256 });
      }
      const tile: TileFrames = {
        seq: m.seq,
        at: m.at,
        ms: m.ms,
        ok: m.ok,
        sha: m.sha256,
        lastOkSha: m.ok && m.sha256 !== null ? m.sha256 : (prev?.lastOkSha ?? null),
        error: m.error,
        level: m.level,
        marks: marks.slice(-MARKS_KEPT),
      };
      return { ...s, tiles: { ...s.tiles, [key]: tile }, offsets: withOffset(s, m.at, localNow) };
    }
  }
}

// ---- images ---------------------------------------------------------------------------
//
// A tile's image fetch. One fetch a tile at a time, each with a token; an answer whose token is
// not the tile's pending one is dropped.
//
// A fetch needs a grant, which each render that succeeded brings and one fetch uses. A tile keeps the
// newest one; the grants of a socket end with it.
//
// | the fetch                                   | the tile                                                         |
// |---------------------------------------------|------------------------------------------------------------------|
// | settles in time (loads)                     | shows it; failures 0; free for the next hash under the cap       |
// | settles in time (errors, a refusal among them) | keeps what it shows; one failure; free, the hash again under the cap with the next render's grant |
// | given up (deadline or stop)                  | its request cancelled                                             |
// | never settles                               | at IMAGE_FETCH_DEADLINE_MS: cancelled, one failure, free           |
// | settles after a newer hash arrived          | shows the one it fetched; the newer one is fetched under the cap  |
// | settles or errors after its deadline        | nothing (its token is no longer pending)                          |
// | settles after stop()                         | nothing (stop drops every image and its address)                  |
// | cannot start (no hello, no open socket, no grant) | nothing is out; the tile's latest render, sent again with a grant on the next connection, starts it |

export interface TileImage {
  /** The image the tile should show: its last render that succeeded. */
  want: string | null;
  /** The grant to fetch `want` with, until a fetch uses it or its socket ends. */
  grant: string | null;
  /** The image the page last asked for, and when (local ms). */
  shown: string | null;
  fetchedAt: number | null;
  /** The last image that loaded, and the last that did not. */
  loaded: string | null;
  failed: string | null;
  /** The address of `loaded`: what the tile draws. */
  loadedSrc: string | null;
  /** Fetches that failed in a row (a network error, a 404 once the tile moved on, or no answer by the deadline); 0 after one loads. */
  failures: number;
  /** The fetch out now: its hash, its token, and when it is given up. */
  pending: { sha: string; token: number; until: number } | null;
}

export const NO_IMAGE: TileImage = { want: null, grant: null, shown: null, fetchedAt: null, loaded: null, failed: null, loadedSrc: null, failures: 0, pending: null };

/** Failed fetches in a row after which a tile that has an image says it cannot reach it. */
export const IMAGE_FAILURES_SAID = 3;

/**
 * A fetch with no answer by then is given up. The cap between two fetches of a tile is 1 s (3 s
 * on a phone); an image of 17 to 160 KB that takes eight times the phone's cap is lost.
 */
export const IMAGE_FETCH_DEADLINE_MS = 8000;

/**
 * Which image to fetch now: a hash the tile does not show yet, or the one whose fetch failed, no
 * sooner than `capMs` after the last fetch, and none while one is out (`at` is then its deadline).
 * With nothing to fetch now, `at` is when the next one may go (null: nothing waits).
 */
export function imageDue(img: TileImage, now: number, capMs: number): { sha: string | null; at: number | null } {
  if (img.pending !== null) return { sha: null, at: img.pending.until };
  // nothing new, unless the last fetch of it failed: then it is tried again at its next turn
  if (img.want === null || (img.want === img.shown && img.failed !== img.want)) return { sha: null, at: null };
  // nothing to fetch it with: the tile's next render brings a grant
  if (img.grant === null) return { sha: null, at: null };
  if (img.fetchedAt === null || now - img.fetchedAt >= capMs) return { sha: img.want, at: now };
  return { sha: null, at: img.fetchedAt + capMs };
}

/** A fetch of `sha` goes out with `token`. */
export function imageFetched(img: TileImage, sha: string, token: number, now: number): TileImage {
  return { ...img, grant: null, shown: sha, fetchedAt: now, pending: { sha, token, until: now + IMAGE_FETCH_DEADLINE_MS } };
}

/** A fetch's answer; dropped unless `token` is the pending one. */
export function imageSettled(img: TileImage, token: number, result: "load" | "error", src: string | null): TileImage {
  const p = img.pending;
  if (p === null || p.token !== token) return img;
  if (result === "load") return { ...img, loaded: p.sha, loadedSrc: src, failed: img.failed === p.sha ? null : img.failed, failures: 0, pending: null };
  return { ...img, failed: p.sha, failures: img.failures + 1, pending: null };
}

/** At or past its deadline, the pending fetch is given up as one failure. */
export function imageExpire(img: TileImage, now: number): TileImage {
  const p = img.pending;
  if (p === null || now < p.until) return img;
  return { ...img, failed: p.sha, failures: img.failures + 1, pending: null };
}

/** The socket ended: the grants it brought open nothing any more. */
export function imageUngranted(img: TileImage): TileImage {
  return img.grant === null ? img : { ...img, grant: null };
}

// ---- the socket ------------------------------------------------------------------------

export type LinkFamily = "v6" | "v4";

export interface LinkUrls {
  v6: string | null;
  v4: string | null;
}

/*
 * The socket's attempts. Each attempt uses one name; the names of a round are tried in order (the
 * family that last held a stable socket first, else IPv6, then IPv4), and a round in which every
 * name failed ends with a wait of reconnectDelayMs(round) before the next. A host with one name
 * has a round of one attempt. New names (update) start a new round on them at once.
 *
 * | the attempt                                                   | next                                             | round        | the page shows (linkReach)                     |
 * |---------------------------------------------------------------|--------------------------------------------------|--------------|------------------------------------------------|
 * | handshake fails (refused, closed with no response)            | the other name at once; after the last, the wait | kept, +1 after a wait | connecting in round 0, then unreachable |
 * | opens, the host refuses its admission (1008, nothing sent)    | as a failure                                     | kept         | as a failure; never open                        |
 * | handshake not answered within frameOpenDeadlineMs(round)      | as a failure                                     | kept         | as a failure                                    |
 * | opens, closes before fresh messages spanned STABLE_OPEN_MS    | as a failure                                     | kept         | as a failure; open only after a fresh message   |
 * | opens, no fresh message for LINK_SILENT_MS (closed by us)     | as a failure                                     | kept         | as a failure; never open                        |
 * | opens, only messages it has already (a stalled host's latest) | as a failure (they are not fresh)                | kept         | as a failure; never open                        |
 * | opens, fresh messages for STABLE_OPEN_MS, then closes         | the same name at once                            | starts at 0  | open from the first fresh message, then connecting |
 * | opens, fresh messages for STABLE_OPEN_MS, then silent         | the same name at once                            | starts at 0  | as above                                        |
 *
 * Fresh: a report at a time other than the one kept, or a render that is not a repeat, made no
 * more than KEPT_BEFORE_HELLO_MS before the connection's hello (frameIsFresh). linkReach: "open" only for an open socket that has delivered a fresh message;
 * "connecting" for an attempt before any round has failed; "unreachable" once a round has failed,
 * through every following attempt, until a fresh message arrives (the round stays above 0 until a
 * socket has been stable, and only news makes one stable). Tiles and the centre read it:
 * open, the host's live figures and images; connecting, the images they have, "Waiting for the
 * first render" on tiles with none, /live's figures with their age; unreachable, "Cannot reach this
 * tile. Trying again." on every tile and in the centre, over the last image dimmed, with /live's
 * figures and their age.
 */
export interface LinkState {
  phase: "none" | "connecting" | "open" | "waiting";
  family: LinkFamily | null;
  url: string | null;
  /** Where in this round's order of families the attempt is. */
  index: number;
  /** Rounds in which every name failed, since the socket was last open. */
  round: number;
  /** While waiting: when the next round starts (local ms). */
  until: number | null;
  /** The family that opened last: tried first. */
  preferred: LinkFamily | null;
  /** When the phase began (local ms). */
  since: number;
  /** While open: the first and the last fresh message (local ms), or null before one. */
  freshFrom: number | null;
  freshLast: number | null;
}

export function linkInit(): LinkState {
  return { phase: "none", family: null, url: null, index: 0, round: 0, until: null, preferred: null, since: 0, freshFrom: null, freshLast: null };
}

/** The families to try, in order: the one that opened last, else IPv6 before IPv4; only those with a name. */
export function linkOrder(urls: LinkUrls, preferred: LinkFamily | null): LinkFamily[] {
  const base: LinkFamily[] = preferred === "v4" ? ["v4", "v6"] : ["v6", "v4"];
  return base.filter((f) => urls[f] !== null);
}

function attemptAt(s: LinkState, urls: LinkUrls, index: number, round: number, now: number): LinkState {
  const order = linkOrder(urls, s.preferred);
  const family = order[index];
  if (family === undefined) return { ...linkInit(), preferred: s.preferred, since: now };
  return { ...s, phase: "connecting", family, url: urls[family], index, round, until: null, since: now, freshFrom: null, freshLast: null };
}

/** Start connecting, or start over with new names: a new round, from the first. */
export function linkStart(s: LinkState, urls: LinkUrls, now: number): LinkState {
  return attemptAt(s, urls, 0, 0, now);
}

/**
 * A socket whose fresh messages have spanned this long has worked: its close starts the names over
 * at once, its family first. Any other close is a failure, and the round's waits apply.
 */
export const STABLE_OPEN_MS = 5000;
/**
 * An open socket with no fresh message for this long is closed by the page. The host sends its
 * report about once a second.
 */
export const LINK_SILENT_MS = 5000;

/** The round of failures and the order of names are kept until the socket has proved stable (linkClosed). */
export function linkOpened(s: LinkState, now: number): LinkState {
  return { ...s, phase: "open", until: null, since: now, freshFrom: null, freshLast: null };
}

/** A fresh message on the open socket. */
export function linkHeard(s: LinkState, now: number): LinkState {
  if (s.phase !== "open") return s;
  return { ...s, freshFrom: s.freshFrom ?? now, freshLast: now };
}

/** When the page closes the open socket for silence: LINK_SILENT_MS after its last fresh message, or after it opened. */
export function linkSilentAt(s: LinkState): number | null {
  if (s.phase !== "open") return null;
  return (s.freshLast ?? s.since) + LINK_SILENT_MS;
}

function stable(s: LinkState): boolean {
  return s.freshFrom !== null && s.freshLast !== null && s.freshLast - s.freshFrom >= STABLE_OPEN_MS;
}

/** The attempt failed, or did not open in time: the next name at once, or a wait after the last. */
export function linkFailed(s: LinkState, urls: LinkUrls, now: number): LinkState {
  const order = linkOrder(urls, s.preferred);
  if (s.index + 1 < order.length) return attemptAt(s, urls, s.index + 1, s.round, now);
  if (order.length === 0) return { ...linkInit(), preferred: s.preferred, since: now };
  return { ...s, phase: "waiting", family: null, url: null, until: now + reconnectDelayMs(s.round), round: s.round + 1, since: now };
}

/** The wait is over: the next round. */
export function linkRetry(s: LinkState, urls: LinkUrls, now: number): LinkState {
  return attemptAt(s, urls, 0, s.round, now);
}

/** An open socket closed (by the host, or by the page for silence): see the table above. */
export function linkClosed(s: LinkState, urls: LinkUrls, now: number): LinkState {
  if (stable(s)) return attemptAt({ ...s, preferred: s.family }, urls, 0, 0, now);
  return linkFailed(s, urls, now);
}

/** One message from the socket: the model, and the link told when it was news. */
export function pagesStep(st: { frames: FramesState; link: LinkState }, m: FrameMsg, now: number, roster: ReadonlySet<string> | null): { frames: FramesState; link: LinkState } {
  const fresh = frameIsFresh(st.frames, m, roster);
  return { frames: framesReduce(st.frames, m, now, roster), link: fresh ? linkHeard(st.link, now) : st.link };
}

/**
 * What a tile can say of the socket: `connecting` before the first round of names has failed,
 * `unreachable` after it, `open`, or `none` without a name to connect to.
 */
export function linkReach(s: LinkState): "none" | "connecting" | "open" | "unreachable" {
  if (s.phase === "none") return "none";
  if (s.phase === "open" && s.freshFrom !== null) return "open";
  // A failed round leaves round above 0, and only a stable socket (one with news) sets it back.
  if (s.phase === "waiting" || s.round > 0) return "unreachable";
  return "connecting";
}

/** Where a tile's image is fetched from: the open socket's name and the hello's path; none before both. */
export function shotBase(frames: FramesState, link: LinkState): string | null {
  if (link.phase !== "open" || link.url === null || frames.hello === null) return null;
  return shotUrl(link.url, frames.hello.shot);
}
