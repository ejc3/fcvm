"use client";

// The control that opens a mode's explainer card again (Explainer.tsx draws the card). It sits in
// the top row after the mode links (ModeSwitch), and as a line of text in the panels that explain a
// page: the wall's About drawer, whose desktop row has no room for it, and the "What is this?"
// panel (Landing.tsx), which also serves screens too narrow for it in the row.

import { createContext, useContext, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { REOPEN, type ExplainerMode } from "../../core/explainer.ts";

export interface ExplainerCtx {
  mode: ExplainerMode;
  open: boolean;
  /** Opens the card; closing it returns focus to `from` while that is on screen. */
  show: (from: HTMLElement | null) => void;
  /** The top row's control registers itself, so closing the card can return focus to it. */
  register: (el: HTMLButtonElement | null) => (() => void) | undefined;
}

/** The control keeps its keys to itself, as Landing.tsx's does: a taken-over server listens on the window, so Space here would jump. Space and Enter still activate it. */
const keepKeys = (e: ReactKeyboardEvent) => {
  if (e.key !== "Escape") e.stopPropagation();
};

/** The event that tells the page to let go of every key it holds (a taken-over server's handlers listen); Landing.tsx re-exports it. */
export const RELEASE_HELD_EVENT = "fleet:release-held";
const releaseHeld = () => window.dispatchEvent(new Event(RELEASE_HELD_EVENT));

export const ExplainerContext = createContext<ExplainerCtx | null>(null);

/**
 * Opens the mode's card again: an icon in the top row, or a line of text in a panel ("text").
 * `before` runs first (a panel closes itself) and may name where focus goes when the card closes.
 * Nothing outside an ExplainerProvider.
 */
export function ExplainerButton({ as = "icon", before }: { as?: "icon" | "text"; before?: () => HTMLElement | null | undefined }) {
  const ctx = useContext(ExplainerContext);
  if (ctx === null) return null;
  const open = (from: HTMLElement) => ctx.show(before?.() ?? from);
  if (as === "text") {
    return (
      <button type="button" className="link explainer-open-text" aria-haspopup="dialog" aria-expanded={ctx.open} data-testid="explainer-open-text" onClick={(ev) => open(ev.currentTarget)}>
        {REOPEN}
      </button>
    );
  }
  return (
    <button
      ref={ctx.register}
      type="button"
      className="icon-btn explainer-open"
      aria-label={REOPEN}
      title={REOPEN}
      aria-haspopup="dialog"
      aria-expanded={ctx.open}
      data-testid="explainer-open"
      onKeyDown={keepKeys}
      onKeyUp={keepKeys}
      onFocus={releaseHeld}
      onClick={(ev) => open(ev.currentTarget)}
    >
      <svg viewBox="0 0 20 20" width="20" height="20" aria-hidden="true" focusable="false">
        <circle cx="10" cy="10" r="8.25" fill="none" stroke="currentColor" strokeWidth="1.5" />
        <circle cx="10" cy="6.1" r="1.15" fill="currentColor" />
        <path d="M10 8.9v5.6" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
      </svg>
    </button>
  );
}
