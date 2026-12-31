import { afterEach, describe, expect, it } from "vitest";
import { WebSocket } from "ws";
import { MockStartsHost } from "../../mock/starts-host.ts";
import { sceneNamed } from "../../core/starts-scenes.ts";
import { StartsClient } from "../_wall/starts-client.ts";

// What the page shows and asks for around the host's default board: before its first keyframe,
// and when its socket blips and the host, with nobody else watching, goes back to the default.

const hosts: MockStartsHost[] = [];
const clients: StartsClient[] = [];

afterEach(async () => {
  for (const c of clients.splice(0)) c.stop();
  for (const h of hosts.splice(0)) await h.stop();
});

async function open(opts: ConstructorParameters<typeof MockStartsHost>[1] = {}) {
  const host = new MockStartsHost(200, opts);
  hosts.push(host);
  const client = new StartsClient(await host.start(), null);
  clients.push(client);
  return { host, client };
}

/** Resolve at the first HUD update, or now, at which `met` holds; the guard only ends a hang. */
function until(client: StartsClient, what: string, met: () => boolean): Promise<void> {
  return new Promise((resolve, reject) => {
    if (met()) return resolve();
    const guard = setTimeout(() => reject(new Error(`never happened: ${what}`)), 15_000);
    const off = client.subscribeHud(() => {
      if (!met()) return;
      clearTimeout(guard);
      off();
      resolve();
    });
  });
}

const identity = (c: StartsClient) => [c.state.mode, c.state.sceneId, c.state.ramDiskMode, c.state.audioSyncActive];
const chosen = (host: MockStartsHost) => host.received.filter((m) => m["type"] !== "sync").map((m) => m["type"]);
/** A summary of a second at least two past the newest one now: the stream has moved on. */
function later(client: StartsClient): Promise<void> {
  const from = client.state.lastSummary?.secUnix ?? 0;
  return until(client, "two more seconds of stream", () => (client.state.lastSummary?.secUnix ?? 0) >= from + 2);
}

/** Drop every socket of the host and wait for the page's next one; `meanwhile` runs between. */
async function blip(host: MockStartsHost, client: StartsClient, meanwhile: () => void | Promise<void> = () => {}): Promise<void> {
  const gone = until(client, "the socket closes", () => !client.connected);
  host.dropConnections();
  await gone;
  await meanwhile();
  await until(client, "the page reconnects", () => client.connected);
}

describe("StartsClient and the default board", () => {
  it("shows Show and New Year while no keyframe has arrived, and asks the host for nothing", async () => {
    const { host, client } = await open({ silent: true });
    client.start();
    await until(client, "connected", () => client.connected);
    expect(identity(client).slice(0, 2)).toEqual(["show", 6]);
    expect(chosen(host)).toEqual([]);
  });

  it("keeps a lone viewer's choices across a blip, and never shows the default meanwhile", async () => {
    const { host, client } = await open();
    client.start();
    await until(client, "the first keyframe", () => client.state.appliedBoardMode === "show");
    client.sendMode("ping");
    client.sendRamDisk(false);
    client.sendAudioSync(true);
    await until(client, "the choices", () => client.state.mode === "ping" && !client.state.ramDiskMode && client.state.audioSyncActive);
    const seen = new Set<string>();
    client.subscribeHud(() => seen.add(JSON.stringify(identity(client))));
    host.received.length = 0;
    await blip(host, client);
    await later(client);
    expect([...seen]).toEqual([JSON.stringify(["ping", 6, false, true])]);
    expect(client.state.appliedBoardMode).toBe("ping");
    expect(chosen(host).sort()).toEqual(["audio_sync", "mode", "ram_disk"]);
  });

  it("asks for nothing after a blip when the viewer was on the default", async () => {
    const { host, client } = await open();
    client.start();
    await until(client, "the first keyframe", () => client.state.appliedBoardMode === "show");
    await blip(host, client);
    await later(client);
    expect(identity(client).slice(0, 2)).toEqual(["show", 6]);
    expect(chosen(host)).toEqual([]);
  });

  it("takes a board somebody else chose during its blip, as it did before", async () => {
    // A host that keeps its board when a viewer arrives: another viewer's, or an older host's.
    const { host, client } = await open({ mode: "ping", resetWhenAlone: false });
    client.start();
    await until(client, "the first keyframe", () => client.state.appliedBoardMode === "ping");
    expect(chosen(host)).toEqual([]);
    await blip(host, client, () => host.choose({ type: "mode", mode: "remember" }));
    await later(client);
    expect(client.state.mode).toBe("remember");
    expect(chosen(host)).toEqual([]);
  });
});

describe("StartsClient, back after a blip to a default board that others are watching", () => {
  for (const [host_, opts] of [
    ["a host that resets for a lone viewer", {}],
    ["a host from before the reset", { resetWhenAlone: false }],
  ] as const) {
    it(`takes it and switches nobody: ${host_}`, async () => {
      const { host, client } = await open(opts);
      client.start();
      await until(client, "the first keyframe", () => client.state.appliedBoardMode === "show");
      client.sendMode("ping");
      await until(client, "Ping", () => client.state.mode === "ping");
      host.received.length = 0;
      // While the page is away somebody else watches, and the board is Show on New Year.
      let other: WebSocket | null = null;
      await blip(host, client, async () => {
        other = new WebSocket(client.url);
        await new Promise((resolve) => other!.once("message", resolve));
        host.choose({ type: "mode", mode: "show" });
      });
      await later(client);
      expect([client.state.mode, client.state.sceneId]).toEqual(["show", 6]);
      expect(chosen(host)).toEqual([]);
      other!.close();
    });
  }
});

describe("StartsClient and its own wish for the beat", () => {
  /** Another viewer's socket, open once its first keyframe is in. */
  async function watcher(client: StartsClient): Promise<WebSocket> {
    const ws = new WebSocket(client.url);
    await new Promise((resolve) => ws.once("message", resolve));
    return ws;
  }

  it("asks again after a blip while others watch, since the host dropped it with the socket", async () => {
    const { host, client } = await open();
    client.start();
    await until(client, "the first keyframe", () => client.state.appliedBoardMode === "show");
    client.sendAudioSync(true);
    await until(client, "the beat", () => client.state.audioSyncActive);
    host.received.length = 0;
    let other: WebSocket | null = null;
    await blip(host, client, async () => {
      other = await watcher(client);
    });
    // Frames the host sent before it heard the wish may still come, so its answer is what is awaited.
    await until(client, "the wish at the host", () => chosen(host).length > 0);
    await later(client);
    await until(client, "the beat again", () => client.state.audioSyncActive);
    expect(chosen(host)).toEqual(["audio_sync"]);
    other!.close();
  });

  it("does not take over somebody else's wish when the host resets for it", async () => {
    const { host, client } = await open();
    client.start();
    await until(client, "the first keyframe", () => client.state.appliedBoardMode === "show");
    host.choose({ type: "audio_sync", enabled: true });
    await until(client, "their beat", () => client.state.audioSyncActive);
    host.received.length = 0;
    await blip(host, client);
    await later(client);
    expect(client.state.audioSyncActive).toBe(false);
    expect(chosen(host)).toEqual([]);
  });
});

describe("StartsClient and the scenes a host holds for the beat", () => {
  const scenes = (c: StartsClient) => c.getHud().beatScenes;

  it("takes them from the host, and assumes Christmas and Fireworks of a host that does not say", async () => {
    const newer = await open();
    newer.client.start();
    await until(newer.client, "the host's scenes", () => scenes(newer.client)?.length === 4);
    expect(scenes(newer.client)).toEqual([1, 2, 3, 6]);
    const older = await open({ beatScenes: null });
    older.client.start();
    await later(older.client);
    expect(scenes(older.client)).toEqual([1, 3]);
  });
});

describe("StartsClient and the host its board comes from", () => {
  it("names the old host until the new one has sent a board", async () => {
    const first = new MockStartsHost(200);
    const second = new MockStartsHost(200, { silent: true });
    hosts.push(second);
    const client = new StartsClient(null, null);
    clients.push(client);
    client.setHosts([
      { host: "first", urls: [await first.start()] },
      { host: "second", urls: [await second.start()] },
    ]);
    client.start();
    await until(client, "a board from the first host", () => client.state.lastSummary !== null);
    expect(client.servingHost()).toBe("first");
    const gone = until(client, "the socket closes", () => !client.connected);
    await first.stop();
    await gone;
    expect(client.servingHost(), "between sockets the board is still the first's").toBe("first");
    await until(client, "the second host's socket opens", () => client.connected);
    expect(client.servingHost()).toBe("first");
  });
});

describe("StartsClient, a move to a host whose board somebody chose", () => {
  /** A page that shows Show on its first host, and a second host that another viewer has put in Ping. */
  async function twoHosts() {
    const first = new MockStartsHost(200);
    const second = new MockStartsHost(200);
    hosts.push(second);
    const urls = [await first.start(), await second.start()] as const;
    const other = new WebSocket(urls[1]);
    await new Promise((resolve) => other.once("message", resolve));
    second.choose({ type: "mode", mode: "ping" });
    const client = new StartsClient(null, null);
    clients.push(client);
    client.setHosts([
      { host: "first", urls: [urls[0]] },
      { host: "second", urls: [urls[1]] },
    ]);
    client.start();
    await until(client, "a board from the first host", () => client.state.lastSummary !== null);
    expect(client.state.mode).toBe("show");
    return { first, second, other, client };
  }

  it("takes their board when this viewer pressed nothing", async () => {
    const { first, second, other, client } = await twoHosts();
    await first.stop();
    await until(client, "the second host's board", () => client.servingHost() === "second");
    await later(client);
    expect(chosen(second)).toEqual([]);
    expect(client.state.mode).toBe("ping");
    other.close();
  });

  it("keeps what this viewer pressed", async () => {
    const { first, second, other, client } = await twoHosts();
    client.sendMode("remember");
    await until(client, "the viewer's mode", () => client.state.mode === "remember");
    await first.stop();
    await until(client, "the second host's board", () => client.servingHost() === "second");
    await later(client);
    expect(second.received.filter((m) => m["type"] === "mode")).toEqual([{ type: "mode", mode: "remember" }]);
    expect(client.state.mode).toBe("remember");
    other.close();
  });
});

describe("StartsClient, opened by a link that names a scene", () => {
  it("asks a board that shows another mode and scene for it, once, and a board that shows it for nothing", async () => {
    const other = await open({ mode: "ping", sceneId: 0 });
    other.client.openOn(6);
    other.client.start();
    await until(other.client, "the link's scene", () => other.client.state.appliedBoardMode === "show" && other.client.state.sceneId === 6 && other.client.state.asked === null);
    expect(other.host.received.filter((m) => m["type"] === "mode" || m["type"] === "scene")).toEqual([{ type: "mode", mode: "show" }, { type: "scene", scene_id: 6 }]);

    const same = await open();
    same.client.openOn(6);
    same.client.start();
    await until(same.client, "the board", () => same.client.state.appliedBoardMode === "show");
    await later(same.client);
    expect(chosen(same.host)).toEqual([]);
  });

  it("leaves the viewer's later press alone", async () => {
    const { host, client } = await open({ mode: "show", sceneId: 0 });
    client.openOn(6);
    client.start();
    await until(client, "the link's scene", () => client.state.sceneId === 6 && client.state.asked === null);
    client.choose({ sceneId: 1 });
    await until(client, "the pressed scene", () => client.state.sceneId === 1);
    await blip(host, client);
    await until(client, "the board again", () => client.state.asked === null);
    await later(client);
    expect(client.state.sceneId).toBe(1);
  });

  it("knows the scenes by their keys and nothing else", () => {
    expect([sceneNamed("new-year"), sceneNamed("full"), sceneNamed("nope"), sceneNamed(undefined), sceneNamed(["new-year", "full"])]).toEqual([6, 5, null, null, null]);
  });
});

describe("StartsClient, whose choice a move takes along", () => {
  /** A page on the first of these hosts; stopping a host moves it to the next. Another viewer watches the last. */
  async function row(...line: MockStartsHost[]) {
    return rowWith({}, ...line);
  }
  async function rowWith(timings: ConstructorParameters<typeof StartsClient>[4], ...line: MockStartsHost[]) {
    hosts.push(...line.slice(1));
    const urls: string[] = [];
    for (const host of line) urls.push(await host.start());
    const other = new WebSocket(urls.at(-1)!);
    await new Promise((resolve) => other.once("message", resolve));
    const client = new StartsClient(null, null, undefined, null, timings);
    clients.push(client);
    client.setHosts(urls.map((url, i) => ({ host: `h${i}`, urls: [url] })));
    client.start();
    return { client, other };
  }
  const on = (client: StartsClient, host: string) =>
    until(client, `the board of ${host}`, () => client.servingHost() === host && client.state.holdIdentity === null);

  it("does not take a scene it only put back on an empty host for this viewer's own", async () => {
    const [first, empty, shared] = [new MockStartsHost(200), new MockStartsHost(200), new MockStartsHost(200)];
    const { client, other } = await row(first, empty, shared);
    await until(client, "a board", () => client.state.lastSummary !== null);
    first.choose({ type: "scene", scene_id: 3 });
    await until(client, "the scene somebody else chose", () => client.state.sceneId === 3);
    await first.stop();
    await on(client, "h1");
    expect(empty.received.filter((m) => m["type"] === "scene")).toEqual([{ type: "scene", scene_id: 3 }]);
    await empty.stop();
    await on(client, "h2");
    await later(client);
    expect(chosen(shared)).toEqual([]);
    expect(client.state.sceneId).toBe(6);
    other.close();
  });

  it("asks the new host for a press the old one never answered, and its buttons show what was asked", async () => {
    const [first, second] = [new MockStartsHost(200, { ignoreChoices: true }), new MockStartsHost(200)];
    const { client, other } = await row(first, second);
    second.choose({ type: "mode", mode: "ping" });
    await until(client, "a board", () => client.state.lastSummary !== null);
    client.choose({ sceneId: 3 });
    expect(client.getHud().chosen).toEqual({ mode: "show", sceneId: 3 });
    await first.stop();
    await on(client, "h1");
    expect(chosen(second)).toEqual(["scene"]);
    expect(client.getHud().chosen).toEqual({ mode: "ping", sceneId: 3 });
    // So a press of Show is one the host is asked for.
    client.choose({ mode: "show" });
    await until(client, "Show", () => client.state.mode === "show");
    expect(chosen(second)).toEqual(["scene", "mode"]);
    other.close();
  });

  it("asks the new host for a press made before the old one had sent a board", async () => {
    const [first, second] = [new MockStartsHost(200, { silent: true }), new MockStartsHost(200)];
    const { client, other } = await row(first, second);
    await until(client, "connected", () => client.connected);
    client.choose({ mode: "remember" });
    await first.stop();
    await until(client, "the pressed mode", () => client.state.mode === "remember");
    expect(client.state.asked).toBeNull();
    other.close();
  });

  // A hold that outlives the socket it waited on would last to the adoption deadline, here out of reach.
  const unanswered = { adoptDeadlineMs: 600_000 };
  const held = (client: StartsClient) =>
    until(client, "the board is held for the second host's answer", () => client.state.holdIdentity?.mode === "remember");

  it("shows the next host's board at once when it moves again before the last one answered", async () => {
    const [first, deaf, shared] = [new MockStartsHost(200), new MockStartsHost(200, { ignoreChoices: true }), new MockStartsHost(200)];
    const { client, other } = await rowWith(unanswered, first, deaf, shared);
    shared.choose({ type: "mode", mode: "ping" });
    await until(client, "a board", () => client.state.lastSummary !== null);
    first.choose({ type: "mode", mode: "remember" });
    await until(client, "the mode somebody else chose", () => client.state.mode === "remember");
    await first.stop();
    await held(client);
    await deaf.stop();
    await until(client, "the third host's board", () => client.servingHost() === "h2" && client.state.appliedBoardMode === "ping");
    expect(chosen(shared)).toEqual([]);
    other.close();
  });

  it("shows the host's board at once when its socket drops before it answered", async () => {
    const [first, deaf] = [new MockStartsHost(200), new MockStartsHost(200, { ignoreChoices: true, resetWhenAlone: false })];
    const { client, other } = await rowWith(unanswered, first, deaf);
    await until(client, "a board", () => client.state.lastSummary !== null);
    client.sendMode("remember");
    await until(client, "the viewer's mode", () => client.state.mode === "remember");
    await first.stop();
    await held(client);
    await blip(deaf, client);
    await until(client, "the host's board", () => client.servingHost() === "h1" && client.state.appliedBoardMode === "show");
    other.close();
  });
});

describe("StartsClient, a move the new host has not caught up with", () => {
  it("names the old host while the board is held for the new one's answer", async () => {
    const first = new MockStartsHost(200);
    const second = new MockStartsHost(200);
    hosts.push(second);
    const client = new StartsClient(null, null);
    clients.push(client);
    client.setHosts([
      { host: "first", urls: [await first.start()] },
      { host: "second", urls: [await second.start()] },
    ]);
    client.start();
    await until(client, "a board from the first host", () => client.state.lastSummary !== null);
    client.sendMode("ping");
    await until(client, "the viewer's mode", () => client.state.mode === "ping");
    const seen: [boolean, string | null][] = [];
    client.subscribeHud(() => seen.push([client.state.holdIdentity !== null, client.servingHost()]));
    await first.stop();
    await until(client, "the second host's board", () => client.servingHost() === "second");
    expect(seen.some(([held]) => held), "the move held the board").toBe(true);
    expect(seen.filter(([held, host]) => held && host !== "first")).toEqual([]);
    expect(client.state.holdIdentity).toBeNull();
    expect(client.state.mode).toBe("ping");
  });
});

describe("StartsClient, a move to a host that answers before its first keyframe", () => {
  it("names the old host until the new one's board is drawn, whatever scenes it holds for the beat", async () => {
    const first = new MockStartsHost(200);
    const second = new MockStartsHost(200, { answerFirst: true });
    hosts.push(first, second);
    const client = new StartsClient(null, null);
    clients.push(client);
    const old = { host: "first", urls: [await first.start()] };
    client.setHosts([old]);
    client.start();
    await until(client, "a board from the first host", () => client.state.lastSummary !== null);
    client.sendMode("ping");
    await until(client, "the viewer's mode", () => client.state.mode === "ping");
    const seen: [boolean, string | null][] = [];
    client.subscribeHud(() => seen.push([client.state.holdIdentity !== null, client.servingHost()]));
    client.setHosts([{ host: "second", urls: [await second.start()] }, old]);
    await until(client, "the second host's board", () => client.servingHost() === "second" && client.state.holdIdentity === null);
    const held = seen.findIndex(([h]) => h);
    expect(held, "the move held the board").toBeGreaterThanOrEqual(0);
    expect(seen.slice(0, held + 1).filter(([, host]) => host !== "first")).toEqual([]);
    expect(seen.filter(([h, host]) => h && host !== "first")).toEqual([]);
    expect(client.getHud().beatScenes).toEqual([1, 2, 3, 6]);
  });
});

describe("StartsClient, a viewer's press", () => {
  it("shows as chosen at once, asks the host once, and leaves the board to the host's answer", async () => {
    const { host, client } = await open();
    client.start();
    await until(client, "a board", () => client.state.lastSummary !== null);
    client.choose({ mode: "ping" });
    client.choose({ mode: "ping" });
    expect(client.getHud()).toMatchObject({ mode: "show", chosen: { mode: "ping", sceneId: 6 } });
    await until(client, "the host's answer", () => client.state.mode === "ping");
    expect(client.state.asked).toBeNull();
    expect(host.received.filter((m) => m["type"] === "mode")).toEqual([{ type: "mode", mode: "ping" }]);
    client.choose({ mode: "show" });
    client.choose({ sceneId: 3 });
    expect(client.getHud().chosen).toEqual({ mode: "show", sceneId: 3 });
    await until(client, "the scene", () => client.state.asked === null);
    expect(identity(client).slice(0, 2)).toEqual(["show", 3]);
  });

  it("made while the socket is down is asked of the host once it is back", async () => {
    const { host, client } = await open();
    client.start();
    await until(client, "a board", () => client.state.lastSummary !== null);
    await blip(host, client, () => client.choose({ mode: "remember" }));
    await until(client, "the pressed mode", () => client.state.mode === "remember");
    expect(client.state.asked).toBeNull();
  });

  it("made before the first socket is open is asked of the host once it is", async () => {
    const { host, client } = await open();
    client.start();
    client.choose({ mode: "remember" });
    expect(host.received.filter((m) => m["type"] === "mode")).toEqual([]);
    await until(client, "the pressed mode", () => client.state.mode === "remember");
    expect(client.state.asked).toBeNull();
  });

  it("made while the socket is down is asked again of a host that somebody else kept as it was", async () => {
    const { host, client } = await open();
    const other = new StartsClient(client.url, null);
    clients.push(other);
    client.start();
    other.start();
    await until(client, "a board", () => client.state.lastSummary !== null);
    await until(other, "the other viewer's board", () => other.state.lastSummary !== null);
    const gone = until(client, "the socket closes", () => !client.connected);
    (client as unknown as { serving: { ws: { close(): void } } }).serving.ws.close();
    await gone;
    client.choose({ mode: "remember" });
    expect(host.received.filter((m) => m["type"] === "mode")).toEqual([]);
    await until(client, "the pressed mode", () => client.state.mode === "remember");
    expect(client.state.asked).toBeNull();
  });
});
