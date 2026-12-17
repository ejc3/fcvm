// Decisions for one frame socket and its decoder, kept out of the worker so
// they can be tested.

import { CLOCK_BACK_S } from "./sync.ts";

/** Chunks the decoder may hold undecoded before the page starts dropping. */
export const MAX_DECODE_QUEUE = 8;

export interface StreamCtl {
  /** The height in the URL the socket was opened with. */
  openedHeight: number;
  /** The height last sent as {"h"} on this socket, if any. */
  sentHeight: number | null;
  /** The height the page wants now. */
  wanted: number;
  open: boolean;
}

export function newStream(height: number): StreamCtl {
  return { openedHeight: height, sentHeight: null, wanted: height, open: false };
}

export function streamOpened(s: StreamCtl, open: boolean): StreamCtl {
  return { ...s, open };
}

export function wantHeight(s: StreamCtl, height: number): StreamCtl {
  return { ...s, wanted: height };
}

/** The height to send now, or null: the socket is not open, or already has it. */
export function heightToSend(s: StreamCtl): number | null {
  if (!s.open) return null;
  return s.wanted === (s.sentHeight ?? s.openedHeight) ? null : s.wanted;
}

export function heightSent(s: StreamCtl, height: number): StreamCtl {
  return { ...s, sentHeight: height };
}

/**
 * Whether to decode a chunk. A decoder that is backed up drops chunks; once a
 * chunk is dropped, deltas cannot decode, so it waits for the next keyframe.
 */
export function admitChunk(
  s: { waitingKey: boolean },
  c: { keyframe: boolean; queueSize: number },
): { decode: boolean; waitingKey: boolean } {
  if (c.queueSize > MAX_DECODE_QUEUE) return { decode: false, waitingKey: true };
  if (s.waitingKey && !c.keyframe) return { decode: false, waitingKey: true };
  return { decode: true, waitingKey: false };
}

/**
 * How far in scene time a restart skips, at least. The renderer empties a subscriber's queue
 * once its oldest frame has waited 200 ms (fleet/PROTOCOL.md, "Frames"), so every restart
 * skips more than that.
 */
export const RESTART_SKIP_S = 0.2;

/**
 * Counts the times the renderer emptied this stream's queue because the link did not take its
 * frames in time, and started it again at a keyframe. Three things tell that from a renderer or
 * an app that drew nothing for a while:
 * - the renderer's frame numbers skip (it numbers the frames it drew, sent or not), while a phone
 *   whose screen stands still keeps its number and sends the same picture once a second;
 * - the first frame after the gap is a keyframe;
 * - the header is the one before the gap: a new size or picture also starts at a keyframe, and
 *   may skip the frames drawn while it was made.
 */
export class RestartCounter {
  count = 0;
  private last: { t: number; frame: number } | null = null;
  private header: string | null = null;
  private changed = false;

  /** A new socket: its first frame follows nothing. */
  opened(): void {
    this.last = null;
    this.header = null;
    this.changed = false;
  }

  onHeader(text: string): void {
    if (text !== this.header) this.changed = true;
    this.header = text;
  }

  arrived(f: { t: number; frame: number; keyframe: boolean }): void {
    const p = this.last;
    this.last = { t: f.t, frame: f.frame };
    const changed = this.changed;
    this.changed = false;
    if (p === null || !f.keyframe || changed) return;
    const skip = f.t - p.t;
    if (f.frame - p.frame > 1 && skip > RESTART_SKIP_S && skip < CLOCK_BACK_S) this.count++;
  }
}
