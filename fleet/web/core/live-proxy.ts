// The coordinator under the page's own origin. On staging, Cloudflare Access gates the page
// host and the coordinator host as two applications, and an Access session cookie belongs
// to one host. A new browser session signs in to the page host only, so the page's
// cross-origin /live upgrade to the coordinator host is answered with Access's 302 to its
// login page, which a WebSocket cannot follow. The Worker that serves the page therefore
// forwards /live and /poster.jpg to the coordinator with a service token the coordinator's
// application admits, and the page connects to its own origin: one Access session.
//
// Without the token (local runs, the mock, a deploy before the token exists) nothing is
// forwarded and the page connects to FLEET_COORD_URL directly, as before.

/** The coordinator's paths the page uses. Nothing else is forwarded, /agent above all. */
export const PROXIED_PATHS: readonly string[] = ["/live", "/poster.jpg"];

/** Paths served by the dedicated Starts demo backend (`fcvm fleet starts-demo`). */
export const STARTS_PROXIED_PATHS: readonly string[] = ["/starts/v1", "/starts/audit"];

export interface LiveProxy {
  /** The coordinator's origin, e.g. https://fleet-api-stage.fcvm.dev. */
  upstream: string;
  clientId: string;
  clientSecret: string;
}

/** The Worker's bindings, or process.env. */
export interface ProxyEnv {
  [binding: string]: unknown;
  FLEET_COORD_URL?: string;
  FLEET_ACCESS_CLIENT_ID?: string;
  FLEET_ACCESS_CLIENT_SECRET?: string;
  FLEET_DIRECT_COORD_URL?: string;
  FLEET_STARTS_URL?: string;
  FLEET_DIRECT_STARTS_URL?: string;
}

function isLoopbackHost(hostPort: string): boolean {
  const host = hostPort.startsWith("[")
    ? hostPort.slice(1, hostPort.indexOf("]")).toLowerCase()
    : hostPort.split(":")[0]!.toLowerCase();
  return host === "127.0.0.1" || host === "localhost" || host === "::1";
}

function rawStartsUrl(env: ProxyEnv): string {
  const explicit = typeof env.FLEET_STARTS_URL === "string" ? env.FLEET_STARTS_URL.trim() : "";
  if (explicit !== "") return explicit;
  // Local dev and Playwright mock servers serve `/starts/v1` on the loopback coordinator port.
  // Remote deployments run `fleet coord` without `/starts/v1`, so Starts stays disabled unless
  // `FLEET_STARTS_URL` is configured explicitly.
  const coord = typeof env.FLEET_COORD_URL === "string" ? env.FLEET_COORD_URL.trim() : "";
  const m = /^(wss?):\/\/([^/?#]+)/i.exec(coord);
  if (!m || !isLoopbackHost(m[2]!)) return "";
  return coord.replace(/\/live(?:\?.*)?$/i, "/starts/v1");
}

/** The forwarding the Worker does, or null when it has no service token or no coordinator. */
export function liveProxy(env: ProxyEnv): LiveProxy | null {
  const id = env.FLEET_ACCESS_CLIENT_ID?.trim() ?? "";
  const secret = env.FLEET_ACCESS_CLIENT_SECRET?.trim() ?? "";
  if (id === "" || secret === "") return null;
  const m = /^(wss?):\/\/([^/?#]+)/i.exec(env.FLEET_COORD_URL ?? "");
  if (!m) return null;
  return { upstream: `${m[1]!.toLowerCase() === "wss" ? "https" : "http"}://${m[2]}`, clientId: id, clientSecret: secret };
}

/** The forwarding the Worker does for `/starts/v1` and `/starts/audit`, or null when unconfigured. */
export function startsProxy(env: ProxyEnv): LiveProxy | null {
  const id = env.FLEET_ACCESS_CLIENT_ID?.trim() ?? "";
  const secret = env.FLEET_ACCESS_CLIENT_SECRET?.trim() ?? "";
  if (id === "" || secret === "") return null;
  const m = /^(wss?):\/\/([^/?#]+)/i.exec(rawStartsUrl(env));
  if (!m) return null;
  return { upstream: `${m[1]!.toLowerCase() === "wss" ? "https" : "http"}://${m[2]}`, clientId: id, clientSecret: secret };
}

/** Whether a request path is one the Worker forwards to the fleet coordinator. */
export function isProxiedPath(pathname: string): boolean {
  return PROXIED_PATHS.includes(pathname);
}

/** Whether a request path is one the Worker forwards to the Starts demo backend. */
export function isStartsProxiedPath(pathname: string): boolean {
  return STARTS_PROXIED_PATHS.includes(pathname);
}

/**
 * The viewer's address, for the coordinator's per-client limits. The Worker's subrequest
 * reaches Cloudflare's front door as a request of its own, so the coordinator sees the
 * Worker's address in CF-Connecting-IP for every viewer; it reads this header instead, and
 * only on a request Access admitted with a service token (src/fleet/coord/live.rs).
 */
export const VIEWER_ADDRESS_HEADER = "x-fleet-viewer-ip";

/** When the coordinator had the request (unix ms), on its answers to PROXIED_PATHS (src/fleet/coord/live.rs). */
export const RECEIVED_AT_HEADER = "x-fleet-received-at";

/**
 * A forwarded request without an answer for this long is reported in the Worker's log. On
 * staging about 370 answers on ten days from 12 to 22 December 2026 came within 0.56 s, and 15
 * on the 23rd took 19.45 to 19.91 s (#2936).
 */
export const SLOW_ANSWER_MS = 3000;

/** How far the coordinator's stamp may lie outside the Worker's wait and still be put down to the two hosts' clocks. */
const CLOCK_TOLERANCE_MS = 1000;

/** The part of an answer's Headers read here. */
interface AnswerHeaders {
  get(name: string): string | null;
}

/** An answer Cloudflare gave from its cache: its stamp is an earlier request's. */
function fromCache(answer: AnswerHeaders): boolean {
  const age = answer.get("age");
  return (age !== null && age !== "0") || /^(HIT|STALE|UPDATING|REVALIDATED)$/i.test(answer.get("cf-cache-status") ?? "");
}

/**
 * Server-Timing for a forwarded request: `upstream`, the whole wait, and `to-coord`, the part
 * before the coordinator had the request (Cloudflare's front door, Access, the tunnel and its
 * connector). The two hosts' clocks can differ a little, so `to-coord` is held between 0 and
 * the whole. It is left out when the stamp is not this request's: an answer without one
 * (Cloudflare's own error page), one from a cache, or a stamp too far outside the wait.
 */
export function upstreamTiming(sentAt: number, answeredAt: number, answer: AnswerHeaders): string {
  const whole = answeredAt - sentAt;
  const upstream = `upstream;dur=${whole}`;
  const stamp = answer.get(RECEIVED_AT_HEADER);
  if (stamp === null || !/^\d+$/.test(stamp) || fromCache(answer)) return upstream;
  const toCoord = Number(stamp) - sentAt;
  if (toCoord < -CLOCK_TOLERANCE_MS || toCoord > whole + CLOCK_TOLERANCE_MS) return upstream;
  return `${upstream}, to-coord;dur=${Math.min(whole, Math.max(0, toCoord))}`;
}

/** What `upstreamTiming` was worked out from, for the Worker's log. */
export function timingSources(sentAt: number, answer: AnswerHeaders): string {
  const of = (name: string) => answer.get(name) ?? "none";
  return `sent at ${sentAt}, received at ${of(RECEIVED_AT_HEADER)}, age ${of("age")}, cache ${of("cf-cache-status")}`;
}

/**
 * Request headers the Worker drops: the viewer's Access credentials for the page host (the
 * coordinator's application has its own, the service token), any Access token or service
 * token a caller sent, the hop's own Host, and any viewer address a caller sent, which the
 * Worker sets itself.
 */
const DROPPED = new Set(["cookie", "host", "cf-access-jwt-assertion", "cf-access-token", "cf-access-client-id", "cf-access-client-secret", "x-real-ip", VIEWER_ADDRESS_HEADER]);

/**
 * The upstream URL and headers for a forwarded request. The rest of the headers pass
 * unchanged: Origin (the coordinator checks it against its allowed origins), Upgrade and the
 * Sec-WebSocket ones. The viewer's CF-Connecting-IP goes in VIEWER_ADDRESS_HEADER.
 */
export function forwardedRequest(proxy: LiveProxy, path: string, search: string, headers: Iterable<[string, string]>): { url: string; headers: [string, string][] } {
  const out: [string, string][] = [];
  let viewer: string | null = null;
  for (const [name, value] of headers) {
    const n = name.toLowerCase();
    if (n === "cf-connecting-ip") viewer = value;
    if (DROPPED.has(n)) continue;
    out.push([name, value]);
  }
  if (viewer !== null) out.push([VIEWER_ADDRESS_HEADER, viewer]);
  out.push(["cf-access-client-id", proxy.clientId], ["cf-access-client-secret", proxy.clientSecret]);
  return { url: `${proxy.upstream}${path}${search}`, headers: out };
}

/**
 * The /live URL the page tries before its own origin, when the Worker forwards: the
 * coordinator's socket on a hostname in the page's own Access application
 * (FLEET_DIRECT_COORD_URL; ejc3/aws fcvm-dev.tf, fleet-api-direct-stage), whose eager
 * redirect cookie gives the browser a session there at sign-in. Unset, the page has only
 * its own origin.
 */
export function pageDirectLiveUrl(env: ProxyEnv): string | null {
  const direct = typeof env.FLEET_DIRECT_COORD_URL === "string" ? env.FLEET_DIRECT_COORD_URL.trim() : "";
  if (liveProxy(env) === null || !/^wss?:\/\/[^/?#]+\/live$/i.test(direct)) return null;
  return direct;
}

/**
 * The /live URL the page connects to: its own origin when the Worker forwards, else
 * FLEET_COORD_URL. `proto` is the page request's scheme ("https" or "http").
 */
export function pageLiveUrl(env: ProxyEnv, host: string | null, proto: string | null): string {
  const direct = typeof env.FLEET_COORD_URL === "string" ? env.FLEET_COORD_URL : "";
  if (liveProxy(env) === null || host === null || host === "") return direct;
  return `${proto === "http" ? "ws" : "wss"}://${host}/live`;
}

/**
 * The `/starts/v1` direct URL tried before the page's own origin when the Worker forwards
 * Starts traffic.
 */
export function pageDirectStartsUrl(env: ProxyEnv): string | null {
  const direct = typeof env.FLEET_DIRECT_STARTS_URL === "string" ? env.FLEET_DIRECT_STARTS_URL.trim() : "";
  if (startsProxy(env) === null || !/^wss?:\/\/[^/?#]+\/starts\/v1$/i.test(direct)) return null;
  return direct;
}

/**
 * The `/starts/v1` URL the Starts view connects to: its own origin when the Worker forwards
 * to the Starts backend, else `FLEET_STARTS_URL` (or a loopback `FLEET_COORD_URL` fallback).
 * Returns `""` when no Starts backend is configured.
 */
export function pageStartsUrl(env: ProxyEnv, host: string | null, proto: string | null): string {
  const raw = rawStartsUrl(env);
  if (raw === "") return "";
  if (startsProxy(env) === null || host === null || host === "") return raw;
  return `${proto === "http" ? "ws" : "wss"}://${host}/starts/v1`;
}
