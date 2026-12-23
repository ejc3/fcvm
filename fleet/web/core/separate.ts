// Tiles that are separate pictures (the phones, the Windows desktops): each shows its own newest
// frame. The common t (sync.ts) is for the wall, whose tiles are parts of one picture. A desktop
// or a screen that stands still is sent once a second, so how far one tile's frame is behind
// another's says nothing here; only a stream that has stopped sending dims its tile.

import { FramePacer } from "./pace.ts";
import { SAME_T_EPS, type SyncChoice, type TileShow } from "./sync.ts";

/**
 * How often a sender repeats a picture that stands still, ms: a Windows bridge
 * (fleet/windows/bridge/bridge.cpp, `encode_loop`) and a phone's streamer
 * (fleet/phone/streamer/source.cpp, `run`).
 */
export const STILL_RESEND_MS = 1000;
/** A stream with no new frame for this long has stopped: it has missed a repeat. */
export const STALLED_MS = 2 * STILL_RESEND_MS;

export interface SeparateTile {
  id: string;
  /** Scene times of the frames held, ascending. */
  ts: readonly number[];
  /** Local ms at which the stream's newest frame was decoded, a repeat of a standing picture too. */
  freshAt: number | null;
  /** Local ms at which the frame at `t` was decoded, or null when unknown. */
  decodedAt: (t: number) => number | null;
}

export interface SeparateInput {
  tiles: readonly SeparateTile[];
  /** The choice on screen. */
  prev: SyncChoice;
  /** Local ms. */
  now: number;
  refreshMs: number;
  /** Draw each tile on an even schedule (pace.ts). */
  paced: boolean;
}

/**
 * What each tile shows: its newest frame (or, paced, the newest one due), `behind` (drawn
 * dimmed) once its stream has stopped. T is the latest frame time shown.
 */
export class SeparatePictures {
  private pacers = new Map<string, FramePacer>();

  reset(): void {
    this.pacers.clear();
  }

  choose(i: SeparateInput): SyncChoice {
    const show = new Map<string, TileShow>();
    let T: number | null = null;
    for (const tile of i.tiles) {
      if (tile.ts.length === 0) {
        show.set(tile.id, { kind: "empty" });
        continue;
      }
      const was = i.prev.show.get(tile.id);
      const prevT = was?.kind === "sync" || was?.kind === "behind" ? was.t : null;
      const pick = (maxT: number): SyncChoice => {
        let t = tile.ts[0]!;
        for (const x of tile.ts) if (x <= maxT + SAME_T_EPS) t = x;
        return { T: t, show: new Map() };
      };
      let t: number;
      if (i.paced) {
        let pacer = this.pacers.get(tile.id);
        if (!pacer) this.pacers.set(tile.id, (pacer = new FramePacer()));
        t = pacer.choose({ now: i.now, refreshMs: i.refreshMs, prevT, maxT: Infinity, pick, readyMs: (c) => tile.decodedAt(c.T!) }).T!;
      } else {
        t = pick(Infinity).T!;
      }
      const stalled = tile.freshAt !== null && i.now - tile.freshAt > STALLED_MS;
      show.set(tile.id, { kind: stalled ? "behind" : "sync", t });
      if (T === null || t > T) T = t;
    }
    return { T: T ?? i.prev.T, show };
  }
}
