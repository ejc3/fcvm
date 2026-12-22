// The page's frame socket glue (app/_wall/pages-client.ts) in Node, against a real listener: it
// connects to the names the coordinator publishes in state.renders (never the report's), and a
// connection the host's front closes without a byte (its answer to a ninth connection from one
// IPv4 source) is a failure like any other: the next name at once, then a wait and both again.
import http from "node:http";
import type { Duplex } from "node:stream";
import { afterEach, describe, expect, it, vi } from "vitest";
import { WebSocketServer } from "ws";
import type { Renders } from "../../core/protocol.ts";
import { IMAGE_FETCH_DEADLINE_MS, LINK_SILENT_MS, linkReach } from "../../core/pages-frames.ts";
import { PagesClient } from "../_wall/pages-client.ts";

/** The coordinator's admission in these tests. */
const ADMISSION = "v1.9.v-1.mac";

let server: http.Server | null = null;
let client: PagesClient | null = null;
afterEach(async () => {
  client?.stop();
  client = null;
  if (server) await new Promise<void>((r) => server!.close(() => r()));
  server = null;
});

async function listen(onUpgrade: (socket: Duplex, req: http.IncomingMessage, head: Buffer) => void): Promise<number> {
  server = http.createServer((_q, s) => s.writeHead(404).end());
  server.on("upgrade", (req, socket, head) => {
    socket.on("error", () => {});
    onUpgrade(socket, req, head);
  });
  await new Promise<void>((r) => server!.listen(0, "127.0.0.1", () => r()));
  return (server.address() as { port: number }).port;
}

function renders(port: number): Renders {
  return {
    host: "h1",
    pages: [{ id: "example.com", url: "https://example.com/" }],
    cpus: 40,
    confined: true,
    build: {},
    // the report's own names, which the page must not use
    report: { at: 1, frame_url: `ws://127.0.0.1:${port}/report-v6`, frame_url_v4: `ws://127.0.0.1:${port}/report-v4`, sides: {}, tiles: [], overlay_seq: null, withheld: null },
    report_at: 1,
    frame_url: `ws://127.0.0.1:${port}/frames?n=v6`,
    frame_url_v4: `ws://127.0.0.1:${port}/frames?n=v4`,
    draining: false,
    overlay: null,
    transforms: { both: [], chromium_only: [] },
    max_overlay_chars: 40,
    change_interval_s: 30,
  };
}

const until = async (pred: () => boolean, ms = 5000) => {
  const end = Date.now() + ms;
  while (!pred()) {
    if (Date.now() > end) throw new Error("condition not met in time");
    await new Promise((r) => setTimeout(r, 20));
  }
};

describe("the page's frame socket", () => {
  it("connects to state.renders' names; a close with no response moves on, waits, and tries both again", async () => {
    const paths: string[] = [];
    let accept = false;
    const wss = new WebSocketServer({ noServer: true });
    const port = await listen((socket, req, head) => {
      paths.push(req.url ?? "");
      if (!accept) {
        socket.destroy(); // closed without a byte, as the host's front does
        return;
      }
      wss.handleUpgrade(req, socket, head, (ws) => ws.send(JSON.stringify({ type: "hello", v: 1, pages: [], sides: ["fcvm", "kitesurf"], shot: "/shot" })));
    });
    client = new PagesClient();
    client.update(renders(port), ADMISSION);
    await until(() => client!.getState().link.phase === "waiting");
    expect(client.opens.map((o) => o.family)).toEqual(["v6", "v4"]);
    expect(paths).toEqual(["/frames?n=v6", "/frames?n=v4"]);
    // the wait is over: both names again, from the first
    accept = true;
    await until(() => client!.getState().link.phase === "open");
    expect(client.opens.at(-1)).toEqual({ family: "v6", url: `ws://127.0.0.1:${port}/frames?n=v6` });
    expect(paths.every((p) => p.startsWith("/frames"))).toBe(true);
    wss.close();
  });
});

/** The page's image fetches, each finished by the test. */
class Fetched {
  static made: Fetched[] = [];
  readonly url: string;
  readonly grant: string | undefined;
  readonly signal: AbortSignal;
  private finish!: { ok: (r: Response) => void; no: (e: unknown) => void };
  private constructor(url: string, init: RequestInit) {
    this.url = url;
    this.grant = (init.headers as Record<string, string>)["authorization"]?.replace("Bearer ", "");
    this.signal = init.signal!;
  }
  /** `fetch` as the page calls it: it ends as the test says, or when the page cancels it. */
  static fetch(url: string | URL | Request, init: RequestInit = {}): Promise<Response> {
    const f = new Fetched(String(url), init);
    Fetched.made.push(f);
    return new Promise((ok, no) => {
      f.finish = { ok, no };
      f.signal.addEventListener("abort", () => no(f.signal.reason));
    });
  }
  load(): void {
    this.finish.ok(new Response("an image"));
  }
  answer(status: number): void {
    this.finish.ok(new Response("", { status }));
  }
}
/** The addresses made for loaded images and not let go. */
const addresses = new Set<string>();

function fakeImages(): void {
  vi.stubGlobal("fetch", (url: string, init?: RequestInit) => Fetched.fetch(url, init));
  vi.stubGlobal("Image", class { src = ""; decode = () => Promise.resolve(); });
  let n = 0;
  vi.spyOn(URL, "createObjectURL").mockImplementation(() => {
    const src = `blob:test/${++n}`;
    addresses.add(src);
    return src;
  });
  vi.spyOn(URL, "revokeObjectURL").mockImplementation((src) => void addresses.delete(src));
}

const SHA = (c: string) => c.repeat(64);
const hello = { type: "hello", v: 1, pages: [{ id: "example.com", url: "https://example.com/" }], sides: ["fcvm", "kitesurf"], shot: "/shot" };
let grants = 0;
/** A render with a grant of its own, which ends with the first digit of its image's hash. */
const renderMsg = (over: Record<string, unknown>) => {
  const m = { type: "render", side: "fcvm", page: "example.com", seq: 1, at: 1, ms: 100, ok: true, sha256: SHA("a"), bytes: 1, level: 1, skipped: 0, ...over };
  return JSON.stringify({ grant: `grant-${++grants}-${String(m.sha256)[0]}`, ...m });
};
const fetchedFor = (n: number) => Fetched.made[n]!.grant!.at(-1);

const statsMsg = (at: number) => JSON.stringify({ type: "stats", at, report: { at } });

/** A host that upgrades and lets the test send; returns the open sockets. */
async function host(sayHello = true): Promise<{ port: number; sockets: import("ws").WebSocket[]; upgrades: () => number; heard: string[] }> {
  const heard: string[] = [];
  const wss = new WebSocketServer({ noServer: true });
  const sockets: import("ws").WebSocket[] = [];
  let n = 0;
  const port = await listen((socket, req, head) => {
    n++;
    wss.handleUpgrade(req, socket, head, (ws) => {
      sockets.push(ws);
      ws.on("message", (d) => heard.push(String(d)));
      if (sayHello) ws.send(JSON.stringify(hello));
    });
  });
  return { port, sockets, upgrades: () => n, heard };
}

describe("review fixes: the client", () => {
  afterEach(() => {
    client?.stop();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    Fetched.made = [];
    addresses.clear();
  });

  it("renders for pages outside the roster add no image and start no fetch", async () => {
    fakeImages();
    const h = await host();
    client = new PagesClient();
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1 && client!.getState().link.phase === "open");
    for (let i = 0; i < 10_000; i++) h.sockets[0]!.send(renderMsg({ page: `made-up-${i}`, seq: i }));
    h.sockets[0]!.send(renderMsg({ side: "other", seq: 10_001 }));
    h.sockets[0]!.send(renderMsg({ seq: 10_002 }));
    await until(() => Fetched.made.length === 1);
    await new Promise((r) => setTimeout(r, 200));
    expect(Fetched.made.length).toBe(1);
    expect(Object.keys(client.getState().frames.tiles)).toEqual(["fcvm/example.com"]);
    expect(Object.keys(client.getState().images)).toEqual(["fcvm/example.com"]);
  });

  it("a host that upgrades and closes at once is not retried in a tight loop", async () => {
    let n = 0;
    const wss = new WebSocketServer({ noServer: true });
    const port = await listen((socket, req, head) => {
      n++;
      wss.handleUpgrade(req, socket, head, (ws) => ws.close());
    });
    client = new PagesClient();
    client.update(renders(port), ADMISSION);
    await new Promise((r) => setTimeout(r, 3000));
    // 0.5 s then 1 s then 2 s between rounds of two names: at most three rounds in 3 s
    expect(n).toBeLessThanOrEqual(6);
    expect(n).toBeGreaterThanOrEqual(2);
  });

  it("a socket that opens and stays silent is a failure: after LINK_SILENT_MS the other name, not the same one again", async () => {
    const h = await host();
    client = new PagesClient();
    client.update(renders(h.port), ADMISSION);
    await until(() => client!.opens.length >= 2, LINK_SILENT_MS + 3000);
    expect(client.opens.map((o) => o.family)).toEqual(["v6", "v4"]);
  }, 20_000);

  it("one fetch a tile at a time: a slow first image cannot land over a newer one", async () => {
    fakeImages();
    const h = await host();
    client = new PagesClient();
    client.setWant(500, 0);
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1 && client!.getState().link.phase === "open");
    h.sockets[0]!.send(renderMsg({ seq: 1, sha256: SHA("a") }));
    await until(() => Fetched.made.length === 1);
    h.sockets[0]!.send(renderMsg({ seq: 2, sha256: SHA("b") }));
    await new Promise((r) => setTimeout(r, 100));
    // B waits for A: no second fetch while A is on its way
    expect(Fetched.made.length).toBe(1);
    Fetched.made[0]!.load();
    await until(() => Fetched.made.length === 2);
    expect(fetchedFor(1)).toBe("b");
    Fetched.made[1]!.load();
    await until(() => client!.getState().images["fcvm/example.com"]?.loaded === SHA("b"));
    expect(client.getState().images["fcvm/example.com"]!.failures).toBe(0);
  });

  it("stop, then start again (React's effect, cleanup, effect): it connects", async () => {
    const h = await host();
    client = new PagesClient();
    client.start();
    client.update(renders(h.port), ADMISSION);
    client.stop();
    client.start();
    client.update(renders(h.port), ADMISSION);
    await until(() => client!.getState().link.phase === "open");
  });

  it("stop() drops the image out: its handlers are off, and nothing reaches a listener", async () => {
    fakeImages();
    const h = await host();
    client = new PagesClient();
    client.setWant(500, 0);
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1 && client!.getState().link.phase === "open");
    h.sockets[0]!.send(renderMsg({ seq: 1 }));
    await until(() => Fetched.made.length === 1);
    let heard = 0;
    client.subscribe(() => heard++);
    client.stop();
    expect(Fetched.made[0]!.signal.aborted).toBe(true);
    await new Promise((r) => setTimeout(r, 250));
    expect(heard).toBe(0);
  });

  it("after stop() then start() a tile fetches at once: the fetch from before is not waited for, and its answer is dropped", async () => {
    fakeImages();
    const h = await host();
    client = new PagesClient();
    client.setWant(500, 0);
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1 && client!.getState().link.phase === "open");
    h.sockets[0]!.send(renderMsg({ seq: 1, sha256: SHA("a") }));
    await until(() => Fetched.made.length === 1);
    client.stop();
    client.start();
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 2 && client!.getState().link.phase === "open");
    h.sockets[1]!.send(renderMsg({ seq: 2, at: 2, sha256: SHA("b") }));
    await until(() => Fetched.made.length === 2, 1000);
    // the old fetch was cancelled: its answer is not the pending one's
    expect(Fetched.made[0]!.signal.aborted).toBe(true);
    Fetched.made[0]!.load();
    await new Promise((r) => setTimeout(r, 50));
    expect(client.getState().images["fcvm/example.com"]!.loaded).toBeNull();
    Fetched.made[1]!.load();
    await until(() => client!.getState().images["fcvm/example.com"]?.loaded === SHA("b"));
  });

  it("a fetch that never settles is given up at IMAGE_FETCH_DEADLINE_MS: one failure, and the tile fetches its newest image", async () => {
    fakeImages();
    const h = await host();
    client = new PagesClient();
    client.setWant(500, 0);
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1 && client!.getState().link.phase === "open");
    h.sockets[0]!.send(renderMsg({ seq: 1, sha256: SHA("a") }));
    await until(() => Fetched.made.length === 1);
    for (let i = 2; i < 12; i++) h.sockets[0]!.send(renderMsg({ seq: i, at: i, sha256: SHA(i % 2 ? "c" : "b") }));
    // reports keep the socket, and so the grants, past the deadline
    const keep = setInterval(() => h.sockets[0]!.readyState === 1 && h.sockets[0]!.send(statsMsg(Date.now())), 1000);
    try {
      await until(() => Fetched.made.length === 2, IMAGE_FETCH_DEADLINE_MS + 2000);
      expect(Fetched.made[0]!.signal.aborted).toBe(true);
      expect(fetchedFor(1)).toBe("c");
      expect(client.getState().images["fcvm/example.com"]!.failures).toBe(1);
    } finally {
      clearInterval(keep);
    }
  }, 20_000);

  it("update() after stop() does not connect", async () => {
    const h = await host();
    client = new PagesClient();
    client.stop();
    client.update(renders(h.port), ADMISSION);
    await new Promise((r) => setTimeout(r, 300));
    expect(h.upgrades()).toBe(0);
    expect(client.getState().link.phase).toBe("none");
  });


  it("F2: a host that sends a newer report every second keeps one socket open past LINK_SILENT_MS", async () => {
    const h = await host();
    client = new PagesClient();
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1);
    for (let i = 1; i <= 7; i++) {
      h.sockets[0]!.send(statsMsg(1000 * i));
      await new Promise((r) => setTimeout(r, 1000));
    }
    expect(h.upgrades()).toBe(1);
    expect(client.getState().link.phase).toBe("open");
  }, 20_000);

  it("F5: a fetch that never settles is one failure, and the tile fetches the same hash again with the next render's grant, never the used one", async () => {
    fakeImages();
    const h = await host();
    client = new PagesClient();
    client.setWant(500, 0);
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1 && client!.getState().link.phase === "open");
    // keep the socket alive with reports; no other render
    const keep = setInterval(() => h.sockets[0]!.readyState === 1 && h.sockets[0]!.send(statsMsg(Date.now())), 1000);
    try {
      h.sockets[0]!.send(renderMsg({ seq: 1, sha256: SHA("a") }));
      await until(() => Fetched.made.length === 1);
      await until(() => client!.getState().images["fcvm/example.com"]!.failures === 1, IMAGE_FETCH_DEADLINE_MS + 2000);
      expect(Fetched.made.length).toBe(1);
      h.sockets[0]!.send(renderMsg({ seq: 2, at: 2, sha256: SHA("a") }));
      await until(() => Fetched.made.length === 2);
      expect(fetchedFor(1)).toBe("a");
      expect(Fetched.made[1]!.grant).not.toBe(Fetched.made[0]!.grant);
    } finally {
      clearInterval(keep);
    }
  }, 20_000);

  it("F7: a given-up image's download is cancelled: src cleared at its deadline and at stop()", async () => {
    fakeImages();
    const h = await host();
    client = new PagesClient();
    client.setWant(500, 0);
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1 && client!.getState().link.phase === "open");
    const keep = setInterval(() => h.sockets[0]!.readyState === 1 && h.sockets[0]!.send(statsMsg(Date.now())), 1000);
    try {
      h.sockets[0]!.send(renderMsg({ seq: 1, sha256: SHA("a") }));
      await until(() => Fetched.made.length === 1);
      expect(fetchedFor(0)).toBe("a");
      await until(() => Fetched.made[0]!.signal.aborted, IMAGE_FETCH_DEADLINE_MS + 2000);
      h.sockets[0]!.send(renderMsg({ seq: 2, at: 2 }));
      await until(() => Fetched.made.length === 2);
      expect(Fetched.made[0]!.signal.aborted).toBe(true);
      client.stop();
      expect(Fetched.made[1]!.signal.aborted).toBe(true);
    } finally {
      clearInterval(keep);
    }
  }, 20_000);

  it("F6: no fetch before the host's hello; the render sent again with it starts the fetch", async () => {
    fakeImages();
    const h = await host(false);
    client = new PagesClient();
    client.setWant(500, 0);
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1);
    h.sockets[0]!.send(renderMsg({ seq: 1, sha256: SHA("a") }));
    await new Promise((r) => setTimeout(r, 200));
    expect(Fetched.made.length).toBe(0);
    h.sockets[0]!.send(JSON.stringify(hello));
    h.sockets[0]!.send(renderMsg({ seq: 1, sha256: SHA("a") }));
    await until(() => Fetched.made.length === 1);
  });

  it("F6: new names mid-attempt: the old attempt is closed and the new names are tried at once", async () => {
    const held: Duplex[] = [];
    const stuckPort = await listen((socket) => held.push(socket));
    const stuckServer = server!;
    server = null;
    const h = await host();
    client = new PagesClient();
    client.update(renders(stuckPort), ADMISSION);
    await until(() => held.length === 1);
    client.update(renders(h.port), ADMISSION);
    await until(() => client!.getState().link.phase === "open");
    expect(client.opens.map((o) => o.url)).toEqual([`ws://127.0.0.1:${stuckPort}/frames?n=v6`, `ws://127.0.0.1:${h.port}/frames?n=v6`]);
    for (const x of held) x.destroy();
    await new Promise<void>((r) => stuckServer.close(() => r()));
  });

  it("every socket starts with the coordinator's admission, and an image is asked for with its grant in a header", async () => {
    fakeImages();
    const h = await host(false);
    client = new PagesClient();
    client.setWant(500, 0);
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1);
    await until(() => h.heard.length > 0);
    expect(JSON.parse(h.heard[0]!)).toEqual({ admit: ADMISSION });
    h.sockets[0]!.send(JSON.stringify(hello));
    h.sockets[0]!.send(renderMsg({ seq: 1 }));
    await until(() => Fetched.made.length === 1);
    expect(Fetched.made[0]!.url).toBe(`http://127.0.0.1:${h.port}/shot`);
    expect(Fetched.made[0]!.grant).toMatch(/^grant-\d+-a$/);
    Fetched.made[0]!.load();
    await until(() => client!.getState().images["fcvm/example.com"]!.loadedSrc !== null);
    expect(addresses.has(client.getState().images["fcvm/example.com"]!.loadedSrc!)).toBe(true);
  });

  it("without an admission nothing is opened, losing it closes the socket, and a renewed one keeps it", async () => {
    const h = await host();
    client = new PagesClient();
    client.update(renders(h.port), null);
    await new Promise((r) => setTimeout(r, 200));
    expect(h.upgrades()).toBe(0);
    client.update(renders(h.port), ADMISSION);
    await until(() => client!.getState().link.phase === "open");
    client.update(renders(h.port), "v1.99.v-1.mac");
    await new Promise((r) => setTimeout(r, 200));
    expect([h.upgrades(), h.sockets[0]!.readyState]).toEqual([1, 1]);
    client.update(renders(h.port), null);
    await until(() => h.sockets[0]!.readyState === 3);
    expect(client.getState().link.phase).toBe("none");
  });

  it("a host that refuses the admission reads as one it cannot reach, and is tried again with the newest", async () => {
    const wss = new WebSocketServer({ noServer: true });
    const given: string[] = [];
    const port = await listen((socket, req, head) => {
      wss.handleUpgrade(req, socket, head, (ws) =>
        ws.once("message", (d) => {
          const { admit } = JSON.parse(String(d)) as { admit: string };
          given.push(admit);
          if (admit !== "new") return ws.close(1008, "a direct token is required");
          ws.send(JSON.stringify(hello));
          ws.send(statsMsg(1000));
        }),
      );
    });
    client = new PagesClient();
    client.update(renders(port), "old");
    await until(() => linkReach(client!.getState().link) === "unreachable");
    expect(given).toEqual(["old", "old"]);
    client.update(renders(port), "new");
    await until(() => linkReach(client!.getState().link) === "open");
    expect(given.at(-1)).toBe("new");
  });

  it("a grant is worth nothing once its socket is gone: no fetch uses it, and a refused fetch is one failure", async () => {
    fakeImages();
    const h = await host();
    client = new PagesClient();
    client.setWant(500, 400);
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1 && client!.getState().link.phase === "open");
    h.sockets[0]!.send(renderMsg({ seq: 1 }));
    await until(() => Fetched.made.length === 1);
    Fetched.made[0]!.answer(401);
    await until(() => client!.getState().images["fcvm/example.com"]!.failures === 1);
    // held for the cap, with a grant of the socket that now goes
    h.sockets[0]!.send(renderMsg({ seq: 2, at: 2, sha256: SHA("b") }));
    await until(() => client!.getState().images["fcvm/example.com"]!.grant !== null);
    h.sockets[0]!.close();
    await until(() => h.sockets.length === 2);
    await new Promise((r) => setTimeout(r, 600));
    expect(Fetched.made.length).toBe(1);
    h.sockets[1]!.send(renderMsg({ seq: 2, at: 2, sha256: SHA("b") }));
    await until(() => Fetched.made.length === 2);
    expect(fetchedFor(1)).toBe("b");
  });

  it("an image's address is let go two images later, and every one at stop()", async () => {
    fakeImages();
    const h = await host();
    client = new PagesClient();
    client.setWant(500, 0);
    client.update(renders(h.port), ADMISSION);
    await until(() => h.sockets.length === 1 && client!.getState().link.phase === "open");
    for (const [i, c] of ["a", "b", "c", "d"].entries()) {
      h.sockets[0]!.send(renderMsg({ seq: i + 1, at: i + 1, sha256: SHA(c) }));
      await until(() => Fetched.made.length === i + 1);
      Fetched.made[i]!.load();
      await until(() => client!.getState().images["fcvm/example.com"]!.loaded === SHA(c));
    }
    expect([...addresses]).toEqual(["blob:test/3", "blob:test/4"]);
    client.stop();
    expect(addresses.size).toBe(0);
    expect(client.getState().images).toEqual({});
  });
});
