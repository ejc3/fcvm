// How the players of a tile move between two messages: a tile sends their places a few times a
// second, and the page draws them more often. Each figure glides to its last known place, and its
// legs swing with the ground it covers. Pure: the page passes the time in.

import type { ScenePlayer } from "./minecraft3d.ts";

/** A figure is this close to its place (one part in e left) after so long, ms. */
const GLIDE_MS = 90;
/** Further than this from its last place it did not walk there: it is put there. */
const JUMP_BLOCKS = 6;
/** How far a leg swings at a walk, radians, and how far a stride carries, blocks. */
const SWING = 0.75;
const STRIDE_BLOCKS = 2.6;

interface Walker {
  x: number;
  y: number;
  z: number;
  yaw: number;
  /** Radians of the swing's circle, and how much of it shows (0 standing, 1 walking). */
  phase: number;
  pace: number;
}

export class McGait {
  private at = Number.NaN;
  private world = "";
  private walkers = new Map<string, Walker>();

  /**
   * The players of `world` (the key of the launch they are in) as they are drawn at `now`; with
   * `still`, exactly where they were said to be, standing.
   */
  step(world: string, players: readonly ScenePlayer[], now: number, still: boolean): ScenePlayer[] {
    const dt = Number.isNaN(this.at) ? 0 : Math.max(0, now - this.at);
    this.at = now;
    if (world !== this.world) this.walkers.clear();
    this.world = world;
    const next = new Map<string, Walker>();
    const out = players.map((p): ScenePlayer => {
      const w = this.walkers.get(p.name);
      if (still || w === undefined || Math.hypot(p.x - w.x, p.y - w.y, p.z - w.z) > JUMP_BLOCKS) {
        next.set(p.name, { x: p.x, y: p.y, z: p.z, yaw: p.yaw, phase: 0, pace: 0 });
        return p;
      }
      const k = 1 - Math.exp(-dt / GLIDE_MS);
      const dx = (p.x - w.x) * k;
      const dz = (p.z - w.z) * k;
      const gone = Math.hypot(dx, dz);
      // the short way round
      const turn = Math.atan2(Math.sin(p.yaw - w.yaw), Math.cos(p.yaw - w.yaw)) * k;
      const walking = dt > 0 ? Math.min(1, gone / dt / 0.0025) : 0;
      const n: Walker = {
        x: w.x + dx,
        y: w.y + (p.y - w.y) * k,
        z: w.z + dz,
        yaw: w.yaw + turn,
        phase: w.phase + (gone / STRIDE_BLOCKS) * Math.PI * 2,
        pace: w.pace + (walking - w.pace) * (1 - Math.exp(-dt / 140)),
      };
      next.set(p.name, n);
      return { ...p, x: n.x, y: n.y, z: n.z, yaw: n.yaw, stride: Math.sin(n.phase) * SWING * n.pace };
    });
    this.walkers = next;
    return out;
  }
}
