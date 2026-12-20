"use client";

// A page's caption, at the bottom left: its title, a line on what it shows, and the "What is
// this?" control. One component for all five pages; the words come from core/landing.ts.

import { createPortal } from "react-dom";
import { useContext, useEffect, useId, useRef, useState, type CSSProperties, type KeyboardEvent as ReactKeyboardEvent, type ReactNode } from "react";
import { landingPanelText, type LandingView, type LegendEntry } from "../../core/index.ts";
import "./landing.css";
import { ExplainerButton, ExplainerContext, RELEASE_HELD_EVENT } from "./ExplainerButton.tsx";

export { RELEASE_HELD_EVENT };

/**
 * The control and its panel keep their keys to themselves: a taken-over server's handlers listen on
 * the window, so Space on Close or a movement key would otherwise reach the game. Nothing is
 * prevented, so a button still activates on Space and Enter. Escape is taken in the capture phase below.
 */
const keepKeys = (e: ReactKeyboardEvent) => {
  if (e.key !== "Escape") e.stopPropagation();
};

/**
 * What the panel takes from the page's key handlers it also owes back: a key held when focus
 * moves here has its keyup swallowed above, so the page is told to let go of everything it holds
 * (the same as the window losing focus) when focus enters the control or the panel, and when the
 * panel opens. Minecraft's take-over listens; the other pages hold no keys.
 */
const releaseHeld = () => window.dispatchEvent(new Event(RELEASE_HELD_EVENT));

/** A legend mark, drawn with the Potato tiles' own phase styles. */
function Mark({ m, colour }: { m: LegendEntry["mark"]; colour: string }) {
  return (
    <span className="potato-swatch" data-phase={m.phase} data-holder={m.holder ? "true" : undefined} style={{ ["--c" as string]: colour } as CSSProperties} aria-hidden="true">
      {m.wake !== undefined ? (
        <span className="wake-bar">
          <span style={{ width: `${m.wake * 100}%` }} />
        </span>
      ) : null}
      {m.holder ? <span className="lg-ball" /> : null}
    </span>
  );
}

function Label({ e }: { e: LegendEntry }) {
  return (
    <>
      {e.label !== null ? <span className="lg-label">{e.label}</span> : <span className="sr-only">{e.sr}</span>}
      {e.detail ? <span className="lg-detail">{e.detail}</span> : null}
    </>
  );
}

/** The legend as a list, for the "What is this?" panel: the phases' tints and what a colour step means. */
export function PotatoLegend({ legend, colour, id }: { legend: NonNullable<LandingView["legend"]>; colour: string; id?: string }) {
  const h = useId();
  return (
    <section className="lg lg-list" aria-labelledby={h} data-testid="potato-legend" id={id}>
      <h2 id={h}>{legend.title}</h2>
      <ul>
        {legend.strip.map((e) => (
          <li key={e.key}>
            <Mark m={e.mark} colour={colour} />
            <span className="lg-text">
              <Label e={e} />
            </span>
          </li>
        ))}
        <li>
          <span className="lg-text">{legend.catchNote}</span>
        </li>
      </ul>
    </section>
  );
}

/** The caption: like a film's, under the picture or over its bottom edge. `children`: what else a page says once. */
export function PageCaption({ title, landing, colour = "", children }: { title: string; landing: LandingView; colour?: string; children?: ReactNode }) {
  return (
    <div className="page-caption" data-hud-box="">
      <h1>{title}</h1>
      <Landing landing={landing} colour={colour} />
      {children}
    </div>
  );
}

/** The page's line, and the "What is this?" button with its panel (a popover above it on a wide screen, a sheet on a phone). */
export function Landing({ landing, colour, sheet = "bottom" }: { landing: LandingView; colour: string; sheet?: "top" | "bottom" }) {
  const [open, setOpen] = useState(false);
  const btnRef = useRef<HTMLButtonElement | null>(null);
  const panelRef = useRef<HTMLDivElement | null>(null);
  const panelId = useId();
  const [anchor, setAnchor] = useState<{ x: number; y: number } | null>(null);
  // The panel sits outside the explainer's inert wrapper, so it closes when the card opens (the
  // card then has the focus and the Escape).
  const explaining = useContext(ExplainerContext)?.open ?? false;
  useEffect(() => {
    if (explaining) setOpen(false);
  }, [explaining]);

  useEffect(() => {
    if (!open) return;
    panelRef.current?.focus();
    const close = (back: boolean) => {
      setOpen(false);
      if (back) btnRef.current?.focus();
    };
    // The topmost layer takes Escape: the panel closes and nothing under it (a taken-over server, an opened phone) sees the key.
    const key = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.stopPropagation();
      e.preventDefault();
      close(true);
    };
    window.addEventListener("keydown", key, true);
    return () => window.removeEventListener("keydown", key, true);
  }, [open]);

  const text = landingPanelText(landing);
  return (
    <div className="landing" data-testid="landing">
      <p className="landing-line" data-testid="landing-line" onKeyDown={keepKeys} onKeyUp={keepKeys} onFocus={releaseHeld}>
        <span data-testid="landing-text">{landing.line}</span>{" "}
        <button ref={btnRef} type="button" className="landing-btn" aria-expanded={open} aria-controls={open ? panelId : undefined} data-testid="landing-button" data-explainer-return="" onClick={() => {
          const r = btnRef.current?.getBoundingClientRect();
          if (r) setAnchor({ x: r.left, y: window.innerHeight - r.top - 6 });
          releaseHeld();
          setOpen((o) => !o);
        }}>
          {landing.button}
        </button>
      </p>
      {open && typeof document !== "undefined"
        ? createPortal(
        <>
        {/* A tap outside takes the whole pointer sequence (down, up, click) and only closes the panel: nothing under it sees it. */}
        <div className="landing-backdrop" data-testid="landing-backdrop" onPointerDown={(e) => e.stopPropagation()} onPointerUp={(e) => e.stopPropagation()} onClick={(e) => { e.stopPropagation(); setOpen(false); }} />
        <div ref={panelRef} id={panelId} className="landing-panel" data-sheet={sheet} role="dialog" aria-label="What this page shows" tabIndex={-1} data-testid="landing-panel" onKeyDown={keepKeys} onKeyUp={keepKeys} onFocus={releaseHeld} style={{ ["--lx" as string]: `${Math.min(anchor?.x ?? 0, Math.max(0, window.innerWidth - 436))}px`, ["--lb" as string]: `${anchor?.y ?? 0}px` }}>
          <button type="button" className="landing-close" aria-label="Close" data-testid="landing-close" onClick={() => { setOpen(false); btnRef.current?.focus(); }}>
            Close
          </button>
          {text.map((t) => (
            <p key={t}>{t}</p>
          ))}
          {landing.legend ? <PotatoLegend legend={landing.legend} colour={colour} /> : null}
          {/* The mode's explainer card: this panel closes, and focus comes back to What is this? */}
          <p>
            <ExplainerButton as="text" before={() => { setOpen(false); return btnRef.current; }} />
          </p>
        </div>
        </>,
        (btnRef.current?.closest("[data-landing-root]") as HTMLElement | null) ?? document.body,
      )
        : null}
    </div>
  );
}
