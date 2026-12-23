import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { describe, expect, it } from "vitest";
import { WebSocketServer } from "ws";
import { WallClient } from "../../app/_wall/wall-client.ts";
import { patchOf } from "../../mock/patch.ts";
import { applyPatch, parseServerMsg, ProtocolError, type PatchSet } from "../protocol.ts";
import { initialState, reduce, type ClientState } from "../store.ts";
import { EPOCH, fleet, snapshotText } from "./fixtures.ts";

type Obj = Record<string, unknown>;

const wire = (v: unknown): Obj => JSON.parse(JSON.stringify(v)) as Obj;
const feed = (s: ClientState, msg: unknown): ClientState => reduce(s, { type: "message", text: typeof msg === "string" ? msg : JSON.stringify(msg), at: EPOCH });
const patch = (since: number, version: number, set: PatchSet[]) => ({ type: "patch", version, since, set });
const HELLO = { type: "hello", viewer: "v-1", turnstile: null };

function rng(seed: number): (n: number) => number {
  let x = seed;
  return (n) => {
    x ^= x << 13;
    x ^= x >>> 17;
    x ^= x << 5;
    return (x >>> 0) % n;
  };
}

describe("applyPatch", () => {
  it("puts each value at its path and keeps every object it does not reach", () => {
    // The message src/fleet/coord/snapshot.rs makes for this change (a_patch_names_only_what_changed).
    const raw = wire({
      races: ["long"],
      potato: { round: { seq: 1 }, players: [1, 2] },
      tiles: [{ id: "a", gpu_stats: { power_w: 1 } }, { id: "b", gpu_stats: null }],
    });
    const before = JSON.stringify(raw);
    const out = applyPatch(raw, [[["potato", "round", "seq"], 9], [["tiles", 0, "gpu_stats"], { power_w: 2 }]]);
    expect(out).toEqual({
      races: ["long"],
      potato: { round: { seq: 9 }, players: [1, 2] },
      tiles: [{ id: "a", gpu_stats: { power_w: 2 } }, { id: "b", gpu_stats: null }],
    });
    expect(JSON.stringify(raw)).toBe(before);
    expect(out["races"]).toBe(raw["races"]);
    expect((out["tiles"] as unknown[])[1]).toBe((raw["tiles"] as unknown[])[1]);
  });

  it.each<[string, (string | number)[]]>([
    ["a key that is not there", ["windows"]],
    ["an index past the end", ["tiles", 1]],
    ["a key into an array", ["tiles", "0"]],
    ["a step into a number", ["n", "x"]],
    ["an inherited name", ["__proto__", "x"]],
    ["no path", []],
  ])("refuses %s", (_name, path) => {
    expect(() => applyPatch({ tiles: [1], n: 1 }, [[path, 2]])).toThrow(ProtocolError);
  });

  it("equals the whole state at every step of random changes", () => {
    let patches = 0;
    for (let seed = 1; seed <= 100; seed++) {
      const r = rng(seed * 7919);
      const value = (d: number): unknown =>
        [null, r(4), `s${r(4)}`, ...(d > 0 ? [Array.from({ length: r(4) }, () => value(d - 1)), Object.fromEntries(Array.from({ length: r(4) }, () => [`k${r(5)}`, value(d - 1)]))] : [])][r(d > 0 ? 5 : 3)];
      let state: Obj = { a: value(3), b: value(3), c: value(3) };
      let held = state;
      for (let step = 0; step < 40; step++) {
        const next = wire(state);
        next[["a", "b", "c", "d"][r(4)]!] = value(3);
        const a = next["a"];
        if (Array.isArray(a) && a.length > 0) a[r(a.length)] = value(2);
        if (r(10) === 0) delete next["d"];
        const set = patchOf(state, next);
        if (set !== null) patches++;
        held = set === null ? next : applyPatch(held, wire({ set })["set"] as PatchSet[]);
        expect(held).toEqual(next);
        state = next;
      }
    }
    expect(patches).toBeGreaterThan(1000);
  });
});

describe("a page that takes patches", () => {
  const first = () => feed(feed(initialState(), HELLO), snapshotText(5, fleet()));

  it("holds the same state as one sent the whole snapshot", () => {
    const next = wire(fleet(2, 2, { viewers: { count: 9, active: 4 } }));
    (next["tiles"] as Obj[])[3]!["fps"] = 7;
    const set = patchOf(wire(fleet()), next)!;
    const s = feed(first(), patch(5, 6, set));
    const whole = parseServerMsg(JSON.stringify({ type: "snapshot", version: 6, state: next }));
    if (whole.type !== "snapshot") throw new Error("not a snapshot");
    expect(s.accepted).toEqual(whole.state);
    expect(s.version).toBe(6);
    expect(s.accepted!.tiles[3]!.fps).toBe(7);
  });

  it("does not read again what a patch did not reach", () => {
    const a = first();
    const b = feed(a, patch(5, 6, [[["viewers", "count"], 9]]));
    expect(b.accepted!.viewers.count).toBe(9);
    expect(b.accepted!.tiles).toBe(a.accepted!.tiles);
    expect(b.accepted!.scene).toBe(a.accepted!.scene);
  });

  it("asks to connect again when a patch is not from the version it holds, or does not fit", () => {
    for (const p of [patch(4, 6, []), patch(5, 6, [[["tiles", 99], {}]])]) {
      const s = feed(first(), p);
      expect(s.resync).toBe(true);
      expect(s.version).toBe(5);
      // The next connection's snapshot is whole.
      const again = feed(feed(s, HELLO), snapshotText(7, fleet()));
      expect(again.resync).toBe(false);
      expect(again.version).toBe(7);
    }
  });

  it("starts from a new connection's first snapshot whatever its version", () => {
    // A coordinator restarted from a state it stored before this page's last version.
    const s = feed(feed(first(), HELLO), snapshotText(3, fleet(2, 2, { viewers: { count: 1, active: 1 } })));
    expect(s.version).toBe(3);
    expect(s.accepted!.viewers.count).toBe(1);
    expect(feed(s, patch(3, 4, [[["viewers", "count"], 2]])).accepted!.viewers.count).toBe(2);
  });

  it("takes the snapshots after one it could not read, from a coordinator that counts from less", () => {
    const tiles = fleet().tiles.map((t, i) => (i === 1 ? { ...t, half: "gcp" } : t));
    const bad = feed(feed(first(), HELLO), snapshotText(2, { ...fleet(), tiles } as unknown as ReturnType<typeof fleet>));
    expect(bad.protocolErrors).toBe(1);
    expect(bad.version).toBe(5);
    // An old coordinator sends another snapshot; version 3 is still under this page's last.
    const s = feed(bad, snapshotText(3, fleet(2, 2, { viewers: { count: 7, active: 7 } })));
    expect(s.version).toBe(3);
    expect(s.accepted!.viewers.count).toBe(7);
    const on = feed(s, patch(3, 4, [[["viewers", "count"], 8]]));
    expect(on.resync).toBe(false);
    expect(on.accepted!.viewers.count).toBe(8);
  });

  it("keeps a change that came with a part it could not read", () => {
    // Tile 2 says something unreadable while the viewers change; then the tile is mended.
    const bad = feed(first(), patch(5, 6, [[["viewers", "count"], 9], [["tiles", 1, "half"], "gcp"]]));
    expect(bad.version).toBe(5);
    expect(bad.protocolErrors).toBe(1);
    expect(bad.resync).toBe(false);
    const s = feed(bad, patch(6, 7, [[["tiles", 1, "half"], "fcvm"]]));
    expect(s.version).toBe(7);
    expect(s.accepted!.viewers.count).toBe(9);
  });
});

describe("WallClient", () => {
  /** A coordinator that sends each connection these messages after its first. */
  async function coordinator(script: (connection: number) => unknown[]): Promise<{ url: string; firsts: Obj[]; close: () => Promise<void> }> {
    const server = createServer();
    const wss = new WebSocketServer({ server });
    const firsts: Obj[] = [];
    wss.on("connection", (ws) => {
      ws.send(JSON.stringify(HELLO));
      ws.once("message", (m) => {
        firsts.push(JSON.parse(String(m)) as Obj);
        for (const x of script(firsts.length)) ws.send(typeof x === "string" ? x : JSON.stringify(x));
      });
    });
    await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
    return {
      url: `ws://127.0.0.1:${(server.address() as AddressInfo).port}/live`,
      firsts,
      close: async () => {
        for (const c of wss.clients) c.terminate();
        await new Promise<void>((r) => server.close(() => r()));
      },
    };
  }

  const at = (client: WallClient, version: number) =>
    new Promise<void>((resolve) => {
      const look = () => client.getState().version === version && (off(), resolve());
      const off = client.subscribe(look);
      look();
    });

  it("asks for patches, and takes snapshots from a coordinator that does not know them", async () => {
    const c = await coordinator(() => [snapshotText(1, fleet()), snapshotText(2, fleet())]);
    const client = new WallClient(c.url);
    client.start();
    await at(client, 2);
    expect(c.firsts[0]).toMatchObject({ type: "seat", patches: true });
    expect(client.getState().protocolErrors).toBe(0);
    client.stop();
    await c.close();
  });

  it("connects again after a patch that does not fit, and ends with the whole state", async () => {
    const c = await coordinator((n) => (n === 1 ? [snapshotText(1, fleet()), patch(9, 10, [])] : [snapshotText(11, fleet(2, 2, { viewers: { count: 3, active: 3 } }))]));
    const client = new WallClient(c.url);
    client.start();
    await at(client, 11);
    expect(c.firsts).toHaveLength(2);
    expect(client.getState().accepted!.viewers.count).toBe(3);
    client.stop();
    await c.close();
  });
});
