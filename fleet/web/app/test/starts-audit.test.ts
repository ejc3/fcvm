// A second's receipts, as the page gets them (app/_wall/starts-client.ts `fetchAudit`), against a
// mock host: a grant asked for over an open socket, presented in a header, once.
import { getEventListeners } from "node:events";
import { afterEach, expect, it, vi } from "vitest";
import { MockStartsHost } from "../../mock/starts-host.ts";
import { StartsClient } from "../_wall/starts-client.ts";

const hosts: MockStartsHost[] = [];
let client: StartsClient | null = null;
afterEach(async () => {
  client?.stop();
  client = null;
  vi.restoreAllMocks();
  await Promise.all(hosts.splice(0).map((h) => h.stop()));
});

async function newHost(): Promise<{ host: MockStartsHost; url: string }> {
  const host = new MockStartsHost(200);
  hosts.push(host);
  return { host, url: await host.start() };
}

async function serving(urls: string[], token: string | null = null): Promise<StartsClient> {
  client = new StartsClient(null, null, undefined, token);
  client.setHosts(urls.map((url, i) => ({ host: `h${i}`, urls: [url] })));
  client.start();
  await vi.waitFor(() => expect(client!.hasAuditOrigin(urls[0]!)).toBe(true), 30_000);
  // The host's first second can end with no record in it.
  await vi.waitFor(() => expect(client!.state.lastSummary?.verifiedCount ?? 0).toBeGreaterThan(0), 30_000);
  return client;
}

it("each fetch has a grant of its own, in a header and never in the URL", async () => {
  const { url } = await newHost();
  const c = await serving([url]);
  const asked = vi.spyOn(globalThis, "fetch");
  const { secUnix: sec, verifiedCount } = c.state.lastSummary!;
  const first = await c.fetchAudit(url, sec);
  const again = await c.fetchAudit(url, sec);
  expect(first).toBe(again);
  expect(first!.trim().split("\n").length).toBe(verifiedCount);
  const grants = asked.mock.calls.map(([to, init]) => {
    expect(String(to)).toBe(`${url.replace("ws:", "http:").replace("/starts/v1", "")}/starts/audit`);
    return (init!.headers as Record<string, string>)["authorization"];
  });
  expect(new Set(grants).size).toBe(2);
  // A used grant opens nothing.
  const used = await fetch(`${url.replace("ws:", "http:").replace("/starts/v1", "/starts/audit")}`, { headers: { authorization: grants[0]! } });
  expect(used.status).toBe(401);
}, 60_000);

it("a receipt of a host that is not serving is asked for over a socket opened for it, then closed", async () => {
  const [a, b] = [await newHost(), await newHost()];
  const c = await serving([a.url], "v1.9.v-1.mac");
  const sec = c.state.lastSummary!.secUnix;
  c.setHosts([{ host: "b", urls: [b.url] }, { host: "h0", urls: [a.url] }]);
  await vi.waitFor(() => expect(c.state.auditOrigin).toBe(b.url), 30_000);
  await vi.waitFor(() => expect(a.host.open).toBe(0), 30_000);
  a.host.received.length = 0;
  expect(c.hasAuditOrigin(a.url)).toBe(true);
  expect(await c.fetchAudit(a.url, sec)).not.toBeNull();
  expect(a.host.received).toEqual([{ admit: "v1.9.v-1.mac" }, { type: "audit", sec }]);
  await vi.waitFor(() => expect(a.host.open).toBe(0), 30_000);
  expect(b.host.open).toBe(1);
}, 90_000);

it("one second asked for twice at once is one fetch, and leaves no listener on the serving socket", async () => {
  const { host, url } = await newHost();
  const c = await serving([url]);
  const sec = c.state.lastSummary!.secUnix;
  const ws = (c as unknown as { serving: { ws: WebSocket } }).serving.ws;
  const before = getEventListeners(ws, "close").length;
  host.received.length = 0;
  const [one, two] = await Promise.all([c.fetchAudit(url, sec), c.fetchAudit(url, sec)]);
  expect(one).toMatch(/\S/);
  expect(two).toBe(one);
  expect(host.received.filter((m) => (m as { type?: string }).type === "audit")).toEqual([{ type: "audit", sec }]);
  // A second the host does not keep is an empty answer, not a failure.
  expect(await c.fetchAudit(url, 1)).toBe("");
  expect(getEventListeners(ws, "close").length).toBe(before);
}, 60_000);

it("a refused fetch and a host that is gone give nothing", async () => {
  const { host, url } = await newHost();
  const c = await serving([url]);
  const sec = c.state.lastSummary!.secUnix;
  vi.spyOn(globalThis, "fetch").mockResolvedValueOnce(new Response("", { status: 401 }));
  expect(await c.fetchAudit(url, sec)).toBeNull();
  await host.stop();
  expect(await c.fetchAudit(url, sec)).toBeNull();
  expect(c.hasAuditOrigin("ws://192.0.2.1/starts/v1"), "a host that never said it gives receipts").toBe(false);
}, 60_000);
