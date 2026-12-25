import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { BLOCKS, MATERIALS, type McPlayer, type McWorld } from "../minecraft.ts";
import { groundAt, sceneOf } from "../minecraft-scene.ts";
import {
  BOX_FLOATS,
  cameraRays,
  chaseCam,
  CLOUD_NOISE,
  CLOUD_REPEAT,
  CLOUD_SPEED,
  CLOUD_SQUARE,
  MOTION_S,
  motionTime,
  nearOf,
  stepTurn,
  WATER_PIXELS,
  WATER_SWAY_STEPS,
  WATER_SWAYS,
  DEFAULT_DAY_TIME,
  figureBoxes,
  inTheWay,
  inView,
  orbitCam,
  FLIGHT_LAND_MS,
  flightBox,
  flightProgress,
  FRAME_BUDGET_MS,
  displayTick,
  FrameBudget,
  labelsOf,
  onScreen,
  pixelScale,
  project,
  scenePlayer,
  shadowBox,
  shotOf,
  STILL_MIN_MS,
  stillShotOf,
  shotCue,
  cutOf,
  RECENT_CUT_MS,
  SHOT_MS,
  showsAbove,
  skyOf,
  viewProj,
  VIEW_FAR,
  wideCam,
  type McCamera,
  type McShot,
  type ScenePlayer,
} from "../minecraft3d.ts";

const M = (name: (typeof MATERIALS)[number]) => MATERIALS.indexOf(name);
const SIDE = 16;

/** A flat world of grass at byte 130, with what `put` changes: (x, z) -> [material, height]. */
function world(put: Record<string, [number, number]> = {}, side = SIDE): McWorld {
  const cells = new Uint8Array(side * side * 2);
  for (let i = 0; i < side * side; i++) {
    const at = put[`${i % side},${Math.floor(i / side)}`];
    cells[i * 2] = at?.[0] ?? M("grass");
    cells[i * 2 + 1] = at?.[1] ?? 130;
  }
  return { region: { x0: -8, z0: -8, w: side, h: side }, cells, seq: 1 };
}
const bot = (x: number, z: number, y: number, yaw = 0, over: Partial<ScenePlayer> = {}): ScenePlayer => ({ name: "fcvm_bot1", x, y, z, yaw, bot: true, driven: false, stride: 0, ...over });

describe("the wide view", () => {
  it("keeps the middle of the world inside the fog and the far plane for every size a tile sends", () => {
    // a tile's region is 32 to 512 blocks a side (mctile clamps it); the default is 128
    for (const side of [32, 128, 256, 352, 448, 512]) {
      const s = sceneOf(world({}, side), null);
      for (const az of [0, 0.7, 2.6]) {
        const cam = wideCam(s, az);
        const d = Math.hypot(cam.eye[0] - cam.target[0], cam.eye[1] - cam.target[1], cam.eye[2] - cam.target[2]);
        expect(d, `side ${side}`).toBeLessThan(cam.fog[1] - 60);
        expect(d, `side ${side}`).toBeLessThan(VIEW_FAR);
      }
    }
    // up to 256 a side the camera stands where it did: outside the region, 0.92 of its side from the middle
    const cam = wideCam(sceneOf(world({}, 128), null), 0);
    expect([cam.eye[0], cam.eye[2]]).toEqual([64 + 128 * 0.92, 64]);
    // in a larger world it stands inside, and never under the ground there
    const hill: Record<string, [number, number]> = {};
    for (let x = 480; x < 512; x++) for (let z = 240; z < 272; z++) hill[`${x},${z}`] = [M("stone"), 250];
    const high = wideCam(sceneOf(world(hill, 512), null), 0);
    expect(high.eye[0]).toBe(256 + 240);
    expect(high.eye[1]).toBeGreaterThan(250);
  });
});

describe("figures", () => {
  it("puts a player in scene coordinates: feet on the column it stands on", () => {
    const p: McPlayer = { name: "fcvm_bot2", x: -3.5, y: 67, z: 2.25, yaw: 90, bot: true, driven: false };
    const q = scenePlayer({ x0: -8, z0: -8, w: SIDE, h: SIDE }, p);
    expect([q.x, q.y, q.z]).toEqual([4.5, 130, 10.25]);
    expect(q.yaw).toBeCloseTo(Math.PI / 2);
  });

  const parts = (p: ScenePlayer, o = { glow: 0, beacon: false }, scale = 1) => {
    const out: number[] = [];
    figureBoxes(out, p, [1, 0, 0], scale, o);
    return Array.from({ length: out.length / BOX_FLOATS }, (_, k) => out.slice(k * BOX_FLOATS, (k + 1) * BOX_FLOATS));
  };

  it("is two legs, a body, two arms and a head, side by side across the way it faces", () => {
    const at0 = parts(bot(5, 5, 130, 0));
    expect(at0.map((b) => b[12])).toEqual([4, 4, 2, 3, 3, 1]);
    // yaw 0 faces +z: the arms are apart in x; a quarter turn, in z
    expect(Math.abs(at0[3]![0]! - at0[4]![0]!)).toBeCloseTo(0.72);
    expect(at0[3]![2]).toBeCloseTo(at0[4]![2]!);
    const turned = parts(bot(5, 5, 130, Math.PI / 2));
    expect(Math.abs(turned[3]![2]! - turned[4]![2]!)).toBeCloseTo(0.72);
    // every part turns with it, and the whole stands between its feet and 1.92 blocks up
    expect(turned.every((b) => b[6] === Math.PI / 2)).toBe(true);
    expect(Math.min(...at0.map((b) => b[1]!))).toBe(130);
    expect(Math.max(...at0.map((b) => b[1]! + b[4]!))).toBeCloseTo(131.92);
  });

  it("swings each leg against the other, and each arm against the leg on its side", () => {
    const swing = parts(bot(5, 5, 130, 0, { stride: 0.5 })).map((b) => b[7]!);
    expect(swing[0]).toBe(0.5);
    expect(swing[1]).toBe(-0.5);
    expect(Math.sign(swing[3]!)).toBe(-1);
    expect(Math.sign(swing[4]!)).toBe(1);
    expect([swing[2], swing[5]]).toEqual([0, 0]);
    expect(parts(bot(5, 5, 130)).every((b) => b[7] === 0 || Object.is(b[7], -0))).toBe(true);
  });

  it("adds a beacon for the far shots and a plate under a driven bot", () => {
    expect(parts(bot(5, 5, 130, 0, { driven: true }), { glow: 0, beacon: true }, 2)).toHaveLength(8);
  });

  it("stands a figure's shadow on the ground under it, smaller the higher it jumps", () => {
    const s = sceneOf(world(), null);
    const shadow = (y: number) => {
      const out: number[] = [];
      shadowBox(out, s, bot(5, 5, y), 1);
      expect(out).toHaveLength(BOX_FLOATS);
      return out;
    };
    expect(shadow(130)[1]).toBeCloseTo(130.02);
    expect(shadow(131)[1]).toBeCloseTo(130.02);
    expect(shadow(131)[3]).toBeLessThan(shadow(130)[3]!);
  });

  it("knows a figure under the lake or the ground from one that shows", () => {
    const put: Record<string, [number, number]> = {};
    for (let x = 3; x <= 12; x++) for (let z = 3; z <= 12; z++) put[`${x},${z}`] = [M("water"), 126];
    const s = sceneOf(world(put), null);
    expect(showsAbove(s, bot(1.5, 1.5, 130))).toBe(true);
    expect(showsAbove(s, bot(7.5, 7.5, 125))).toBe(true); // swimming: its head is out
    expect(showsAbove(s, bot(7.5, 7.5, 120))).toBe(false);
    expect(showsAbove(s, bot(-1, 3, 130))).toBe(false);
  });
});

describe("the camera", () => {
  const hill: Record<string, [number, number]> = {};
  for (let x = 20; x < 30; x++) for (let z = 20; z < 30; z++) hill[`${x},${z}`] = [M("stone"), 150];
  const s = sceneOf(world({ ...hill, "40,40": [M("red"), 134] }, 64), null);
  const players = [bot(12.5, 12.5, 130, 0.4), bot(44.5, 20.5, 130, 2, { name: "fcvm_bot2" }), bot(31, 25, 130, 1, { name: "fcvm_bot3" })];
  const inFrame = (cam: Parameters<typeof viewProj>[0], p: ScenePlayer) => {
    const q = project(viewProj(cam, 1), [p.x, p.y + 1, p.z]);
    return q !== null && Math.abs(q[0]) < 1 && Math.abs(q[1]) < 1;
  };

  it("keeps the player a shot follows in the frame and the eye above the ground, through every cut", () => {
    for (let seed = 0; seed < 8; seed++) {
      for (let t = 0; t < 12 * SHOT_MS; t += 1700) {
        const shot = shotOf({ scene: s, players, seed, timeMs: t, still: false });
        expect(shot.cam.eye[1], `${seed} ${t}`).toBeGreaterThan(groundAt(s, shot.cam.eye[0], shot.cam.eye[2]) + 2);
        if (shot.follows !== null) {
          const p = players.find((q) => q.name === shot.follows)!;
          expect(inFrame(shot.cam, p), `${seed} ${t} ${shot.kind}`).toBe(true);
          // and no hill stands between the camera and it
          expect(labelsOf(s, [p], shot.cam, 400, 400, shot.figScale).map((l) => l.name), `${seed} ${t} sight`).toEqual([p.name]);
        }
        else if (shot.kind === "wide") for (const p of players) expect(inFrame(shot.cam, p), `${seed} ${t} wide`).toBe(true);
      }
    }
  });

  describe("where someone built", () => {
    const code = (name: (typeof BLOCKS)[number]) => BLOCKS.indexOf(name) + 1;
    /** A flat world whose tile sends blocks, with red towers 20 high on the columns `on` says. */
    const built = (on: (x: number, z: number) => boolean, side = 48) => {
      const put: Record<string, [number, number]> = {};
      const runs = Array.from({ length: side * side }, (_, i) => {
        const [x, z] = [i % side, Math.floor(i / side)];
        if (!on(x, z)) return Uint8Array.of(code("grass"), 1, code("dirt"), 2);
        put[`${x},${z}`] = [M("red"), 150];
        return Uint8Array.of(code("red"), 20, code("grass"), 1, code("dirt"), 1);
      });
      return sceneOf({ ...world(put, side), blocks: { runs, codes: Uint8Array.from({ length: BLOCKS.length + 1 }, (_, i) => i) } }, null);
    };
    const p = bot(24.5, 24.5, 130, 0);

    it("sees past a tower that hides the bot it follows or fills the tile, and stays where it was", () => {
      const open = built(() => false);
      const free = chaseCam(open, p);
      expect(free.open).toBe(false);
      // a tower half way from the eye to the bot, and one right beside the eye
      const between = [Math.floor((free.eye[0] + p.x) / 2), Math.floor((free.eye[2] + p.z) / 2)];
      const beside = [Math.floor(free.eye[0]) + 2, Math.floor(free.eye[2])];
      for (const [tx, tz] of [between, beside]) {
        const s = built((x, z) => x === tx && z === tz);
        const cam = chaseCam(s, p);
        expect(cam.eye, `${tx},${tz}`).toEqual(free.eye);
        expect(cam.open, `${tx},${tz}`).toBe(true);
        // so the bot shows, and has its name
        expect(labelsOf(s, [p], cam, 400, 400, 1).map((l) => l.name)).toEqual([p.name]);
      }
      // a tower behind the bot is in nobody's way
      const behind = built((x, z) => x === 24 && z === Math.floor(p.z + (p.z - free.eye[2]) / 2));
      expect(chaseCam(behind, p).open).toBe(false);
    });

    it("cuts only the sections its line of sight passes by, and every one the shader's cut can reach", () => {
      const cam = chaseCam(built((x, z) => x === 23 && z === 20), p);
      expect(cam.open).toBe(true);
      const l = [0, 1, 2].map((a) => cam.subject[a]! - cam.eye[a]!);
      let whole = 0;
      for (let x = 0; x < 48; x++) {
        for (let z = 0; z < 48; z++) {
          const way = inTheWay(cam, { min: [x, 0, z], max: [x + 1, 200, z + 1] });
          if (!way) whole++;
          // the shader's own test, at the line's height
          const c = [x + 0.5 - cam.eye[0], z + 0.5 - cam.eye[2]] as const;
          const t = Math.min(1, Math.max(0, (c[0] * l[0]! + c[1] * l[2]!) / (l[0]! ** 2 + l[2]! ** 2)));
          const cut = Math.hypot(c[0] - l[0]! * t, c[1] - l[2]! * t) < cam.cut * (0.75 + 0.6 * t) || Math.hypot(...c) < 4;
          if (cut) expect(way, `${x},${z}`).toBe(true);
        }
      }
      expect(whole).toBeGreaterThan(48 * 48 * 0.8);
    });

    it("follows a bot into a house: the camera stays by the land's level and cuts the roof", () => {
      const house = built((x, z) => Math.abs(x - 24) < 4 && Math.abs(z - 24) < 4);
      expect(showsAbove(house, p)).toBe(true);
      const cam = chaseCam(house, p);
      expect(cam.open).toBe(true);
      expect(cam.eye[1]).toBeLessThan(150);
      // the circle goes round the bot, not over the roof it is under
      const round = orbitCam(house, p, { az: 0.3 });
      expect(round.open).toBe(true);
      expect(round.subject[1]).toBe(131);
    });
  });

  it("shows a different shot on every tile at the same instant, and uses every kind", () => {
    const eyes = Array.from({ length: 8 }, (_, seed) => shotOf({ scene: s, players, seed, timeMs: 123_456, still: false }).cam.eye.map((v) => v.toFixed(1)).join());
    expect(new Set(eyes).size).toBe(8);
    const kinds = new Set(Array.from({ length: 40 }, (_, k) => shotOf({ scene: s, players, seed: 3, timeMs: k * SHOT_MS, still: false }).kind));
    expect([...kinds].sort()).toEqual(["chase", "orbit"]);
    // and every bot, both ways
    const seen = new Set(Array.from({ length: 12 }, (_, k) => shotOf({ scene: s, players, seed: 3, timeMs: k * SHOT_MS, still: false })).map((x) => `${x.kind} ${x.follows}`));
    expect(seen.size).toBe(6);
  });

  it("cuts at a different moment on each tile", () => {
    const jump = (seed: number, t: number) => {
      const a = shotOf({ scene: s, players, seed, timeMs: t - 1, still: false }).cam.eye;
      const b = shotOf({ scene: s, players, seed, timeMs: t + 1, still: false }).cam.eye;
      return Math.hypot(a[0] - b[0], a[1] - b[1], a[2] - b[2]);
    };
    expect(jump(0, SHOT_MS)).toBeGreaterThan(1);
    expect(jump(1, SHOT_MS)).toBeLessThan(0.1);
    expect(jump(1, SHOT_MS - 3700)).toBeGreaterThan(1);
  });

  describe("in a world of woods from shore to shore", () => {
    const code = (name: (typeof BLOCKS)[number]) => BLOCKS.indexOf(name) + 1;
    /** Leaves 6 to 8 blocks over all the ground, on trunks, but for a clearing. */
    const woods = (() => {
      const side = 64;
      const put: Record<string, [number, number]> = {};
      const runs = Array.from({ length: side * side }, (_, i) => {
        const [x, z] = [i % side, Math.floor(i / side)];
        if (Math.hypot(x - 50, z - 50) < 9) return Uint8Array.of(code("grass"), 1, code("dirt"), 2);
        put[`${x},${z}`] = [M("leaves"), 138];
        return x % 6 === 0 && z % 6 === 0 ? Uint8Array.of(code("leaves"), 1, code("wood"), 7, code("dirt"), 3) : Uint8Array.of(code("leaves"), 3, 0, 5, code("grass"), 1, code("dirt"), 2);
      });
      return sceneOf({ ...world(put, side), blocks: { runs, codes: Uint8Array.from({ length: BLOCKS.length + 1 }, (_, i) => i) } }, null);
    })();
    const under = [bot(20.5, 20.5, 130, 0.4), bot(34.5, 20.5, 130, 2, { name: "fcvm_bot2" }), bot(50.5, 50.5, 130, 1, { name: "fcvm_bot3" })];

    it.each([["moving", false], ["standing still", true]] as const)("a tile %s shows a bot from near and from about its own height, never the canopy from above", (_, still) => {
      for (let seed = 0; seed < 6; seed++) {
        for (let t = 0; t < 8 * SHOT_MS; t += 2300) {
          const shot = shotOf({ scene: woods, players: under, seed, timeMs: t, still });
          const p = under.find((q) => q.name === shot.follows)!;
          expect(p, `${seed} ${t}`).toBeDefined();
          const [x, y, z] = shot.cam.eye;
          expect(Math.hypot(x - p.x, z - p.z), `${seed} ${t}`).toBeLessThan(p.name === "fcvm_bot3" ? 16 : 10);
          expect(y - p.y, `${seed} ${t}`).toBeLessThan(p.name === "fcvm_bot3" ? 6 : 4);
          expect(inFrame(shot.cam, p)).toBe(true);
          expect(shot.figScale).toBe(1);
        }
      }
    });
  });

  it("on a device too slow for a flight every picture is from behind a bot, wherever it has walked to", () => {
    for (let t = 0; t < 8 * SHOT_MS; t += 1000) {
      const shot = shotOf({ scene: s, players, seed: 1, timeMs: t, still: false, slow: true });
      const p = players.find((q) => q.name === shot.follows)!;
      expect([shot.kind, inFrame(shot.cam, p)]).toEqual(["chase", true]);
    }
  });

  it("looks into the world past a player at the region's edge, wherever that player faces", () => {
    for (const [x, z] of [[2, 32], [60, 3], [32, 61], [62, 62]] as const) {
      for (let yaw = 0; yaw < 2 * Math.PI; yaw += 0.7) {
        const p = { ...bot(x, z, 130), yaw };
        for (const how of [{ still: true }, { still: false, slow: true }, { still: false }]) {
          for (let seed = 0; seed < 4; seed++) {
            const { cam } = shotOf({ scene: s, players: [p], seed, timeMs: seed * SHOT_MS + 1, ...how });
            const [dx, dz] = [cam.target[0] - cam.eye[0], cam.target[2] - cam.eye[2]];
            const d = Math.hypot(dx, dz);
            // ten blocks past the player along the view there is still land
            const [ax, az] = [p.x + (dx / d) * 10, p.z + (dz / d) * 10];
            expect(ax > 0 && az > 0 && ax < 64 && az < 64, `${x},${z} yaw ${yaw} seed ${seed} ${JSON.stringify(how)}: ${ax},${az}`).toBe(true);
          }
        }
      }
    }
  });

  it("turns the view by the edge no faster than it turns anywhere, and without a jump where a player faces straight out", () => {
    const flat = sceneOf(world({}, 96), null);
    const angle = (cam: McCamera) => Math.atan2(cam.target[2] - cam.eye[2], cam.target[0] - cam.eye[0]);
    /** The most a view of the player `at` each frame turned from one to the next, in degrees a second. */
    const fastest = (seed: number, from: number, frames: number, ms: number, kind: string, at: (k: number) => { x: number; z?: number; yaw: number }): number => {
      let last: McShot | null = null;
      let most = 0;
      for (let k = 0; k < frames; k++) {
        const { x, z, yaw } = at(k);
        const shot = stillShotOf(last, { scene: flat, players: [bot(x, z ?? 48, 130, yaw)], seed, timeMs: from + k * ms, still: false });
        expect(shot.kind).toBe(kind);
        if (last !== null) {
          const turn = angle(shot.cam) - angle(last.cam);
          most = Math.max(most, (Math.abs(Math.atan2(Math.sin(turn), Math.cos(turn))) * 180) / Math.PI / (ms / 1000));
        }
        last = shot;
      }
      return most;
    };
    // The first picture of a cut of `seed`'s tile that is of this kind.
    const cut = (seed: number, kind: string): number => {
      for (let k = 1; ; k++) {
        const t = k * SHOT_MS - ((seed * 3700) % SHOT_MS) + 1;
        if (shotOf({ scene: flat, players: [bot(48, 48, 130)], seed, timeMs: t, still: false }).kind === kind) return t;
      }
    };
    // a player that turns on the spot, 20 degrees either side of straight out, at each distance from the east edge
    const chase = cut(0, "chase");
    for (let d = 1; d <= 30; d += 0.5) {
      expect(fastest(0, chase, 80, 33, "chase", (k) => ({ x: 96 - d, yaw: -Math.PI / 2 + ((k - 40) * Math.PI) / 360 })), `${d} from the edge`).toBeLessThan(91);
    }
    // one that walks straight out, a little off it, and past where the view turns round
    for (const off of [0, 0.01, -0.3]) expect(fastest(0, chase, 290, 33, "chase", (k) => ({ x: 66 + k * 0.1, yaw: -Math.PI / 2 + off }))).toBeLessThan(91);
    // a whole shot in a circle round a player, for many tiles
    for (let seed = 0; seed < 48; seed++) {
      const orbit = cut(seed, "orbit");
      for (const d of [2, 12, 15, 18, 21, 30]) {
        expect(fastest(seed, orbit, 99, 100, "orbit", () => ({ x: 96 - d, yaw: 0 })), `seed ${seed}, ${d} from the edge`).toBeLessThan(91);
      }
    }
  });

  it("does not fade a player at the edge of the region with that edge", () => {
    const at = (x: number, z: number) => chaseCam(s, bot(x, z, 130)).edgeFade;
    expect(at(32, 32)).toBe(14);
    for (const [x, z] of [[8, 32], [32, 58], [59.5, 5]] as const) expect(at(x, z)).toBeLessThan(Math.min(x, z, 64 - x, 64 - z));
    expect(at(1, 32)).toBe(2);
  });

  it("comes closer behind a player with a slope at its back, and does not climb over it", () => {
    const slope: Record<string, [number, number]> = {};
    for (let x = 0; x < 48; x++) for (let z = 0; z < 20; z++) slope[`${x},${z}`] = [M("stone"), 130 + (20 - z) * 2];
    const cam = chaseCam(sceneOf(world(slope, 48), null), bot(24.5, 24.5, 130, 0), { side: 0 });
    expect(24.5 - cam.eye[2]).toBeLessThan(6);
    expect(cam.eye[1]).toBeLessThan(136);
  });

  it("moves within a shot, and stands still when asked: behind a bot, not the same one on every tile", () => {
    const at = (t: number, still: boolean, seed = 2) => shotOf({ scene: s, players, seed, timeMs: t, still }).cam.eye.join();
    expect(at(1000, false)).not.toBe(at(1500, false));
    expect(at(1000, true)).toBe(at(987_654, true));
    expect(new Set([0, 1, 2].map((seed) => shotOf({ scene: s, players, seed, timeMs: 0, still: true }).follows)).size).toBe(3);
  });

  it("keeps a still view while its bot is in the picture, and takes it again from behind it once the bot has left", () => {
    const inp = (x: number, timeMs: number, over: Partial<Parameters<typeof stillShotOf>[1]> = {}) => ({ scene: s, players: [bot(x, 50.5, 130, -Math.PI / 2), players[1]!], seed: 0, timeMs, still: true, ...over });
    const first = stillShotOf(null, inp(12.5, 0));
    expect([first.kind, first.follows, first.at]).toEqual(["chase", "fcvm_bot1", 0]);
    // it walks on, away from the camera, and the world changes under it
    expect(stillShotOf(first, inp(15.5, 60_000))).toBe(first);
    expect(stillShotOf(first, inp(15.5, 60_000, { seed: 3 }))).toBe(first);
    // out of the picture, but only just taken: no cut a second
    expect(stillShotOf(first, inp(40.5, STILL_MIN_MS - 1))).toBe(first);
    const again = stillShotOf(first, inp(40.5, STILL_MIN_MS));
    expect([again.follows, again.at]).toEqual(["fcvm_bot1", STILL_MIN_MS]);
    expect(Math.hypot(again.cam.eye[0] - 40.5, again.cam.eye[2] - 50.5)).toBeLessThan(10);
    // a bot that has gone gives its place to one that shows, at once
    expect(stillShotOf(first, { ...inp(12.5, 100), players: [players[1]!] }).follows).toBe("fcvm_bot2");
    // a tile that moves again takes its own view
    expect(stillShotOf(first, inp(12.5, 100, { still: false }))).toEqual(shotOf(inp(12.5, 100, { still: false })));
  });

  it("keeps a still view of a world with nobody in it while that world changes, and lifts it only for ground that reaches the eye", () => {
    const inp = (scene: typeof s) => ({ scene, players: [], seed: 2, timeMs: 0, still: true });
    const flat = sceneOf(world({}, 64), null);
    const first = stillShotOf(null, inp(flat));
    expect([first.kind, first.follows]).toEqual(["wide", null]);
    const raise = (cols: number[], to: number) => {
      const ground = flat.ground.slice();
      for (const i of cols) ground[i] = to;
      return { ...flat, ground };
    };
    // the bots build at the middle of the region: the view drawn from the new world would move
    const mid = Math.floor(flat.h / 2) * flat.w + Math.floor(flat.w / 2);
    const built = raise([mid], flat.ground[mid]! + 5);
    expect(shotOf(inp(built)).cam.eye).not.toEqual(first.cam.eye);
    // and the tile keeps the view it had, through any number of such changes
    expect(stillShotOf(first, inp(built))).toBe(first);
    expect(stillShotOf(stillShotOf(first, inp(built)), inp(flat))).toBe(first);
    // ground that reaches the eye lifts it above that ground, from the same side (a large region,
    // where the eye stands inside it)
    const big = sceneOf(world({}, 512), null);
    const high = stillShotOf(null, inp(big));
    const [ex, ey, ez] = high.cam.eye;
    expect(ex >= 0 && ex < big.w && ez >= 0 && ez < big.h).toBe(true);
    const ground = big.ground.slice();
    for (let dz = -2; dz <= 2; dz++) for (let dx = -2; dx <= 2; dx++) ground[Math.floor(ez + dz) * big.w + Math.floor(ex + dx)] = Math.ceil(ey);
    const lifted = stillShotOf(high, inp({ ...big, ground }));
    expect(lifted.cam.eye[1]).toBeGreaterThan(ey);
    expect([lifted.cam.eye[0], lifted.cam.eye[2]]).toEqual([ex, ez]);
    // a tile at another place in the wall takes its own view, and so does one with a bot to follow
    expect(stillShotOf(first, { ...inp(flat), seed: 3 }).cam.eye).not.toEqual(first.cam.eye);
    expect(stillShotOf(first, { ...inp(flat), players }).kind).toBe("chase");
  });

  it("follows a driven bot from behind, whatever the time, and standing still only for the viewer who drives it", () => {
    const driven = [players[0]!, { ...players[1]!, driven: true }];
    // with reduced motion another viewer's driving must not move this page's tile: it stays with a bot nobody drives
    const watching = shotOf({ scene: s, players: driven, seed: 1, timeMs: 5 * SHOT_MS + 10, still: true });
    expect([watching.kind, watching.follows]).toEqual(["chase", "fcvm_bot1"]);
    expect(watching).toEqual(shotOf({ scene: s, players: driven, seed: 1, timeMs: 99, still: true }));
    for (const [still, mine] of [[false, false], [false, true], [true, true]] as const) {
      const shot = shotOf({ scene: s, players: driven, seed: 1, timeMs: 5 * SHOT_MS + 10, still, mine });
      expect(shot.follows).toBe("fcvm_bot2");
      const fwd = [-Math.sin(2), Math.cos(2)];
      const back = [shot.cam.eye[0] - 44.5, shot.cam.eye[2] - 20.5];
      expect(back[0]! * fwd[0]! + back[1]! * fwd[1]!).toBeLessThan(-5);
    }
  });

  it("aims at what the bots built when no bot shows, and at the whole region when there is nothing", () => {
    const sunk = players.map((p) => ({ ...p, y: 100 }));
    const shots = Array.from({ length: 8 }, (_, k) => shotOf({ scene: s, players: sunk, seed: 0, timeMs: k * SHOT_MS, still: false }));
    expect(shots.every((x) => x.follows === null)).toBe(true);
    const orbit = shots.find((x) => x.kind === "orbit")!;
    expect(orbit.cam.subject.slice(0, 3)).toEqual([40.5, 135, 40.5]);
    // the camera looks down at the build, so the sky is never more than the upper half of the tile
    for (let k = 0; k < 40; k++) {
      const { cam, kind } = shotOf({ scene: s, players: sunk, seed: k, timeMs: 0, still: false });
      if (kind !== "orbit") continue;
      const over = project(viewProj(cam, 1), [2 * cam.subject[0] - cam.eye[0], 131, 2 * cam.subject[2] - cam.eye[2]])!;
      expect(over[1], `seed ${k}`).toBeGreaterThan(0);
    }
    const empty = sceneOf(world({}, 64), null);
    expect(new Set(Array.from({ length: 8 }, (_, k) => shotOf({ scene: empty, players: sunk, seed: 0, timeMs: k * SHOT_MS, still: false }).kind))).toEqual(new Set(["wide"]));
  });

  it("circles from where a figure's body shows, not only the top of its head", () => {
    // a wall three blocks high, two blocks east of the point: from the east it hides the body
    const wall: Record<string, [number, number]> = {};
    for (let z = 34; z <= 46; z++) wall[`42,${z}`] = [M("planks"), 133];
    const walled = sceneOf(world(wall, 80), null);
    const { eye } = orbitCam(walled, { x: 40.5, z: 40.5 }, { az: 0, r: 15, up: 4 });
    for (let k = 1; k < 200; k++) {
      const t = k / 200;
      const at = [0, 1, 2].map((c) => eye[c]! + ([40.5, 131, 40.5][c]! - eye[c]!) * t);
      if (Math.hypot(at[0]! - 40.5, at[2]! - 40.5) > 1) expect(groundAt(walled, at[0]!, at[2]!), `${at}`).toBeLessThanOrEqual(at[1]!);
    }
  });

  it("leaves out what is wholly outside the frame, and nothing that shows", () => {
    const cam = wideCam(s, 0.7);
    const vp = viewProj(cam, 1);
    // every point of a grid of boxes that projects into the frame is in a box that is kept
    let kept = 0;
    for (let x = -256; x < 320; x += 32) {
      for (let z = -256; z < 320; z += 32) {
        const show = inView(vp, [x, 120, z], [x + 32, 150, z + 32]);
        if (show) kept++;
        for (const [px, py, pz] of [[x + 1, 121, z + 1], [x + 31, 149, z + 31], [x + 16, 135, z + 16]] as const) {
          const q = project(vp, [px, py, pz]);
          if (q !== null && Math.abs(q[0]) < 1 && Math.abs(q[1]) < 1) expect(show, `${x},${z}`).toBe(true);
        }
      }
    }
    expect(kept).toBeGreaterThan(4);
    expect(kept).toBeLessThan(200);
    // behind the eye
    const back = [cam.eye[0] * 2 - cam.target[0], cam.eye[2] * 2 - cam.target[2]] as const;
    expect(inView(vp, [back[0] - 1, 200, back[1] - 1], [back[0] + 1, 202, back[1] + 1])).toBe(false);
  });

  it("looks along each pixel's own ray: a point on it projects to that pixel", () => {
    const cam = wideCam(s, 0.7);
    const rays = cameraRays(cam, 1.6);
    for (const [px, py] of [[0, 0], [0.5, -0.25], [-0.9, 0.8]] as const) {
      const p = [0, 1, 2].map((k) => cam.eye[k]! + (rays.forward[k]! + rays.right[k]! * px + rays.up[k]! * py) * 50) as [number, number, number];
      const q = project(viewProj(cam, 1.6), p)!;
      expect(q[0]).toBeCloseTo(px, 4);
      expect(q[1]).toBeCloseTo(py, 4);
    }
  });

  it("cuts to a column that just changed, to the bot beside it when one shows", () => {
    const i = 21 * 64 + 45;
    const shot = shotOf({ scene: s, players, seed: 0, timeMs: 30_000, still: false, cue: i });
    expect(shot.follows).toBe("fcvm_bot2");
    // nobody beside it: a bot that shows keeps the camera, and with none it is the column's
    const cue = 60 * 64 + 60;
    const alone = shotOf({ scene: s, players: [], seed: 0, timeMs: 30_000, still: false, cue });
    expect([alone.follows, alone.cam.subject[0]]).toEqual([null, 60.5]);
    // no cue, or one outside the grid: the tile's own shot
    const own = shotOf({ scene: s, players, seed: 0, timeMs: 30_000, still: false });
    expect(shotOf({ scene: s, players, seed: 0, timeMs: 30_000, still: false, cue: null })).toEqual(own);
    expect(shotOf({ scene: s, players, seed: 0, timeMs: 30_000, still: false, cue })).toEqual(own);
    expect(shotOf({ scene: s, players, seed: 0, timeMs: 30_000, still: false, cue: 64 * 64 + 7 })).toEqual(own);
  });

  it("chooses the changed column a cut features when the cut begins, and never for two cuts in a row", () => {
    const seed = 0;
    // a column changed 1 s before cut 3 began: cut 3 features it
    const c3 = shotCue(null, { seed, timeMs: 3 * SHOT_MS + 5, last: { i: 77, at: 3 * SHOT_MS - 1000 } });
    expect(c3).toEqual({ cut: 3, site: 77 });
    // bots go on building: other columns change during the cut, and its subject stays
    const mid = shotCue(c3, { seed, timeMs: 3 * SHOT_MS + 6000, last: { i: 900, at: 3 * SHOT_MS + 5990 } });
    expect(mid).toBe(c3);
    // the next cut is the tile's own shot again, however fresh the last change
    const c4 = shotCue(mid, { seed, timeMs: 4 * SHOT_MS + 5, last: { i: 900, at: 4 * SHOT_MS - 10 } });
    expect(c4).toEqual({ cut: 4, site: null });
    // and the one after may feature a change again
    expect(shotCue(c4, { seed, timeMs: 5 * SHOT_MS + 5, last: { i: 901, at: 5 * SHOT_MS - 10 } })).toEqual({ cut: 5, site: 901 });
    // a change older than RECENT_CUT_MS when the cut begins, or none, is no cue
    expect(shotCue(null, { seed, timeMs: 9 * SHOT_MS, last: { i: 5, at: 9 * SHOT_MS - RECENT_CUT_MS } }).site).toBeNull();
    expect(shotCue(null, { seed, timeMs: 9 * SHOT_MS, last: null }).site).toBeNull();
    // a tile that was not drawn for a while starts over: the cut before its last cue is long past
    expect(shotCue(c3, { seed, timeMs: 8 * SHOT_MS + 5, last: { i: 12, at: 8 * SHOT_MS - 10 } })).toEqual({ cut: 8, site: 12 });
    // the cut is shotOf's own: tiles with different seeds cut at different times
    expect([cutOf(3 * SHOT_MS - 1, 0), cutOf(3 * SHOT_MS, 0), cutOf(3 * SHOT_MS - 3700, 1)]).toEqual([2, 3, 3]);
  });

  it("the stage ends flights before it waits for the GPU, and draws a still view again while a rebuild is owed", () => {
    // Pinned in the stage's source: both need a GPU that is busy at the right moment.
    const stage = readFileSync(new URL("../../app/_wall/minecraft-stage.ts", import.meta.url), "utf8");
    const frame = stage.slice(stage.indexOf("  frame(now: number, f: StageFrame): boolean {"));
    // a fork's frame must leave a tile that left the stage even while the last drawn frame is not done
    expect(frame.indexOf("this.trackFlights(now, f);")).toBeGreaterThan(0);
    expect(frame.indexOf("this.trackFlights(now, f);")).toBeLessThan(frame.indexOf("if (this.gl.busy(now)) return false;"));
    // a still view whose scene put a rebuild off (REBUILD_MIN_MS) is not yet the picture of its world
    expect(frame).toContain("if (sig === this.lastSig && this.flights.size === 0 && !this.owed && this.turn === null) return false;");
    expect(stage).toMatch(/if \(same\) return cur\.scene;\s+if \(!t\.answering && now - cur\.builtAt < REBUILD_MIN_MS && cur\.round === round\) \{\s+this\.owed = true;\s+return cur\.scene;/);
  });

  it("a tile's socket remembers changed columns by what changed, forgets them with their grid, and counts bots only", () => {
    // The rules are core's (applyDelta's columns, sameColumns, botCount: core/test/minecraft.test.ts);
    // pinned here is that the socket uses them.
    const tiles = readFileSync(new URL("../../app/_wall/minecraft-tiles.ts", import.meta.url), "utf8");
    // every column whose top block or ground changed, not the delta's `cells` alone
    expect(tiles).toContain("applyDelta(this.world, m, changed)");
    expect(tiles).toContain("for (const i of changed) {");
    // a map of another grid: the remembered indices would name other columns
    expect(tiles).toMatch(/if \(!sameColumns\(old, this\.world\)\) \{\s+this\.recent\.clear\(\);\s+this\.lastChange = null;/);
    // a person who joined is not one of the tile's bots
    expect(tiles).toContain("const bots = botCount(m.players);");
    expect(tiles).not.toContain("m.players.length");
  });

  it("puts a name over its bot's head, and none behind a hill, under the lake or outside the frame", () => {
    const cam = chaseCam(s, players[0]!);
    const ls = labelsOf(s, [players[0]!, { ...players[0]!, name: "sunk", y: 100 }], cam, 400, 400, 1);
    expect(ls.map((l) => l.name)).toEqual(["fcvm_bot1"]);
    const head = project(viewProj(cam, 1), [12.5, 130 + 2.25, 12.5])!;
    expect(ls[0]!.x).toBeCloseTo((head[0] * 0.5 + 0.5) * 400, 3);
    expect(ls[0]!.y).toBeCloseTo((0.5 - head[1] * 0.5) * 400 - 4, 3);
    // from the far side of the hill, looking at a bot behind it
    const hidden = bot(25, 31.5, 130, 0, { name: "behind" });
    const over = { ...cam, eye: [25, 133, 12] as [number, number, number], target: [25, 132, 31.5] as [number, number, number] };
    expect(labelsOf(s, [hidden], over, 400, 400, 1)).toEqual([]);
    expect(labelsOf(s, [bot(25, 16, 130, 0, { name: "front" })], over, 400, 400, 1).map((l) => l.name)).toEqual(["front"]);
  });
});

describe("the blocks round the followed player in a coarse picture", () => {
  it("are drawn one for one on the tile the viewer drives or has opened, and on no other", () => {
    const region = { x0: 100, z0: -40, w: 96, h: 96 };
    const at = (name: string, x: number, z: number): McPlayer => ({ name, x, y: 66, z, yaw: 0, bot: true, driven: false });
    const players = [at("a", 110.5, -30.5), at("b", 131, 7)];
    expect(nearOf({ opened: true }, players, "a", region, 2)).toEqual({ x: 5, z: 4 });
    expect(nearOf({ mine: true }, players, "b", region, 4)).toEqual({ x: 7, z: 11 });
    for (const t of [{}, { mine: false, opened: false }]) expect(nearOf(t, players, "a", region, 2)).toBeNull();
    // at full detail every block is; with nobody followed there is no such place
    expect(nearOf({ opened: true }, players, "a", region, 1)).toBeNull();
    for (const who of [null, "gone"]) expect(nearOf({ opened: true }, players, who, region, 2)).toBeNull();
    // the page says which tile that is
    expect(readFileSync(new URL("../../app/_wall/Minecraft.tsx", import.meta.url), "utf8")).toContain("mine: c.mine, opened: c.opened, answering:");
  });
});

describe("the sky", () => {
  it("lights a world by its time of day, and at mid-morning when its tile sends no clock", () => {
    expect(skyOf(null)).toEqual(skyOf(DEFAULT_DAY_TIME));
    const noon = skyOf(6000);
    const midnight = skyOf(18000);
    expect(noon.sunUp).toBe(true);
    expect(noon.night).toBe(0);
    expect(noon.light[1]).toBeGreaterThan(0.7);
    expect(midnight.sunUp).toBe(false);
    expect(midnight.night).toBe(1);
    expect(midnight.zenith[2]).toBeLessThan(noon.zenith[2] / 3);
    // the light always comes from above
    for (let t = 0; t < 24000; t += 500) expect(skyOf(t).light[1], String(t)).toBeGreaterThan(0.1);
    expect(skyOf(24000 + 6000)).toEqual(noon);
  });
});

describe("a fork's flight", () => {
  const from = { x: 0, y: 100, w: 200, h: 200 };
  const to = { x: 210, y: 100, w: 200, h: 200 };

  it("leaves its source, holds short of the target while the fork runs, and lands when the copy's world is in", () => {
    expect(flightProgress(0, null)).toBe(0);
    expect(flightProgress(400, null)).toBeGreaterThan(0.3);
    expect(flightProgress(60_000, null)).toBeLessThanOrEqual(0.85);
    expect(flightProgress(60_000, null)).toBeGreaterThan(0.84);
    expect(flightProgress(1200, 0)).toBe(flightProgress(1200, null));
    expect(flightProgress(1200, FLIGHT_LAND_MS)).toBe(1);
    expect(flightProgress(1200, FLIGHT_LAND_MS * 3)).toBe(1);
  });

  it("starts on the source's box, ends on the target's, and is smaller and higher between", () => {
    expect(flightBox(from, to, 0)).toEqual(from);
    const end = flightBox(from, to, 1);
    for (const k of ["x", "y", "w", "h"] as const) expect(end[k]).toBeCloseTo(to[k], 6);
    const mid = flightBox(from, to, 0.5);
    expect(mid.w).toBeCloseTo(120);
    expect(mid.x + mid.w / 2).toBeCloseTo(205);
    expect(mid.y + mid.h / 2).toBeLessThan(200);
  });
});

describe("drawing within a device's means", () => {
  it("gives up detail, then frames, then the flight when frames run long", () => {
    const b = new FrameBudget();
    expect([b.level, b.everyMs, b.step, b.still]).toEqual([0, 33, 1, false]);
    for (let k = 0; k < 19; k++) b.sample(FRAME_BUDGET_MS * 2, k);
    expect(b.level).toBe(0);
    b.sample(FRAME_BUDGET_MS * 2, 20);
    expect([b.level, b.everyMs, b.step]).toEqual([1, 33, 2]);
    for (let k = 0; k < 20; k++) b.sample(FRAME_BUDGET_MS * 2, 100 + k);
    expect([b.level, b.everyMs, b.step, b.still]).toEqual([2, 100, 2, false]);
    for (let k = 0; k < 20; k++) b.sample(FRAME_BUDGET_MS * 2, 200 + k);
    expect([b.level, b.everyMs, b.step, b.still]).toEqual([3, 1000, 4, true]);
    for (let k = 0; k < 20; k++) b.sample(FRAME_BUDGET_MS * 2, 300 + k);
    expect(b.level).toBe(3);
    // one long frame among short ones changes nothing
    const c = new FrameBudget();
    for (let k = 0; k < 20; k++) c.sample(k === 3 ? 500 : 10, k);
    expect(c.level).toBe(0);
    // three frames in a row far over the budget do not wait for twenty
    const d = new FrameBudget();
    d.sample(FRAME_BUDGET_MS * 5, 1);
    d.sample(FRAME_BUDGET_MS * 5, 2);
    expect(d.level).toBe(0);
    d.sample(FRAME_BUDGET_MS * 5, 3);
    expect(d.level).toBe(1);
    const e = new FrameBudget();
    for (const cost of [FRAME_BUDGET_MS * 5, 10, FRAME_BUDGET_MS * 5]) e.sample(cost, 1);
    expect(e.level).toBe(0);
    // nor do short frames before them (a page that starts with nothing to draw) hide them
    for (const cost of [FRAME_BUDGET_MS * 5, FRAME_BUDGET_MS * 5]) e.sample(cost, 2);
    expect(e.level).toBe(1);
  });

  it("steps down on three frames far over the budget even after a run of short ones", () => {
    // ten quick frames, then three that each took five times the budget: the quick ones
    // outvote them in the window's median, and the window is then thrown away
    const b = new FrameBudget();
    for (let k = 0; k < 10; k++) b.sample(5, k);
    for (let k = 0; k < 3; k++) b.sample(FRAME_BUDGET_MS * 5, 10 + k);
    expect(b.level).toBe(1);
  });

  it("counts the 20 s before a step up from the last window that did not keep up", () => {
    const b = new FrameBudget();
    run(b, 90, 1000);
    expect(b.level).toBe(1);
    // 19 s of keeping up, then a window that misses the display without breaking the budget
    for (let t = 2000; t <= 20_000; t += 1000) run(b, 5, t);
    run(b, 30, 20_500);
    expect(b.level).toBe(1);
    // one quick window at 21 s is not 20 s of keeping up
    run(b, 5, 21_500);
    expect(b.level).toBe(1);
    for (let t = 22_000; t <= 41_000; t += 1000) run(b, 5, t);
    expect(b.level).toBe(1);
    run(b, 5, 41_600);
    expect(b.level).toBe(0);
  });

  /** Twenty frames of `cost` ending at `at` ms. */
  const run = (b: FrameBudget, cost: number, at: number, display = 16.7) => {
    for (let k = 19; k >= 0; k--) b.sample(cost, at - k, display);
  };

  it("tries one level up after 20 s of frames that keep up with the display, whatever its rate", () => {
    const soft = new FrameBudget(true);
    expect([soft.level, soft.still]).toEqual([3, true]);
    run(soft, 5, 1000);
    expect(soft.level).toBe(3); // too soon
    run(soft, 5, 30_000);
    expect(soft.level).toBe(2);
    // a 30 Hz display finds every frame done at its next tick, 33 ms on: that is keeping up
    const thirty = new FrameBudget(true);
    run(thirty, 34, 1000, 33.3);
    run(thirty, 34, 30_000, 33.3);
    expect(thirty.level).toBe(2);
    // on a 60 Hz display the same 34 ms is a frame that missed a tick: it stays
    const sixty = new FrameBudget(true);
    run(sixty, 34, 1000, 16.7);
    run(sixty, 34, 30_000, 16.7);
    expect(sixty.level).toBe(3);
  });

  it("reads the display's tick as the median spacing of its frames, so one late callback does not make a 30 Hz display a faster one", () => {
    const steady = Array.from({ length: 30 }, () => 33.3);
    expect(displayTick(steady)).toBe(33.3);
    // one callback 25 ms late: its spacing is long and the next one short
    const late = [...steady.slice(0, 28), 58.3, 8.3];
    expect(Math.min(...late)).toBe(8.3);
    expect(displayTick(late)).toBe(33.3);
    // and with that tick a 30 Hz device's 34 ms frames keep up, as they do without the late one
    const thirty = new FrameBudget(true);
    run(thirty, 34, 1000, displayTick(late));
    run(thirty, 34, 30_000, displayTick(late));
    expect(thirty.level).toBe(2);
    // read as 8.3 ms they never would
    const misread = new FrameBudget(true);
    run(misread, 34, 1000, 8.3);
    run(misread, 34, 30_000, 8.3);
    expect(misread.level).toBe(3);
    // within 4 to 100 ms, and 100 before any frame
    expect([displayTick([]), displayTick([1, 1, 1]), displayTick([500, 500]), displayTick([16.7])]).toEqual([100, 4, 100, 16.7]);
  });

  it("waits twice as long before each recovery that follows a failed one, and starts over once one holds", () => {
    const b = new FrameBudget();
    run(b, 90, 1000);
    expect(b.level).toBe(1);
    // fast at the lower level, slow at the higher: without a backoff it would go up every 20 s for ever
    let t = 1000;
    const waits: number[] = [];
    for (let round = 0; round < 5; round++) {
      const from = t;
      while (b.level === 1) {
        t += 1000;
        run(b, 5, t);
        if (t - from > 1_000_000) throw new Error("never recovered");
      }
      waits.push(t - from);
      t += 100;
      run(b, 90, t); // the recovery fails at once
      expect(b.level).toBe(1);
    }
    expect(waits).toEqual([20_000, 40_000, 80_000, 160_000, 320_000]);
    // capped at 320 s
    let from = t;
    while (b.level === 1) run(b, 5, (t += 1000));
    expect(t - from).toBe(320_000);
    // this one holds (fast at the higher level for longer than the wait): the next failure starts over at 20 s
    run(b, 5, (t += 400_000));
    expect(b.level).toBe(0);
    run(b, 90, (t += 100));
    expect(b.level).toBe(1);
    from = t;
    while (b.level === 1) run(b, 5, (t += 1000));
    expect(t - from).toBe(20_000);
  });

  it("starts the seconds that move the clouds and the water over where every motion is back at its beginning", () => {
    expect(motionTime(MOTION_S * 1000 * 5 + 2500)).toBe(2.5);
    // the clouds have drifted a whole number of their own repeats
    expect((CLOUD_SPEED * MOTION_S) / (CLOUD_SQUARE * CLOUD_NOISE * CLOUD_REPEAT)).toBeCloseTo(1, 9);
    // the water's two pictures move by a half and a quarter of the texture's 16 pixels a step, and sway in their own steps
    for (const part of [0.5, 0.25]) expect(((WATER_PIXELS * MOTION_S) / 16) * part % 1).toBe(0);
    expect((WATER_SWAYS * MOTION_S) % WATER_SWAY_STEPS).toBe(0);
    // the clouds' shape is one that repeats, and the stage keeps its time by this
    const src = (f: string) => readFileSync(new URL(`../../app/_wall/${f}`, import.meta.url), "utf8");
    expect(src("minecraft-gl.ts")).toContain("c.x = mod(c.x, ${CLOUD_REPEAT * CLOUD_NOISE}.0);");
    expect(src("minecraft-stage.ts")).toContain("time: still ? 0 : motionTime(now),");
  });

  it("gives a new step to one tile a frame, the one its viewer plays first", () => {
    const at = (steps: (number | null)[], plays = -1) => steps.map((step, i) => ({ id: `t${i}`, step, answering: i === plays }));
    expect(stepTurn(at([2, 2, 2]), 2)).toBeNull();
    expect(stepTurn(at([null, 2, 1, 1]), 2)).toBe("t2");
    expect(stepTurn(at([1, 1, 1], 2), 2)).toBe("t2");
    expect(stepTurn(at([1, 1, 2], 2), 2)).toBe("t0");
  });

  it("holds the stage's canvas to a pixel cap, and knows a tile that is off the screen", () => {
    expect(pixelScale(1000, 800, 2)).toBeCloseTo(Math.sqrt(2_500_000 / 3_200_000) * 2);
    expect(pixelScale(800, 600, 1)).toBe(1);
    expect(onScreen({ x: 10, y: 700, w: 100, h: 100 }, 400, 800)).toBe(true);
    expect(onScreen({ x: 10, y: 800, w: 100, h: 100 }, 400, 800)).toBe(false);
    expect(onScreen({ x: -100, y: 0, w: 100, h: 100 }, 400, 800)).toBe(false);
  });
});
