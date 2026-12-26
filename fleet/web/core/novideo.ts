// What a page says while it has no live video: the Phones, Windows and Minecraft pages have no
// broadcast to show instead, so their pictures are dark until the coordinator gives this page a
// place (PROTOCOL.md, "admission").

import type { ClientState } from "./store.ts";

/** What a dark tile says; the card over the stage says why. */
export const NO_VIDEO_TILE = "No live video in this tab.";
/** The same while the "One check first" card is up: passing it brings the video. */
export const CHECK_TILE = "Starts after the check.";

/** What the dark tiles of a page with no live video say; null when it has it or has not heard. */
export function darkTile(s: ClientState): string | null {
  const a = s.admission;
  if (a === null || !a.locked) return null;
  return a.verify ? CHECK_TILE : NO_VIDEO_TILE;
}

export interface NoVideo {
  /** Why, in the coordinator's words, and what happens next. */
  text: string;
  /** Moves the live video here from another tab of this browser (`take_seat`); null when none has it. */
  button: string | null;
}

/**
 * The card of a page with no live video; null when it has it, or while the "One check first"
 * card is up, which says what to do.
 */
export function noVideo(s: ClientState): NoVideo | null {
  const a = s.admission;
  if (a === null || !a.locked || a.verify) return null;
  const why = a.reason ?? "There is no live video for this page.";
  return a.movable
    ? { text: why, button: "Watch here instead" }
    : { text: `${why} It starts here by itself as soon as there is room.`, button: null };
}
