"use client";

// The card over a mode's demo the first time a visitor opens it (core/explainer.ts holds the words).
// page.tsx reads the dismissal cookie and decides `startOpen`, so the server's HTML already holds
// the card, or does not: it never appears after the page has drawn, and a visitor who closed it
// never sees it flash. Closing writes the cookie from script at once and asks the server to set it
// too (app/explained/route.ts), because Safari keeps a script's cookie 7 days at most.
// ExplainerButton (ExplainerButton.tsx) opens the card again. While it is open the demo is inert
// and keys pressed outside the card reach nothing. The card is static: no timer, no
// animation, no backdrop filter, so the demo under it keeps drawing at its own cost.

import { useCallback, useEffect, useId, useMemo, useRef, useState, type KeyboardEvent as ReactKeyboardEvent, type ReactNode } from "react";
import { CLOSE, EXPLAINERS, LEAD, explainedCookie, type ExplainerMode } from "../../core/explainer.ts";
import { RELEASE_HELD_EVENT } from "./Landing.tsx";
import { ExplainerContext } from "./ExplainerButton.tsx";
import "./explainer.css";

/** Keys pressed in the card stay in it: a taken-over server or phone listens on the window. Escape is taken in the capture phase below. */
const keepKeys = (e: ReactKeyboardEvent) => {
  if (e.key !== "Escape") e.stopPropagation();
};

const visible = (el: HTMLElement) => el.isConnected && el.getClientRects().length > 0;

/** Where focus goes when the card closes and nothing opened it (the server drew it): a control marked for it that is on screen. */
const RETURN_SELECTOR = "[data-explainer-return]";

function remember(mode: ExplainerMode): void {
  try {
    document.cookie = explainedCookie(mode, { secure: window.location.protocol === "https:" });
  } catch {
    // The setter throws where cookies are blocked (a SecurityError): the server's cookie below is the one that counts then.
  }
  // The lasting copy: the server's Set-Cookie keeps its year in Safari. A failure leaves the script's copy.
  void fetch("/explained", { method: "POST", body: mode, keepalive: true, credentials: "same-origin" }).catch(() => undefined);
}

export function ExplainerProvider({ mode, startOpen, children }: { mode: ExplainerMode; startOpen: boolean; children: ReactNode }) {
  const [open, setOpen] = useState(startOpen);
  const buttons = useRef(new Set<HTMLButtonElement>());
  /** Where focus was when the card opened, to go back to when it closes. */
  const back = useRef<HTMLElement | null>(null);
  const focusAfter = useRef<HTMLElement | null>(null);

  const show = useCallback((from: HTMLElement | null) => {
    back.current = from;
    window.dispatchEvent(new Event(RELEASE_HELD_EVENT));
    setOpen(true);
  }, []);

  const close = useCallback(() => {
    remember(mode);
    setOpen(false);
    const to = back.current;
    back.current = null;
    focusAfter.current = to && visible(to) ? to : ([...buttons.current].find(visible) ?? [...document.querySelectorAll<HTMLElement>(RETURN_SELECTOR)].find(visible) ?? null);
  }, [mode]);

  // Focus goes back once the card is gone and the page under it is no longer inert.
  useEffect(() => {
    if (open) return;
    focusAfter.current?.focus();
    focusAfter.current = null;
  }, [open]);

  // A control that goes while it holds focus (the wall's temporary icon, once the first snapshot
  // brings its About panel) hands focus to a control that stays, rather than to the page.
  const register = useCallback((el: HTMLButtonElement | null) => {
    if (el === null) return;
    buttons.current.add(el);
    return () => {
      buttons.current.delete(el);
      if (document.activeElement === el) [...document.querySelectorAll<HTMLElement>(RETURN_SELECTOR)].find(visible)?.focus();
    };
  }, []);

  const value = useMemo(() => ({ mode, open, show, register }), [mode, open, show, register]);
  return (
    <ExplainerContext.Provider value={value}>
      {/* The demo, inert while the card is open: nothing in it takes focus, a click or a key,
          including what it mounts after the card opened (a sleep card, a pop-up). */}
      <div className="explainer-page" inert={open}>
        {children}
      </div>
      {open ? <ExplainerCard mode={mode} onClose={close} /> : null}
    </ExplainerContext.Provider>
  );
}

function ExplainerCard({ mode, onClose }: { mode: ExplainerMode; onClose: () => void }) {
  const e = EXPLAINERS[mode];
  const titleId = useId();
  const cardRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    // Focus moves into the card once it is on screen, whether the server drew it or a click opened it.
    cardRef.current?.focus();
    window.dispatchEvent(new Event(RELEASE_HELD_EVENT));
    // The topmost layer takes the keys, in the capture phase before any of the demo's window
    // listeners: Escape closes the card, and a key pressed with focus outside it (on the page
    // itself) reaches nothing, while Tab brings focus back into the card.
    const outside = (ev: KeyboardEvent) => {
      const card = cardRef.current;
      if (card === null || (ev.target instanceof Node && card.contains(ev.target))) return false;
      ev.stopPropagation();
      return true;
    };
    const down = (ev: KeyboardEvent) => {
      if (ev.key === "Escape") {
        ev.stopPropagation();
        ev.preventDefault();
        onClose();
      } else if (outside(ev) && ev.key === "Tab") {
        ev.preventDefault();
        cardRef.current?.focus();
      }
    };
    window.addEventListener("keydown", down, true);
    window.addEventListener("keyup", outside, true);
    return () => {
      window.removeEventListener("keydown", down, true);
      window.removeEventListener("keyup", outside, true);
    };
  }, [onClose]);

  // Tab stays inside the card while it is open.
  const trap = (ev: ReactKeyboardEvent<HTMLDivElement>) => {
    keepKeys(ev);
    if (ev.key !== "Tab") return;
    const focusable = [...(cardRef.current?.querySelectorAll<HTMLElement>("button, a[href]") ?? [])];
    if (focusable.length === 0) return;
    const first = focusable[0]!;
    const last = focusable[focusable.length - 1]!;
    const at = document.activeElement;
    if (ev.shiftKey && (at === first || at === cardRef.current)) {
      ev.preventDefault();
      last.focus();
    } else if (!ev.shiftKey && at === last) {
      ev.preventDefault();
      first.focus();
    }
  };

  return (
    <div className="explainer" data-testid="explainer" data-mode={mode}>
      {/* A press outside closes the card, and nothing under it sees the press. */}
      <div
        className="explainer-scrim"
        data-testid="explainer-scrim"
        onPointerDown={(ev) => ev.stopPropagation()}
        onPointerUp={(ev) => ev.stopPropagation()}
        onClick={(ev) => {
          ev.stopPropagation();
          onClose();
        }}
      />
      <div ref={cardRef} className="explainer-card" role="dialog" aria-modal="true" aria-labelledby={titleId} tabIndex={-1} onKeyDown={trap} onKeyUp={keepKeys}>
        <h2 id={titleId}>{e.title}</h2>
        <p className="explainer-lead">{LEAD}</p>
        {e.body.map((t) => (
          <p key={t}>{t}</p>
        ))}
        <h3>{e.listTitle}</h3>
        <ul>
          {e.list.map((t) => (
            <li key={t}>{t}</li>
          ))}
        </ul>
        <button type="button" className="explainer-close" data-testid="explainer-close" onClick={onClose}>
          {CLOSE}
        </button>
      </div>
    </div>
  );
}
