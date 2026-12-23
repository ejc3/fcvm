import { describe, expect, it } from "vitest";
import {
  forwardedRequest,
  isProxiedPath,
  isStartsProxiedPath,
  liveProxy,
  pageDirectLiveUrl,
  pageDirectStartsUrl,
  pageLiveUrl,
  pageStartsUrl,
  startsProxy,
  upstreamTiming,
  VIEWER_ADDRESS_HEADER,
} from "../live-proxy.ts";

const env = { FLEET_COORD_URL: "wss://coord.example.test/live", FLEET_ACCESS_CLIENT_ID: "id-1", FLEET_ACCESS_CLIENT_SECRET: "secret-1" };

describe("liveProxy", () => {
  it("forwards only with both halves of the service token and a coordinator URL", () => {
    expect(liveProxy(env)).toEqual({ upstream: "https://coord.example.test", clientId: "id-1", clientSecret: "secret-1" });
    expect(liveProxy({ ...env, FLEET_ACCESS_CLIENT_ID: "" })).toBeNull();
    expect(liveProxy({ ...env, FLEET_ACCESS_CLIENT_SECRET: " " })).toBeNull();
    expect(liveProxy({ FLEET_COORD_URL: env.FLEET_COORD_URL })).toBeNull();
    expect(liveProxy({ ...env, FLEET_COORD_URL: "" })).toBeNull();
    expect(liveProxy({ ...env, FLEET_COORD_URL: "ws://127.0.0.1:9000/live" })?.upstream).toBe("http://127.0.0.1:9000");
  });

  it("forwards the page's coordinator paths and nothing else", () => {
    expect(isProxiedPath("/live")).toBe(true);
    expect(isProxiedPath("/poster.jpg")).toBe(true);
    for (const p of ["/agent", "/healthz", "/", "/live/", "/livex", "/media/wall-reel.mp4", "/starts/v1", "/starts/audit"]) {
      expect(isProxiedPath(p)).toBe(false);
    }
    expect(isStartsProxiedPath("/starts/v1")).toBe(true);
    expect(isStartsProxiedPath("/starts/audit")).toBe(true);
    for (const p of ["/live", "/poster.jpg", "/agent", "/starts/v2"]) {
      expect(isStartsProxiedPath(p)).toBe(false);
    }
  });
});

describe("upstreamTiming", () => {
  const answer = (receivedAt: string | null, more: Record<string, string> = {}) => new Headers({ ...(receivedAt === null ? {} : { "x-fleet-received-at": receivedAt }), ...more });

  it("splits the wait at the time the coordinator had the request", () => {
    expect(upstreamTiming(1_000, 21_000, answer("20900"))).toBe("upstream;dur=20000, to-coord;dur=19900");
    expect(upstreamTiming(1_000, 21_000, answer("1100", { "cf-cache-status": "MISS" }))).toBe("upstream;dur=20000, to-coord;dur=100");
  });

  it("keeps the split inside the wait when the clocks differ a little", () => {
    expect(upstreamTiming(1_000, 1_200, answer("900"))).toBe("upstream;dur=200, to-coord;dur=0");
    expect(upstreamTiming(1_000, 1_200, answer("1500"))).toBe("upstream;dur=200, to-coord;dur=200");
  });

  it("gives no split for an answer the coordinator did not stamp", () => {
    expect(upstreamTiming(1_000, 1_200, answer(null))).toBe("upstream;dur=200");
    expect(upstreamTiming(1_000, 1_200, answer("soon"))).toBe("upstream;dur=200");
  });

  it("gives no split when the stamp is another request's", () => {
    // From a cache, however recent.
    expect(upstreamTiming(10_000, 30_000, answer("9900", { "cf-cache-status": "HIT" }))).toBe("upstream;dur=20000");
    expect(upstreamTiming(10_000, 30_000, answer("9900", { age: "3" }))).toBe("upstream;dur=20000");
    // Too far outside the wait for two clocks that differ.
    expect(upstreamTiming(10_000, 30_000, answer("2000"))).toBe("upstream;dur=20000");
    expect(upstreamTiming(10_000, 30_000, answer("40000"))).toBe("upstream;dur=20000");
  });
});

describe("forwardedRequest", () => {
  const proxy = liveProxy(env)!;
  const incoming: [string, string][] = [
    ["Origin", "https://stage.example.test"],
    ["Upgrade", "websocket"],
    ["Sec-WebSocket-Key", "k"],
    ["Cookie", "CF_Authorization=page-session"],
    ["cf-access-jwt-assertion", "page-jwt"],
    ["CF-Access-Client-Id", "caller-id"],
    ["CF-Access-Client-Secret", "caller-secret"],
    ["Host", "stage.example.test"],
    ["x-real-ip", "198.51.100.9"],
    [VIEWER_ADDRESS_HEADER, "198.51.100.66"],
    ["cf-connecting-ip", "203.0.113.7"],
  ];
  const { url, headers } = forwardedRequest(proxy, "/live", "?a=1", incoming);
  const get = (n: string) => headers.filter(([k]) => k.toLowerCase() === n).map(([, v]) => v);

  it("keeps the path, query, Origin and WebSocket headers", () => {
    expect(url).toBe("https://coord.example.test/live?a=1");
    expect(get("origin")).toEqual(["https://stage.example.test"]);
    expect(get("upgrade")).toEqual(["websocket"]);
    expect(get("sec-websocket-key")).toEqual(["k"]);
  });

  it("replaces the viewer's Access credentials with the Worker's service token", () => {
    expect(get("cookie")).toEqual([]);
    expect(get("cf-access-jwt-assertion")).toEqual([]);
    expect(get("host")).toEqual([]);
    expect(get("cf-access-client-id")).toEqual(["id-1"]);
    expect(get("cf-access-client-secret")).toEqual(["secret-1"]);
  });

  it("carries the viewer's address in its own header, never a caller's", () => {
    expect(get(VIEWER_ADDRESS_HEADER)).toEqual(["203.0.113.7"]);
    expect(get("x-real-ip")).toEqual([]);
    expect(forwardedRequest(proxy, "/live", "", [[VIEWER_ADDRESS_HEADER, "198.51.100.9"]]).headers.filter(([k]) => k === VIEWER_ADDRESS_HEADER)).toEqual([]);
  });

});

describe("pageLiveUrl", () => {
  it("is the page's own origin when the Worker forwards", () => {
    expect(pageLiveUrl(env, "stage.example.test", "https")).toBe("wss://stage.example.test/live");
    expect(pageLiveUrl(env, "stage.example.test", null)).toBe("wss://stage.example.test/live");
    expect(pageLiveUrl(env, "127.0.0.1:24110", "http")).toBe("ws://127.0.0.1:24110/live");
  });

  it("is FLEET_COORD_URL when it does not", () => {
    expect(pageLiveUrl({ FLEET_COORD_URL: env.FLEET_COORD_URL }, "stage.example.test", "https")).toBe(env.FLEET_COORD_URL);
    expect(pageLiveUrl(env, null, "https")).toBe(env.FLEET_COORD_URL);
    expect(pageLiveUrl({}, "stage.example.test", "https")).toBe("");
  });
});

describe("pageDirectLiveUrl", () => {
  const direct = "wss://direct.example.test/live";
  it("is FLEET_DIRECT_COORD_URL when the Worker forwards", () => {
    expect(pageDirectLiveUrl({ ...env, FLEET_DIRECT_COORD_URL: direct })).toBe(direct);
  });

  it("is never the coordinator's API host, which has no browser session", () => {
    expect(pageDirectLiveUrl(env)).toBeNull();
  });

  it("is null without the Worker token or with a URL that is not a /live socket", () => {
    expect(pageDirectLiveUrl({ FLEET_COORD_URL: env.FLEET_COORD_URL, FLEET_DIRECT_COORD_URL: direct })).toBeNull();
    for (const bad of ["", "https://direct.example.test/live", "wss://direct.example.test/agent", "wss://direct.example.test/live?x=1"]) {
      expect(pageDirectLiveUrl({ ...env, FLEET_DIRECT_COORD_URL: bad })).toBeNull();
    }
  });
});

describe("startsProxy and pageStartsUrl", () => {
  const startsEnv = {
    ...env,
    FLEET_STARTS_URL: "wss://starts.example.test/starts/v1",
  };

  it("never routes Starts to a remote fleet coord when FLEET_STARTS_URL is unset", () => {
    expect(startsProxy(env)).toBeNull();
    expect(pageStartsUrl(env, "stage.example.test", "https")).toBe("");
    expect(pageStartsUrl({ FLEET_COORD_URL: env.FLEET_COORD_URL }, "stage.example.test", "https")).toBe("");
    expect(pageDirectStartsUrl(env)).toBeNull();
  });

  it("routes Starts to FLEET_STARTS_URL and forwards through Worker when service token is present", () => {
    expect(startsProxy(startsEnv)).toEqual({
      upstream: "https://starts.example.test",
      clientId: "id-1",
      clientSecret: "secret-1",
    });
    expect(pageStartsUrl(startsEnv, "stage.example.test", "https")).toBe("wss://stage.example.test/starts/v1");
    expect(pageStartsUrl({ FLEET_STARTS_URL: startsEnv.FLEET_STARTS_URL }, "stage.example.test", "https")).toBe(
      startsEnv.FLEET_STARTS_URL,
    );
    expect(
      pageDirectStartsUrl({ ...startsEnv, FLEET_DIRECT_STARTS_URL: "wss://starts-direct.example.test/starts/v1" }),
    ).toBe("wss://starts-direct.example.test/starts/v1");
    expect(
      pageDirectStartsUrl({ ...startsEnv, FLEET_DIRECT_STARTS_URL: "wss://starts-direct.example.test/live" }),
    ).toBeNull();
  });

  it("falls back to loopback FLEET_COORD_URL for local mock and dev servers", () => {
    const localEnv = { FLEET_COORD_URL: "ws://127.0.0.1:24200/live" };
    expect(pageStartsUrl(localEnv, "127.0.0.1:24201", "http")).toBe("ws://127.0.0.1:24200/starts/v1");
    const localProxyEnv = {
      FLEET_COORD_URL: "ws://127.0.0.1:24200/live",
      FLEET_ACCESS_CLIENT_ID: "id-1",
      FLEET_ACCESS_CLIENT_SECRET: "secret-1",
    };
    expect(startsProxy(localProxyEnv)?.upstream).toBe("http://127.0.0.1:24200");
    expect(pageStartsUrl(localProxyEnv, "127.0.0.1:24201", "http")).toBe("ws://127.0.0.1:24201/starts/v1");
  });
});
