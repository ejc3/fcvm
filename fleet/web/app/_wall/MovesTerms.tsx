"use client";

// Words with their meanings. One meaning at a time is shown, over its word, or under it where there is no
// room: while the mouse or the keyboard's focus is on the word, or after a tap, until the next one.

import { createContext, useContext, useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type Dispatch, type ReactNode, type SetStateAction } from "react";
import { MOVES_TERMS, type MovesTerm } from "../../core/moves-terms.ts";

const Open = createContext<readonly [MovesTerm | null, Dispatch<SetStateAction<MovesTerm | null>>]>([null, () => undefined]);

/** The paragraph, which bounds the meanings' width. */
export function MovesTerms({ className, testId, children }: { className: string; testId: string; children: ReactNode }) {
  const [open, setOpen] = useState<MovesTerm | null>(null);
  const value = useMemo(() => [open, setOpen] as const, [open]);
  const all = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (open === null) return;
    const close = () => setOpen(null);
    const key = (e: KeyboardEvent) => e.key === "Escape" && close();
    const press = (e: Event) => !(e.target instanceof Element && all.current?.contains(e.target) && e.target.closest("[data-term]")) && close();
    document.addEventListener("keydown", key);
    document.addEventListener("pointerdown", press);
    window.addEventListener("resize", close);
    return () => {
      document.removeEventListener("keydown", key);
      document.removeEventListener("pointerdown", press);
      window.removeEventListener("resize", close);
    };
  }, [open]);
  return (
    <div ref={all} className={className} data-testid={testId}>
      <Open.Provider value={value}>{children}</Open.Provider>
    </div>
  );
}

export function Term({ id, children }: { id: MovesTerm; children: ReactNode }) {
  const [now, setOpen] = useContext(Open);
  const open = now === id;
  const word = useRef<HTMLButtonElement>(null);
  const tip = useRef<HTMLSpanElement>(null);
  const finger = useRef(false);
  const tipId = useId();
  const { name, text } = MOVES_TERMS[id];

  useLayoutEffect(() => {
    const t = tip.current;
    const frame = t?.offsetParent?.getBoundingClientRect();
    const at = word.current?.getBoundingClientRect();
    if (!open || !t || !frame || !at) return;
    t.style.left = `${Math.max(0, Math.min(at.left - frame.left, frame.width - t.offsetWidth))}px`;
    t.style.top = `${(at.top < t.offsetHeight ? at.bottom : at.top - t.offsetHeight) - frame.top}px`;
  }, [open]);

  const focused = () => word.current?.matches(":focus-visible") === true;
  const leave = () => setOpen((was) => (was === id && !focused() ? null : was));
  return (
    // A finger enters and leaves with each tap: its click is what counts.
    <span data-term={id} onPointerEnter={(e) => e.pointerType === "mouse" && setOpen(id)} onPointerLeave={(e) => e.pointerType === "mouse" && leave()} onPointerDown={(e) => (finger.current = e.pointerType !== "mouse")}>
      <button
        ref={word}
        type="button"
        className="moves-term"
        aria-describedby={tipId}
        onFocus={() => focused() && setOpen(id)}
        onBlur={() => setOpen((was) => (was === id ? null : was))}
        onClick={() => setOpen((was) => (was === id && finger.current ? null : id))}
      >
        {children}
      </button>
      <span ref={tip} id={tipId} role="tooltip" className="moves-tip" hidden={!open}>
        <span>
          <b>{name}</b> {text}
        </span>
      </span>
    </span>
  );
}
