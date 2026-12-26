import type { MouseEvent, PointerEvent } from "react";

/** A click this soon after a finger lifted is that same press. */
const SAME_PRESS_MS = 700;

let lifted: { button: Element; at: number } | null = null;

/**
 * Handlers for a button that acts when a finger lifts from it. Safari on a phone can leave a quick
 * tap without its click (it may be half of a double tap, or have changed something under the
 * finger), and then the press is lost. A mouse and a keyboard go by the click.
 */
export function press(act: () => void) {
  return {
    onPointerUp: (e: PointerEvent<HTMLButtonElement>) => {
      if (e.pointerType !== "touch") return;
      // The finger that slid off the button has changed its mind; the event still comes here.
      const r = e.currentTarget.getBoundingClientRect();
      if (e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom) return;
      lifted = { button: e.currentTarget, at: e.timeStamp };
      act();
    },
    onClick: (e: MouseEvent<HTMLButtonElement>) => {
      if (lifted !== null && lifted.button === e.currentTarget && e.timeStamp - lifted.at < SAME_PRESS_MS) {
        lifted = null;
        return;
      }
      act();
    },
  };
}
