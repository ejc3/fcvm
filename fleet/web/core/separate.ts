// Screens that stand still: a Windows desktop or a phone is then sent once a second, so how far
// one tile's frame is behind another's does not say its stream has stopped. Its tile is dimmed
// only when nothing has arrived for two of those sends. Tiles that are separate pictures (the
// desktops, the phones apart or opened) each draw their own newest frame. The phones stitched
// into one picture keep the common t (sync.ts), as the wall does.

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

/** Whether a tile's stream has stopped: no frame of it has arrived for STALLED_MS. */
function stalled(tile: SeparateTile, now: number): boolean {
  return tile.freshAt !== null && now - tile.freshAt > STALLED_MS;
}

/**
 * A common-t choice with its dimming decided by arrival: every tile keeps the frame chosen for
 * it, and is `behind` (dimmed) only once its stream has stopped. For one picture whose parts
 * may stand still. A tile whose stream lags but still arrives is therefore drawn at its own
 * older t, undimmed: to the page, a lag and a standing picture's repeated stamp look the same.
 */
export function dimByArrival(choice: SyncChoice, tiles: readonly SeparateTile[], now: number): SyncChoice {
  const show = new Map(choice.show);
  for (const tile of tiles) {
    const was = show.get(tile.id);
    if (was?.kind === "sync" || was?.kind === "behind") show.set(tile.id, { kind: stalled(tile, now) ? "behind" : "sync", t: was.t });
  }
  return { T: choice.T, show };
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
      show.set(tile.id, { kind: stalled(tile, i.now) ? "behind" : "sync", t });
      if (T === null || t > T) T = t;
    }
    return { T: T ?? i.prev.T, show };
  }
}
