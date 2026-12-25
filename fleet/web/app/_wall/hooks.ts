"use client";

// Small browser helpers the wall and the phones page share.

import { useCallback, useEffect, useSyncExternalStore } from "react";
import { HIDDEN_CHECK_MS, HIDDEN_PAUSE_MS, streamsSuspended, type Box } from "../../core/index.ts";
import type { WallClient } from "./wall-client.ts";

/** An element's box on screen, or null when it has no size. */
export function boxOf(el: Element | null): Box | null {
  if (!el) return null;
  const r = el.getBoundingClientRect();
  if (r.width <= 0 || r.height <= 0) return null;
  return { x: r.left, y: r.top, w: r.width, h: r.height };
}

export function sameBox(a: Box | null, b: Box | null): boolean {
  if (a === null || b === null) return a === b;
  return a.x === b.x && a.y === b.y && a.w === b.w && a.h === b.h;
}

/** Whether a media query matches now, and again whenever it changes. */
export function useMedia(query: string): boolean {
  const subscribe = useCallback(
    (fn: () => void) => {
      const m = window.matchMedia(query);
      m.addEventListener("change", fn);
      return () => m.removeEventListener("change", fn);
    },
    [query],
  );
  return useSyncExternalStore(subscribe, () => window.matchMedia(query).matches, () => false);
}

/** A bandwidth budget from ?budget=<Mbit/s>, for trying the quality steps on a fast link. */
export function budgetParam(): number | undefined {
  if (typeof window === "undefined") return undefined;
  const v = Number(new URLSearchParams(window.location.search).get("budget"));
  return Number.isFinite(v) && v > 0 ? v * 1e6 : undefined;
}

/** The browser asks to save data (Chrome's Data Saver, a low-data mode). */
export function saveData(): boolean {
  if (typeof navigator === "undefined") return false;
  const c = (navigator as unknown as { connection?: { saveData?: unknown } }).connection;
  return c?.saveData === true;
}

/**
 * Tell the coordinator whether this tab is visible (a hidden one is no active viewer, and gives
 * its seat back), and close the tab's streams once it has been hidden for HIDDEN_PAUSE_MS.
 */
export function useTabVisibility(client: WallClient): void {
  useEffect(() => {
    const localNow = () => performance.timeOrigin + performance.now();
    let timer: ReturnType<typeof setInterval> | null = null;
    const check = () => {
      const ui = client.getState().ui;
      const sus = streamsSuspended(ui.hiddenSince, localNow(), HIDDEN_PAUSE_MS);
      if (sus !== ui.suspended) client.ui({ suspended: sus });
    };
    const send = () => {
      client.setVisible(document.visibilityState === "visible");
      if (document.visibilityState === "hidden") {
        if (client.getState().ui.hiddenSince === null) client.ui({ hiddenSince: localNow() });
        timer ??= setInterval(check, HIDDEN_CHECK_MS);
      } else {
        if (timer) clearInterval(timer);
        timer = null;
        client.ui({ hiddenSince: null, suspended: false });
      }
    };
    send();
    document.addEventListener("visibilitychange", send);
    return () => {
      document.removeEventListener("visibilitychange", send);
      if (timer) clearInterval(timer);
    };
  }, [client]);
}
