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
      const touch = lifted;
      lifted = null;
      // A keyboard's click has no count, and a mouse says it is one: neither is the finger's.
      const own = e.detail === 0 || (e.nativeEvent as globalThis.PointerEvent).pointerType === "mouse";
      if (!own && touch !== null && touch.button === e.currentTarget && e.timeStamp - touch.at < SAME_PRESS_MS) return;
      act();
    },
  };
}
