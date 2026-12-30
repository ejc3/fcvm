import { readFileSync } from "node:fs";
import { afterEach, describe, expect, it } from "vitest";
import { SHOW_SCENES } from "../../core/starts-scenes.ts";
import { computeMusicOffsetSec, StartsAudioEngine } from "../_wall/starts-audio.ts";

const HOST = () => readFileSync(new URL("../../../../src/fleet/starts.rs", import.meta.url), "utf8");
const song = (id: number) => (SHOW_SCENES[id] as { music?: { url: string; loopSec: number } | null }).music ?? null;

interface Source {
  buffer: { url: string } | null;
  loop: boolean;
  loopStart: number;
  loopEnd: number;
  offset: number;
  stopped: boolean;
}

/** An engine on a fake audio context; `served` decides which files can be fetched. */
function engine(nowMs: number, served: (url: string) => boolean = () => true) {
  const fetched: string[] = [];
  const sources: Source[] = [];
  const node = () => ({ gain: { value: 0 }, connect: () => {}, disconnect: () => {} });
  const ctx = {
    state: "running",
    currentTime: 0,
    destination: {},
    resume: async () => {},
    suspend: async () => {},
    close: async () => {},
    createGain: node,
    // The bytes of a fetched file are its name, so a decoded buffer says which song it is. Every
    // file here is longer than its loop, as the shipped ones are.
    decodeAudioData: async (bytes: ArrayBuffer) => ({ url: new TextDecoder().decode(bytes), duration: 33.3 }),
    createBufferSource: () => {
      const source = {
        buffer: null as Source["buffer"],
        playbackRate: { value: 1 },
        loop: false,
        loopStart: 0,
        loopEnd: 0,
        offset: -1,
        stopped: false,
        connect: () => {},
        disconnect: () => {},
        start(_when = 0, offset = 0) {
          this.offset = offset;
          sources.push(this);
        },
        stop() {
          this.stopped = true;
        },
      };
      return source;
    },
  };
  const realFetch = globalThis.fetch;
  globalThis.fetch = (async (url: string) => {
    fetched.push(url);
    const ok = served(url);
    return { ok, arrayBuffer: async () => new TextEncoder().encode(url).buffer } as Response;
  }) as typeof fetch;
  restore.push(() => {
    globalThis.fetch = realFetch;
  });
  const e = new StartsAudioEngine(() => nowMs);
  const internal = e as unknown as { ctx: unknown; masterGain: unknown };
  internal.ctx = ctx;
  internal.masterGain = node();
  const playing = () => sources.filter((s) => !s.stopped && s.loop);
  return { e, fetched, sources, playing };
}

const restore: Array<() => void> = [];
afterEach(() => {
  for (const r of restore.splice(0)) r();
});

/** An engine that makes its own context, a fake one: `state` and whether `resume` is granted. */
function system(nowMs: () => number, resumes = () => true, has = true) {
  const calls: string[] = [];
  const sources: Array<{ offset: number; stopped: boolean; loop: boolean }> = [];
  const node = () => ({ gain: { value: 0 }, connect: () => {}, disconnect: () => {} });
  const ctx = {
    state: "suspended",
    currentTime: 0,
    destination: {},
    onstatechange: null as null | (() => void),
    becomes(state: string) {
      this.state = state;
      this.onstatechange?.();
    },
    async resume() {
      calls.push("resume");
      if (!resumes()) throw new Error("not allowed");
      this.becomes("running");
    },
    async suspend() {
      calls.push("suspend");
      this.becomes("suspended");
    },
    close: async () => {},
    createGain: node,
    decodeAudioData: async () => ({ duration: 33.3 }),
    createBufferSource: () => ({
      buffer: null,
      playbackRate: { value: 1 },
      loop: false,
      loopStart: 0,
      loopEnd: 0,
      offset: -1,
      stopped: false,
      connect: () => {},
      disconnect: () => {},
      start(_when = 0, offset = 0) {
        this.offset = offset;
        sources.push(this);
      },
      stop() {
        this.stopped = true;
      },
    }),
  };
  const realFetch = globalThis.fetch;
  globalThis.fetch = (async () => ({ ok: true, arrayBuffer: async () => new ArrayBuffer(8) }) as Response) as typeof fetch;
  restore.push(() => {
    globalThis.fetch = realFetch;
  });
  type Made = StartsAudioEngine & { blocked: boolean; setHidden(hidden: boolean): void };
  const Engine = StartsAudioEngine as unknown as new (clock: () => number, make: () => unknown) => Made;
  const e = new Engine(nowMs, () => (has ? ctx : null));
  const songs = () => sources.filter((s) => s.loop && !s.stopped).map((s) => s.offset);
  return { e, ctx, calls, songs };
}

/** Let what a state change started finish: every promise here is already resolved. */
const settled = () => new Promise((resolve) => setImmediate(resolve));

describe("the song when the system takes the sound away", () => {
  const christmas = () => song(1)!;

  for (const taken of ["suspended", "interrupted"]) {
    it(`resumes a context left ${taken} and starts the song again in its place`, async () => {
      let now = 1_000;
      const { e, ctx, songs } = system(() => now);
      await e.setEnabled(true, christmas());
      expect(songs()).toEqual([1]);
      now = 6_000;
      ctx.becomes(taken);
      await settled();
      expect([ctx.state, e.blocked, songs()]).toEqual(["running", false, [6]]);
    });
  }

  it("suspends a context that runs after the page was hidden or the sound switched off", async () => {
    for (const leave of [(e: StartsAudioEngine & { setHidden(h: boolean): void }) => e.setHidden(true), (e: StartsAudioEngine) => void e.setEnabled(false, null)]) {
      const { e, ctx, songs } = system(() => 0);
      await e.setEnabled(true, christmas());
      // A call takes the context; the resume asked for meanwhile lands after the viewer left.
      ctx.state = "interrupted";
      leave(e);
      ctx.becomes("running");
      await settled();
      expect([ctx.state, songs()]).toEqual(["suspended", []]);
    }
  });

  it("says it is not playing when resume is refused, or there is no audio context", async () => {
    let allowed = true;
    const refused = system(() => 0, () => allowed);
    await refused.e.setEnabled(true, christmas());
    allowed = false;
    refused.ctx.becomes("interrupted");
    await settled();
    expect(refused.e.blocked).toBe(true);
    const none = system(() => 0, () => true, false);
    await none.e.setEnabled(true, christmas());
    expect(none.e.blocked).toBe(true);
  });

  it("suspends while the page is hidden, and comes back on the beat", async () => {
    let now = 2_000;
    const { e, ctx, calls, songs } = system(() => now);
    await e.setEnabled(true, christmas());
    calls.length = 0;
    e.setHidden(true);
    await settled();
    expect([ctx.state, songs(), calls]).toEqual(["suspended", [], ["suspend"]]);
    // A scene change from another viewer does not wake a hidden page.
    await e.setEnabled(true, song(3)!);
    expect([ctx.state, songs()]).toEqual(["suspended", []]);
    now = 9_000;
    e.setHidden(false);
    await settled();
    expect([ctx.state, songs()]).toEqual(["running", [9]]);
  });
});

describe("the Show scenes' songs", () => {
  it("gives Christmas, Firecracker and Fireworks a song each, and New Year the Fireworks song", () => {
    expect(SHOW_SCENES.map((s) => song(s.id))).toEqual([
      null,
      { url: "/audio/starts-holiday.mp3", loopSec: 16 },
      { url: "/audio/starts-firecracker.mp3", loopSec: 32 },
      { url: "/audio/starts-fireworks.mp3", loopSec: 32 },
      null,
      null,
      { url: "/audio/starts-fireworks.mp3", loopSec: 32 },
    ]);
  });

  it("loops whole numbers of the host's beat, on the scenes the host holds for it", () => {
    const beatUs = Number(/^const BEAT_PERIOD_US: u64 = ([\d_]+);$/m.exec(HOST())![1]!.replaceAll("_", ""));
    const withSong = SHOW_SCENES.filter((s) => song(s.id) !== null);
    expect(withSong.length).toBe(4);
    for (const s of withSong) expect((song(s.id)!.loopSec * 1_000_000) % beatUs, s.label).toBe(0);
    const armed = /^const MUSIC_SCENES: \[u16; \d+\] = \[([\d, ]+)\];$/m.exec(HOST());
    expect(armed, "src/fleet/starts.rs declares MUSIC_SCENES").not.toBeNull();
    expect(armed![1]!.split(",").map(Number)).toEqual(withSong.map((s) => s.id));
  });

  it("plays each at the clock's place in its loop, not in its file", async () => {
    // 100 s in: 4 s into a 16 s loop, though 100 mod the 33.3 s file is 0.1.
    const { e, playing } = engine(100_000);
    await e.setEnabled(true, song(1));
    expect(playing().map((s) => [s.buffer!.url, s.loopStart, s.loopEnd, s.offset])).toEqual([["/audio/starts-holiday.mp3", 0, 16, 4]]);
    expect(computeMusicOffsetSec(100_000, 0, song(1)!.loopSec)).toBe(4);
  });

  it("loads a song when it is first wanted, keeps it, and changes song with the scene", async () => {
    const { e, fetched, playing } = engine(0);
    await e.setEnabled(true, null);
    expect(fetched).toEqual(["/audio/solari-clack.mp3"]);
    for (const id of [1, 3, 1, 2]) {
      await e.setEnabled(true, song(id));
      expect(playing().map((s) => s.buffer!.url)).toEqual([song(id)!.url]);
    }
    await e.setEnabled(true, null);
    expect(playing()).toEqual([]);
    expect(fetched).toEqual(["/audio/solari-clack.mp3", "/audio/starts-holiday.mp3", "/audio/starts-fireworks.mp3", "/audio/starts-firecracker.mp3"]);
  });

  it("keeps the flap sounds when a song cannot be loaded, and says which", async () => {
    const { e, sources, playing } = engine(0, (url) => !url.includes("fireworks"));
    await e.setEnabled(true, song(1));
    await e.setEnabled(true, song(3));
    expect(playing()).toEqual([]);
    expect((e as unknown as { failedSong: string | null }).failedSong).toBe("/audio/starts-fireworks.mp3");
    const before = sources.length;
    e.triggerFlips(3);
    expect(sources.slice(before).map((s) => s.buffer!.url)).toEqual(["/audio/solari-clack.mp3"]);
    await e.setEnabled(true, song(1));
    expect((e as unknown as { failedSong: string | null }).failedSong).toBeNull();
    expect(playing().map((s) => s.buffer!.url)).toEqual(["/audio/starts-holiday.mp3"]);
  });
});
