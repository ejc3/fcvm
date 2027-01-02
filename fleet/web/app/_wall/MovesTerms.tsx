"use client";

// A word with its meaning, shown over it while the mouse or the keyboard's focus is on it, or after a tap.

import { useEffect, useId, useLayoutEffect, useRef, useState, type PointerEvent, type ReactNode } from "react";
import { MOVES_TERMS, type MovesTerm } from "../../core/moves-terms.ts";

/** The nearest positioned ancestor bounds the tip: it stays within that one's width. */
export function Term({ id, children }: { id: MovesTerm; children: ReactNode }) {
  const [open, setOpen] = useState(false);
  const word = useRef<HTMLButtonElement>(null);
  const whole = useRef<HTMLSpanElement>(null);
  const tip = useRef<HTMLSpanElement>(null);
  const tipId = useId();
  const { name, text } = MOVES_TERMS[id];

  useLayoutEffect(() => {
    const t = tip.current;
    const frame = t?.offsetParent?.getBoundingClientRect();
    const at = word.current?.getClientRects()[0];
    if (!open || !t || !frame || !at) return;
    t.style.left = `${Math.max(0, Math.min(at.left - frame.left, frame.width - t.offsetWidth))}px`;
    t.style.bottom = `${frame.bottom - at.top}px`;
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const key = (e: KeyboardEvent) => e.key === "Escape" && setOpen(false);
    const press = (e: Event) => !whole.current?.contains(e.target as Node) && setOpen(false);
    document.addEventListener("keydown", key);
    document.addEventListener("pointerdown", press);
    return () => {
      document.removeEventListener("keydown", key);
      document.removeEventListener("pointerdown", press);
    };
  }, [open]);

  // A finger enters and leaves with each tap; its click opens the tip.
  const mouse = (to: boolean) => (e: PointerEvent) => e.pointerType === "mouse" && setOpen(to);
  return (
    <span ref={whole} onPointerEnter={mouse(true)} onPointerLeave={mouse(false)}>
      <button ref={word} type="button" className="moves-term" aria-describedby={open ? tipId : undefined} onFocus={() => setOpen(true)} onBlur={() => setOpen(false)} onClick={() => setOpen(true)}>
        {children}
      </button>
      {open ? (
        <span ref={tip} id={tipId} role="tooltip" className="moves-tip">
          <span>
            <b>{name}</b> {text}
          </span>
        </span>
      ) : null}
    </span>
  );
}
