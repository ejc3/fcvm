"use client";

// The wall page: the render is the page. The image fills the screen (contain-fit,
// centred); a row of controls sits over its top and a strip over its bottom, both on
// scrims, and both rows fade when the pointer rests. Everything else is in the
// drawer. The page measures the screen, forwards input as actions, and draws the
// view model core/ computes. It computes nothing itself.

import { Landing, PageCaption } from "./Landing.tsx";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { preload } from "react-dom";
import {
  CLICK_SLOP_PX,
  orderForDecoder,
  parseReelMeta,
  reelStill,
  type ReelMeta,
  HIDDEN_PAUSE_MS,
  streamsSuspended,
  LONG_PRESS_MS,
  neighbour,
  posterUrl,
  tileAt,
  ZOOM_MS,
  ZOOM_SHEET_W,
  zoomInsetsFor,
  readingOrder,
  screenToImage,
  pointerTile,
  lightPosition,
  sceneT,
  serverNow,
  broadcastLatencyMs,
  broadcastShown,
  currentFrame,
  inputScene,
  watchesBroadcast,
  HUD_BAND,
  SIDE_TAG_H,
  LIGHT_COLORS,
  wallView,
  type Box,
  type ClientState,
  type Direction,
  type WallView,
  type ZoomStep,
} from "../../core/index.ts";
import { ModeSwitch } from "./ModeSwitch.tsx";
import { MachineLine } from "./Machine.tsx";
import { canDecodeH264, newClaimToken, WallClient } from "./wall-client.ts";
import { boxOf, budgetParam, sameBox, saveData, useMedia } from "./hooks.ts";
import { FocusPanel } from "./FocusPanel.tsx";
import { OwnGpu } from "./OwnGpu.tsx";
import { Banners, HalfClockView, Overlays, WakeCard } from "./Overlays.tsx";
import { PlayDrawer, VerifyBox, type DrawerPanel } from "./PlayDrawer.tsx";
import { Reel } from "./Reel.tsx";
import { Broadcast, type BroadcastZoom } from "./Broadcast.tsx";
import type { DrawSettings } from "./worker-msgs.ts";

const localNow = () => performance.timeOrigin + performance.now();
const MODE_KEY = "fleet-wall.mode";
const HINT_KEY = "fleet-wall.hint-seen";
/** The rows over the image fade after this long with no pointer, key or touch. */
const IDLE_MS = 3000;
/** How long the one-time hint stays. */
const HINT_MS = 4000;
/** Pointer moves are passed on at most this often (they only refresh the seams' hold). */
const MOVE_EVERY_MS = 250;

/** The hidden-tab limit; tests shorten it with ?debug=1&hidden_ms=<ms>. */
function hiddenLimitMs(): number {
  if (typeof window === "undefined") return HIDDEN_PAUSE_MS;
  const q = new URLSearchParams(window.location.search);
  const v = Number(q.get("hidden_ms"));
  return q.get("debug") === "1" && Number.isFinite(v) && v > 0 ? v : HIDDEN_PAUSE_MS;
}

/** How long the browser gets to say which video files it decodes well; the still shows meanwhile. */
const DECODER_CHECK_MS = 500;

/** The browser's downlink estimate in Mbit/s, where it gives one (Chrome). */
function downlink(): number | null {
  if (typeof navigator === "undefined") return null;
  const c = (navigator as unknown as { connection?: { downlink?: unknown } }).connection;
  return typeof c?.downlink === "number" && c.downlink > 0 ? c.downlink : null;
}

declare global {
  interface Window {
    __fleet?: {
      client: WallClient;
      view: () => WallView;
    };
  }
}

type Areas = { mosaic: Box | null; own: Box | null };

/**
 * The zoom between the wall and an opened tile, stepped once per display frame for ZOOM_MS.
 * A change of target while one runs back the way it came reverses from where it is; any other
 * change starts from the last target. Null once it has zoomed back out to the wall.
 */
function useZoomStep(target: string | null, reducedMotion: boolean): ZoomStep | null {
  const [anim, setAnim] = useState<{ from: string | null; to: string | null; start: number }>({ from: null, to: null, start: 0 });
  const [progress, setProgress] = useState(1);
  if (target !== anim.to) {
    // Derived during render, so no frame shows the new target at the old step.
    const at = performance.now();
    const back = target === anim.from && progress < 1;
    setAnim({ from: anim.to, to: target, start: back ? at - (1 - progress) * ZOOM_MS : at });
    setProgress(reducedMotion ? 1 : back ? 1 - progress : 0);
  }
  useEffect(() => {
    if (reducedMotion) {
      setProgress(1);
      return;
    }
    let id = 0;
    const tick = () => {
      const p = Math.min(1, (performance.now() - anim.start) / ZOOM_MS);
      setProgress(p);
      if (p < 1) id = requestAnimationFrame(tick);
    };
    id = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(id);
  }, [anim, reducedMotion]);
  return useMemo(() => {
    if (anim.from === null && anim.to === null) return null;
    if (anim.to === null && progress >= 1) return null;
    return { from: anim.from, to: anim.to, progress };
  }, [anim, progress]);
}

function PauseIcon({ paused }: { paused: boolean }) {
  return (
    <svg width="18" height="18" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      {paused ? <path d="M7 4.5v15l13-7.5z" /> : <path d="M6 4h4v16H6zM14 4h4v16h-4z" />}
    </svg>
  );
}

/** A camera, for "Direct the scene" where the row has no room for the words. */
function DirectIcon() {
  return (
    <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinejoin="round" aria-hidden="true">
      <path d="M3 7h12v10H3zM15 11l6-3.5v9L15 13" />
    </svg>
  );
}

function MenuIcon() {
  return (
    <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden="true">
      <path d="M4 7h16M4 12h16M4 17h16" />
    </svg>
  );
}

const GITHUB_LABEL = "fcvm on GitHub";

function GithubIcon() {
  return (
    <svg width="20" height="20" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true">
      <path d="M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82a7.6 7.6 0 0 1 2-.27c.68 0 1.36.09 2 .27 1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.01 8.01 0 0 0 16 8c0-4.42-3.58-8-8-8z" />
    </svg>
  );
}

/** The repository link; the address is the one the isolation panel links to. */
function GithubLink({ href, label }: { href: string; label: string }) {
  return (
    <a className="icon-btn" href={href} target="_blank" rel="noopener noreferrer" aria-label={label} title={label} data-testid="github-link">
      <GithubIcon />
    </a>
  );
}

function RestartIcon() {
  return (
    <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M3 12a9 9 0 0 1 15.3-6.4L21 8" />
      <path d="M21 3v5h-5" />
      <path d="M21 12a9 9 0 0 1-15.3 6.4L3 16" />
      <path d="M3 21v-5h5" />
    </svg>
  );
}

export function Wall({ coordUrl, directUrl, mediaUrl, showStarts = true }: { coordUrl: string; directUrl: string | null; mediaUrl: string; showStarts?: boolean }) {
  // The poster stays on coordUrl: a fetch from the frame worker to the coordinator's own host
  // carries no Access cookie.
  const client = useMemo(() => new WallClient(coordUrl, undefined, directUrl), [coordUrl, directUrl]);
  const poster = useMemo(() => posterUrl(coordUrl), [coordUrl]);
  const state = useSyncExternalStore(client.subscribe, client.getState, client.getState);
  const [now, setNow] = useState(0);
  const [canDecode, setCanDecode] = useState(true);
  const [painted, setPainted] = useState(false);
  // Broadcast mode: the opened VM's own stream drawn, and the box drawn in (worker-msgs.ts "zoom-drawn").
  const [zoomDrawn, setZoomDrawn] = useState<{ key: string; box: Box } | null>(null);
  // The video's metadata: undefined until read, null when it is missing.
  const [reelMeta, setReelMeta] = useState<ReelMeta | null | undefined>(undefined);
  const [dpr, setDpr] = useState(1);
  const [viewport, setViewport] = useState({ w: 0, h: 0 });
  const [areas, setAreas] = useState<Areas>({ mosaic: null, own: null });
  const [avoid, setAvoid] = useState<Box[]>([]);
  const [hud, setHud] = useState<Box[]>([]);
  const [labelSize, setLabelSize] = useState<{ w: number; h: number } | undefined>(undefined);
  /** Which panel the drawer shows: the controls, About, or how a square is isolated. */
  const [drawerPanel, setDrawerPanel] = useState<DrawerPanel>("play");
  /** The word being typed; it outlives panel switches. */
  const [wordDraft, setWordDraft] = useState("");
  /** The button that opened the drawer; closing it returns focus there. */
  const drawerOpener = useRef<HTMLElement | null>(null);
  const phone = useMedia("(max-width: 700px)");
  const reducedMotion = useMedia("(prefers-reduced-motion: reduce)");
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const stageRef = useRef<HTMLDivElement | null>(null);
  const ownShotRef = useRef<HTMLDivElement | null>(null);
  const viewRef = useRef<WallView | null>(null);
  const gridRefs = useRef(new Map<string, HTMLButtonElement>());
  const returnFocus = useRef<HTMLElement | null>(null);
  const playButtonRef = useRef<HTMLButtonElement | null>(null);
  const lastMoveSent = useRef(0);
  const [idle, setIdle] = useState(false);
  const [hint, setHint] = useState<"unseen" | "showing" | "seen">("seen");

  // The rows over the image fade when nothing moves for IDLE_MS, and come back on any pointer
  // move, key or touch. They stay while the keyboard is on one of their controls or one has its
  // panel open. A mouse click leaves focus on its button too, without :focus-visible, and does
  // not hold them.
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let resting = false;
    // A touch that lands while the rows are hidden brings them back; it does not also press the
    // control under it, which the viewer could not see. A mouse shows them by moving first.
    let wakingTouch = false;
    const rest = () => {
      if (document.querySelector('[data-hud] :focus-visible, [data-hud] [aria-expanded="true"]')) {
        timer = setTimeout(rest, IDLE_MS);
        return;
      }
      resting = true;
      setIdle(true);
    };
    const wake = (e?: Event) => {
      if (e?.type === "pointerdown" || e?.type === "keydown") wakingTouch = resting && (e as PointerEvent).pointerType === "touch";
      resting = false;
      setIdle(false);
      clearTimeout(timer);
      timer = setTimeout(rest, IDLE_MS);
    };
    const click = (e: Event) => {
      if (wakingTouch && (e.target as Element).closest("[data-hud]")) {
        e.preventDefault();
        e.stopPropagation();
      }
      wakingTouch = false;
    };
    wake();
    window.addEventListener("click", click, true);
    const events = ["pointermove", "pointerdown", "keydown", "wheel", "touchstart", "focusin"] as const;
    for (const e of events) window.addEventListener(e, wake, { passive: true });
    return () => {
      clearTimeout(timer);
      window.removeEventListener("click", click, true);
      for (const e of events) window.removeEventListener(e, wake);
    };
  }, []);

  // "Click a square" is said once per browser, the first time the pointer is over the image.
  useEffect(() => {
    try {
      if (window.localStorage.getItem(HINT_KEY) === null) setHint("unseen");
    } catch {
      setHint("unseen");
    }
  }, []);

  // Clock, capability, connection.
  useEffect(() => {
    setNow(localNow());
    const id = setInterval(() => setNow(localNow()), 100);
    client.start();
    void canDecodeH264().then(setCanDecode);
    const off = client.onPainted(() => setPainted(true));
    const offZoom = client.onZoomDrawn(() => setZoomDrawn(client.zoomDrawn));
    return () => {
      clearInterval(id);
      off();
      offZoom();
      client.stop();
    };
  }, [client]);

  // The video's metadata, read once: its files, date and numbers are data, not text in the page.
  // Asked for from the server-rendered head, so it is there when the fleet's state arrives.
  preload(`${mediaUrl.replace(/\/$/, "")}/wall-reel.json`, { as: "fetch", crossOrigin: "anonymous" });
  useEffect(() => {
    let gone = false;
    fetch(`${mediaUrl.replace(/\/$/, "")}/wall-reel.json`)
      .then((r) => (r.ok ? r.json() : null))
      .then((j: unknown) => {
        if (gone) return;
        const meta = parseReelMeta(j);
        // Fetched ahead: the still is drawn as soon as the fleet is seen to sleep.
        if (meta) new Image().src = reelStill(mediaUrl, meta);
        if (meta === null) return setReelMeta(null);
        const can = navigator.mediaCapabilities;
        return orderForDecoder(meta, can && ((video) => can.decodingInfo({ type: "file", video })), new Promise((r) => setTimeout(r, DECODER_CHECK_MS))).then((m) => {
          if (!gone) setReelMeta(m);
        });
      })
      .catch(() => {
        // No metadata: no video, the coordinator's poster stays.
        if (!gone) setReelMeta(null);
      });
    return () => {
      gone = true;
    };
  }, [mediaUrl]);

  // Tell the coordinator whether this tab is visible: hidden tabs do not count as viewers.
  useEffect(() => {
    const send = () => client.setVisible(document.visibilityState === "visible");
    send();
    document.addEventListener("visibilitychange", send);
    return () => document.removeEventListener("visibilitychange", send);
  }, [client]);

  // A tab hidden for HIDDEN_PAUSE_MS closes its frame streams; the coordinator
  // socket stays. The decision reads the visibilitychange time, so a background
  // timer the browser throttles still decides right when it fires.
  useEffect(() => {
    const limit = hiddenLimitMs();
    let timer: ReturnType<typeof setInterval> | null = null;
    const check = () => {
      const ui = client.getState().ui;
      const sus = streamsSuspended(ui.hiddenSince, localNow(), limit);
      if (sus !== ui.suspended) client.ui({ suspended: sus });
    };
    const onVisibility = () => {
      if (document.visibilityState === "hidden") {
        if (client.getState().ui.hiddenSince === null) client.ui({ hiddenSince: localNow() });
        timer ??= setInterval(check, Math.min(10_000, Math.max(250, limit / 4)));
      } else {
        if (timer) clearInterval(timer);
        timer = null;
        client.ui({ hiddenSince: null, suspended: false });
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    if (document.visibilityState === "hidden") onVisibility();
    return () => {
      document.removeEventListener("visibilitychange", onVisibility);
      if (timer) clearInterval(timer);
    };
  }, [client]);

  const ownOpen = state.own.requestId !== null || state.own.claim !== null;

  // Screen size and the measured areas.
  useEffect(() => {
    const measure = () => {
      setDpr(window.devicePixelRatio || 1);
      setViewport((v) => (v.w === window.innerWidth && v.h === window.innerHeight ? v : { w: window.innerWidth, h: window.innerHeight }));
      setAreas((a) => {
        const next = { mosaic: boxOf(stageRef.current), own: boxOf(ownShotRef.current) };
        return sameBox(a.mosaic, next.mosaic) && sameBox(a.own, next.own) ? a : next;
      });
    };
    measure();
    const ro = new ResizeObserver(measure);
    for (const el of [stageRef.current, ownShotRef.current]) if (el) ro.observe(el);
    window.addEventListener("resize", measure);
    const mq = window.matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`);
    mq.addEventListener("change", measure);
    return () => {
      ro.disconnect();
      window.removeEventListener("resize", measure);
      mq.removeEventListener("change", measure);
    };
  }, [phone, state.ui.focusId, ownOpen, state.ui.drawer, state.accepted === null]);

  const zoom = useZoomStep(state.ui.focusId, reducedMotion);
  const zoomArea = useMemo(() => (viewport.w > 0 ? { x: 0, y: 0, w: viewport.w, h: viewport.h } : null), [viewport.w, viewport.h]);
  const zoomInsets = useMemo(() => zoomInsetsFor(phone, phone ? 0 : ZOOM_SHEET_W + 16), [phone]);
  // The sheet with an opened tile's details starts open, beside it on a wide screen and under it on a
  // phone, until the viewer folds it.
  const [sheetChoice, setSheetChoice] = useState<boolean | null>(null);
  const sheetOpen = sheetChoice ?? true;
  // Broadcast mode: the overlay is drawn for the frame on screen, seconds behind the coordinator.
  const inBroadcast = watchesBroadcast(state);
  if (!inBroadcast) {
    client.shown = null;
    client.pinned = null;
  }
  // Only a frame of the fleet's current waking: one from before it slept drives nothing.
  const shownFrame = inBroadcast ? currentFrame(state, client.shown) : null;
  const shown = inBroadcast ? broadcastShown(state, shownFrame, now || 0, client.pinned) : { state, now: now || 0, entry: null };
  if (inBroadcast) client.pinned = shown.entry;
  const latencyMs = shownFrame ? broadcastLatencyMs(shownFrame, state.clock, now || 0) : null;
  const view = useMemo(
    () =>
      wallView({
        state: shown.state,
        now: shown.now,
        broadcastLatencyMs: latencyMs,
        dpr,
        mosaicArea: areas.mosaic,
        zoom,
        zoomArea,
        zoomInsets,
        ownArea: ownOpen ? areas.own : null,
        canDecode,
        phone,
        reducedMotion,
        downlinkMbps: downlink(),
        lateShare: client.lateShare,
        avoid,
        hud,
        labelSize,
        // ?budget= fixes it; a browser asking to save data keeps the page's fixed budget
        budgetBps: budgetParam() ?? (saveData() ? undefined : client.linkBudgetBps),
        poster,
        media: { base: mediaUrl, meta: reelMeta },
        saveData: saveData(),
      }),
    [shown.state, shown.now, latencyMs, dpr, areas, zoom, zoomArea, zoomInsets, canDecode, phone, reducedMotion, client, avoid, hud, labelSize, poster, ownOpen, mediaUrl, reelMeta],
  );
  viewRef.current = view;

  // The still under everything: the coordinator's poster, or the video's first frame while the fleet
  // sleeps. Where one does not load (a coordinator just restarted answers 404) the other stands in,
  // here and under the canvas's regions. One that does not load either is not shown, rather than
  // the browser's broken-image icon.
  const still = view.plan.poster;
  const [failedStills, setFailedStills] = useState<readonly string[]>([]);
  // A failure holds only while that still is the one wanted: back from the video's frame, the
  // coordinator's poster is asked for again.
  const [wantedStill, setWantedStill] = useState(still);
  if (wantedStill !== still) {
    setWantedStill(still);
    setFailedStills([]);
  }
  const shownStill = [still, poster, reelMeta ? reelStill(mediaUrl, reelMeta) : null].find((u) => u !== null && !failedStills.includes(u)) ?? null;
  // The server-rendered <img> can fail before React attaches onError, so also check it once
  // mounted: a finished load with no picture is a failure.
  const posterRef = useRef<HTMLImageElement>(null);
  useEffect(() => {
    const el = posterRef.current;
    if (el && shownStill && el.complete && el.naturalWidth === 0) setFailedStills((f) => [...f, shownStill]);
  }, [shownStill]);

  // The video stays on screen from the moment the fleet sleeps until the live image has replaced it.
  const sleeping = view.sleep !== null;
  useEffect(() => {
    if (sleeping && !client.getState().ui.reelOn) client.ui({ reelOn: true });
  }, [client, sleeping]);
  const reelDone = useCallback(() => client.ui({ reelOn: false }), [client]);
  // The Wake button: an arrival, which wakes a fleet that slept with nobody new arriving.
  const wake = useCallback(() => void client.act("wake"), [client]);

  // After each draw of the page, measure what the next view model places around.
  useLayoutEffect(() => {
    const boxes = [...document.querySelectorAll("[data-avoid], [data-hud-box]")].map((el) => boxOf(el)).filter((b): b is Box => b !== null);
    if (JSON.stringify(boxes) !== JSON.stringify(avoid)) setAvoid(boxes);
    const controls = [...document.querySelectorAll("[data-hud-box]")].map((el) => boxOf(el)).filter((b): b is Box => b !== null);
    if (JSON.stringify(controls) !== JSON.stringify(hud)) setHud(controls);
    const label = boxOf(document.querySelector(".hover-label"));
    if (label && (!labelSize || Math.abs(label.w - labelSize.w) > 1 || Math.abs(label.h - labelSize.h) > 1)) setLabelSize({ w: label.w, h: label.h });
  });

  // The viewer's choice of how streams arrive is remembered on this browser.
  useEffect(() => {
    try {
      const saved = window.localStorage.getItem(MODE_KEY);
      if (saved === "direct" || saved === "aggregated" || saved === "broadcast") client.ui({ mode: saved });
      // ?broadcast=1 asks for the broadcast whatever was saved (it plays once the coordinator offers one).
      if (new URLSearchParams(window.location.search).get("broadcast") === "1") client.ui({ mode: "broadcast" });
    } catch {
      // No storage here: the default stands.
    }
  }, [client]);
  const chooseMode = useRef(false);
  useEffect(() => {
    if (!chooseMode.current) {
      chooseMode.current = true;
      return;
    }
    try {
      window.localStorage.setItem(MODE_KEY, state.ui.mode);
    } catch {
      // Not remembered; nothing else depends on it.
    }
  }, [state.ui.mode]);

  // The frame worker gets the canvas once, then plans.
  useEffect(() => {
    const c = canvasRef.current;
    if (!c || !canDecode || viewport.w === 0) return;
    client.attachCanvas(c, viewport.w, viewport.h, dpr);
  }, [client, canDecode, viewport.w, viewport.h, dpr]);
  useEffect(() => {
    client.resize(viewport.w, viewport.h, dpr);
  }, [client, viewport.w, viewport.h, dpr]);
  const covered = view.focus !== null || view.own !== null || view.zoom !== null;

  // It counts as said only once it can be drawn: a restart's clock has the middle of the page.
  const overImage = state.ui.pointerOverImage;
  const hintHidden = covered || phone || Boolean(view.race?.clocks.length);
  useEffect(() => {
    if (hint !== "unseen" || !overImage || hintHidden) return;
    setHint("showing");
    try {
      window.localStorage.setItem(HINT_KEY, "1");
    } catch {
      // Not remembered: it shows once more on the next visit.
    }
  }, [hint, overImage, hintHidden]);
  useEffect(() => {
    if (hint !== "showing") return;
    const id = setTimeout(() => setHint("seen"), HINT_MS);
    return () => clearTimeout(id);
  }, [hint]);
  const ownShown = view.own !== null;
  useEffect(() => {
    const settings: DrawSettings = { background: ownShown ? "#0B0D10" : "#000000", dimAlpha: 0.5, fadeInMs: 280 };
    // The still that loaded, where the plan's did not.
    const stands = shownStill !== null && shownStill !== still;
    client.plan(stands ? { ...view.plan, poster: shownStill, posterFixed: shownStill !== poster } : view.plan, settings);
  }, [client, view.plan, ownShown, still, shownStill, poster]);

  // Test hooks, only with ?debug=1.
  useEffect(() => {
    if (new URLSearchParams(window.location.search).get("debug") === "1") {
      window.__fleet = { client, view: () => viewRef.current! };
    }
  }, [client]);

  // ---- pointer input on the image ----------------------------------------------

  const press = useRef<{ id: number; x: number; y: number; moved: boolean; longPress: ReturnType<typeof setTimeout> | null; tile: string | null; long: boolean } | null>(null);

  const imagePoint = (x: number, y: number) => {
    const L = viewRef.current?.layout;
    return L ? screenToImage(L.image, x, y) : null;
  };
  // In broadcast mode, the tiles of the frame on screen (the layout is the frame's, as the overlay's is).
  const tilesOnScreen = (s: ClientState) => (watchesBroadcast(s) && client.pinned ? client.pinned.state.tiles : null);
  const tileUnder = (x: number, y: number) => {
    const p = imagePoint(x, y);
    if (!p) return null;
    const s = client.getState();
    const shown = tilesOnScreen(s);
    return shown ? tileAt(shown, p.u, p.v) : pointerTile(s, canDecode, p.u, p.v);
  };

  const onPointerDown = (e: React.PointerEvent) => {
    if (covered || e.button !== 0) return;
    const tile = tileUnder(e.clientX, e.clientY);
    press.current = {
      id: e.pointerId,
      x: e.clientX,
      y: e.clientY,
      moved: false,
      tile: tile?.id ?? null,
      long: false,
      longPress:
        e.pointerType === "touch" && tile
          ? setTimeout(() => {
              client.ui({ hoverId: tile.id, pointerOverImage: true, longPress: true });
              if (press.current) {
                press.current.longPress = null;
                press.current.long = true;
              }
            }, LONG_PRESS_MS)
          : null,
    };
  };

  const onPointerMove = (e: React.PointerEvent) => {
    const d = press.current;
    if (d && d.id === e.pointerId) {
      if (!d.moved && Math.hypot(e.clientX - d.x, e.clientY - d.y) > CLICK_SLOP_PX && !d.long) {
        d.moved = true;
        if (d.longPress) clearTimeout(d.longPress);
        d.longPress = null;
      }
      if (e.pointerType === "touch") return;
    }
    if (e.pointerType === "touch") return;
    const tile = tileUnder(e.clientX, e.clientY);
    const over = imagePoint(e.clientX, e.clientY) !== null;
    const s = client.getState().ui;
    const at = localNow();
    const refresh = over && at - lastMoveSent.current >= MOVE_EVERY_MS;
    if (s.hoverId !== (tile?.id ?? null) || s.pointerOverImage !== over || refresh) {
      if (over) lastMoveSent.current = at;
      client.ui({ hoverId: tile?.id ?? null, pointerOverImage: over, ...(over ? { pointerMovedAt: at } : {}) });
    }
  };

  const endPointer = (e: React.PointerEvent, cancelled: boolean) => {
    const d = press.current;
    if (!d || d.id !== e.pointerId) return;
    if (d.longPress) clearTimeout(d.longPress);
    press.current = null;
    if (d.long) {
      client.ui({ hoverId: null, pointerOverImage: false, longPress: false });
      return;
    }
    if (d.moved || cancelled) return;
    const s = client.getState();
    if (s.ui.lightMode) {
      const p = imagePoint(e.clientX, e.clientY);
      // In broadcast mode, the frame on screen's camera and image, not the live ones.
      const st = inputScene(s, client.pinned);
      if (p && st) {
        // The world point under the click, on the camera as it was drawn.
        const t =
          watchesBroadcast(s) && client.shown
            ? client.shown.t
            : s.frames?.T ?? sceneT(st.scene.epoch_unix_ms, serverNow(s.clock, localNow()));
        const pos = lightPosition(st.scene.camera, t, p.u, p.v, st.image_aspect);
        const color = LIGHT_COLORS[st.scene.lights.length % LIGHT_COLORS.length]!;
        if (pos) client.act("light", { pos, color });
      }
      client.ui({ lightMode: false });
      return;
    }
    const tile = tileUnder(e.clientX, e.clientY);
    if (tile) openTile(tile.id, null);
  };

  const onPointerLeave = (e: React.PointerEvent) => {
    if (e.pointerType === "touch" || press.current) return;
    client.ui({ hoverId: null, pointerOverImage: false });
  };

  // ---- open and close ----------------------------------------------------------------

  const openTile = (id: string, from: HTMLElement | null) => {
    returnFocus.current = from ?? (document.activeElement as HTMLElement | null);
    client.ui({ focusId: id, hoverId: null, pointerOverImage: false, drawer: false });
  };
  const restoreFocus = () => {
    const el = returnFocus.current;
    returnFocus.current = null;
    requestAnimationFrame(() => el?.focus());
  };
  // Focus goes back to where the tile was opened from once the zoom has run back out: the wall is hidden until then.
  const [restoreAfterZoom, setRestoreAfterZoom] = useState(false);
  const closeTile = useCallback(() => {
    client.ui({ focusId: null });
    setRestoreAfterZoom(true);
  }, [client]);
  const zoomGone = view.zoom === null;
  useEffect(() => {
    if (!restoreAfterZoom || !zoomGone) return;
    setRestoreAfterZoom(false);
    restoreFocus();
  }, [restoreAfterZoom, zoomGone]);
  // Opened, a click on a dimmed tile around it, or an arrow key, opens that tile instead; a click on the
  // opened VM itself, or where no tile is, zooms back out.
  const pickZoomed = useCallback(
    (x: number, y: number) => {
      const v = viewRef.current;
      const st = client.getState();
      const L = v?.zoom?.layout;
      if (!L || !st.accepted) return;
      const p = screenToImage(L.image, x, y);
      const t = p ? tileAt(tilesOnScreen(st) ?? st.accepted.tiles, p.u, p.v) : null;
      if (t && t.id !== st.ui.focusId) client.ui({ focusId: t.id });
      else closeTile();
    },
    [client, closeTile],
  );
  const moveZoomed = useCallback(
    (dir: Direction) => {
      const st = client.getState();
      const tiles = tilesOnScreen(st) ?? st.accepted?.tiles ?? [];
      const from = tiles.find((t) => t.id === st.ui.focusId);
      const to = from ? neighbour(tiles, from, dir) : null;
      if (to) client.ui({ focusId: to.id });
    },
    [client],
  );
  const closeDrawer = useCallback(() => {
    client.ui({ drawer: false });
    const opener = drawerOpener.current;
    requestAnimationFrame(() => (opener?.isConnected ? opener : playButtonRef.current)?.focus());
  }, [client]);
  const getOwnGpu = (from: HTMLElement) => {
    returnFocus.current = from;
    client.ui({ drawer: false, focusId: null });
    client.act("claim_gpu", { token: newClaimToken() });
  };
  const closeOwn = useCallback(() => {
    const c = client.getState().own.claim;
    if (c && c.phase !== "ended") client.send("release_gpu", { claim: c.id });
    // Back on the wall, the viewer watches the tile whose GPU they borrowed come back.
    client.ui({ returning: c?.tile ?? null });
    client.dispatch({ type: "own-closed" });
    restoreFocus();
  }, [client]);
  // When the minute is up, the private view says so briefly, then returns to the wall on its own.
  const ownEnded = state.own.claim?.phase === "ended";
  useEffect(() => {
    if (!ownEnded) return;
    const id = setTimeout(closeOwn, 1800);
    return () => clearTimeout(id);
  }, [ownEnded, closeOwn]);
  const returningShown = view.returning;
  useEffect(() => {
    if (state.ui.returning !== null && state.accepted !== null && !returningShown) client.ui({ returning: null });
  }, [client, state.ui.returning, state.accepted, returningShown]);

  // ---- keyboard grid -------------------------------------------------------------------

  // The tiles drawn: in broadcast mode, the frame on screen's (as the pointer and the zoom use).
  const gridTiles = shown.state.accepted?.tiles;
  const order = useMemo(() => readingOrder(gridTiles ?? []), [gridTiles]);
  // The focused tile, while the grid has it (a tile that left the picture took its button).
  const keyTarget = (state.ui.keyId !== null && order.some((t) => t.id === state.ui.keyId) ? state.ui.keyId : order[0]?.id) ?? null;
  const onGridKey = (e: React.KeyboardEvent, id: string) => {
    const dirs: Record<string, Direction> = { ArrowLeft: "left", ArrowRight: "right", ArrowUp: "up", ArrowDown: "down" };
    const dir = dirs[e.key];
    if (!dir) return;
    e.preventDefault();
    const tiles = gridTiles ?? [];
    const from = tiles.find((t) => t.id === id);
    const to = from ? neighbour(tiles, from, dir) : null;
    if (to) gridRefs.current.get(to.id)?.focus();
  };

  // Broadcast mode, a VM opened: the broadcast zooms at once (the image box the zoom scales up), and
  // the canvas shows over its box only once that VM's own stream has drawn a frame there.
  let broadcastZoom: BroadcastZoom | null = null;
  const pz = view.plan.zoom;
  if (view.broadcast && pz && view.plan.image && zoomArea && areas.mosaic) {
    const za = zoomArea;
    const rel = (b: Box) => ({ left: b.x - za.x, top: b.y - za.y, width: b.w, height: b.h });
    broadcastZoom = {
      frame: { left: za.x - areas.mosaic.x, top: za.y - areas.mosaic.y, width: za.w, height: za.h },
      video: rel(view.plan.image),
      hole: pz.box ? rel(pz.box) : null,
      near: pz.near,
      far: pz.far,
    };
  }
  const zs = pz?.source ?? null;
  const canvasOverBroadcast = view.broadcast !== null && zs !== null && zs.box !== null && zoomDrawn !== null && zoomDrawn.key === `${zs.id} ${zs.baseUrl ?? ""}`;
  let canvasStyle: React.CSSProperties | undefined;
  if (view.broadcast !== null) {
    if (canvasOverBroadcast && zoomDrawn) {
      // Clipped to where the canvas drew the frame, which can trail the plan by a step.
      const b = zoomDrawn.box;
      const clip = [b.y, viewport.w - b.x - b.w, viewport.h - b.y - b.h, b.x].map((v) => `${Math.max(0, v)}px`).join(" ");
      canvasStyle = { zIndex: 2, clipPath: `inset(${clip})` };
    } else canvasStyle = { visibility: "hidden" };
  }

  const score = view.score;
  const stage = (
    <div
      ref={stageRef}
      className={`stage${state.ui.lightMode ? " light-mode" : ""}`}
      data-testid="stage"
      data-version={view.version}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={(e) => endPointer(e, false)}
      onPointerCancel={(e) => endPointer(e, true)}
      onPointerLeave={onPointerLeave}
      onContextMenu={(e) => e.preventDefault()}
    >
      {shownStill ? (
        <img
          className={`poster${painted ? " gone" : ""}`}
          ref={posterRef}
          src={shownStill}
          onError={() => setFailedStills((f) => [...f, shownStill])}
          alt=""
          aria-hidden="true"
          data-testid="poster"
          style={
            view.plan.image && areas.mosaic
              ? { left: view.plan.image.x - areas.mosaic.x, top: view.plan.image.y - areas.mosaic.y, width: view.plan.image.w, height: view.plan.image.h, bottom: "auto", right: "auto", objectFit: "cover" }
              : undefined
          }
        />
      ) : null}
      {view.broadcast && view.plan.image && areas.mosaic ? (
        <Broadcast
          url={view.broadcast.url}
          paused={view.broadcast.paused}
          box={{ left: view.plan.image.x - areas.mosaic.x, top: view.plan.image.y - areas.mosaic.y, width: view.plan.image.w, height: view.plan.image.h }}
          zoom={broadcastZoom}
          onFrame={(f) => {
            client.shown = f;
          }}
          onStaleToken={() => client.requestPlayback()}
        />
      ) : null}
      {view.reel?.show && view.plan.image && areas.mosaic ? (
        <Reel
          reel={view.reel}
          onDone={reelDone}
          box={{ left: view.plan.image.x - areas.mosaic.x, top: view.plan.image.y - areas.mosaic.y, width: view.plan.image.w, height: view.plan.image.h }}
          // Under the FCVM and EC2 tags at the top of the picture, where there are any.
          badgeTop={Math.max(10, HUD_BAND - (view.plan.image.y - areas.mosaic.y), ...view.labels.sides.map((l) => l.y - view.plan.image!.y + SIDE_TAG_H))}
        />
      ) : null}
    </div>
  );

  const keyGrid = view.layout ? (
    <div className="key-grid" role="group" aria-label={view.gridLabel} style={covered ? { visibility: "hidden" } : undefined}>
      {order.map((t) => {
        const tv = view.tiles.find((x) => x.id === t.id);
        if (!tv?.box) return null;
        return (
          <button
            key={t.id}
            ref={(el) => {
              if (el) gridRefs.current.set(t.id, el);
              else gridRefs.current.delete(t.id);
            }}
            type="button"
            tabIndex={t.id === keyTarget ? 0 : -1}
            aria-label={tv.ariaLabel}
            style={{ left: tv.box.x, top: tv.box.y, width: tv.box.w, height: tv.box.h }}
            onFocus={() => client.ui({ keyId: t.id })}
            onBlur={() => client.ui({ keyId: null })}
            onKeyDown={(e) => onGridKey(e, t.id)}
            onClick={(e) => openTile(t.id, e.currentTarget)}
          />
        );
      })}
    </div>
  ) : null;

  const restart = score && !score.button.hidden ? (
    <div className="restart">
      <button
        type="button"
        className="btn primary big"
        disabled={score.button.disabled}
        onClick={() => client.act("restart_now")}
        data-testid="restart-all"
        aria-describedby="restart-note"
      >
        <RestartIcon />
        {score.button.label}
      </button>
      {score.button.note ? (
        <span className="note" id="restart-note" data-testid="restart-note">
          {score.button.note}
        </span>
      ) : null}
    </div>
  ) : null;

  // A header button opens its own panel; pressing the one whose panel is open closes it, and
  // pressing another swaps the panel in place.
  const drawerOn = state.ui.drawer;
  const openDrawer = (panel: DrawerPanel, from: HTMLElement) => {
    if (drawerOn && drawerPanel === panel) {
      closeDrawer();
      return;
    }
    drawerOpener.current = from;
    setDrawerPanel(panel);
    client.ui({ drawer: true, lightMode: false });
  };
  const playOpen = drawerOn && drawerPanel === "play";
  // However the drawer closed, the next plain open is the controls.
  useEffect(() => {
    if (!drawerOn) setDrawerPanel("play");
  }, [drawerOn]);

  const needsVerifyPrompt = view.play?.verify.prompt && !state.ui.drawer;

  const live = view.live ? (
    <span className="live" data-testid="live">
      Live
    </span>
  ) : null;

  const next = score?.countdown.show ? (
    <span className={`next${score.countdown.racing ? " racing" : ""}`} data-testid="countdown">
      <span className="label">{score.countdown.label}</span> <span className="value" data-testid="countdown-value">{score.countdown.value}</span>
    </span>
  ) : null;

  // While a race runs the strip says who started it (the clocks are on the image); after
  // its result card, one line says how the last race went.
  const racing = view.race !== null;
  const info = (
    <div className="info">
      {view.race?.label ? (
        <span className="next racing" data-testid="countdown">
          {view.race.label}
        </span>
      ) : null}
      {!racing && view.lastRace ? (
        <span className="last-race" data-testid="last-race">
          {view.lastRace}
        </span>
      ) : null}
      {!racing ? next : null}
      {view.outOfRotation ? (
        <span className="out-of-rotation" data-testid="out-of-rotation">
          {view.outOfRotation}
        </span>
      ) : null}
      {view.spec ? (
        <span className="spec" data-testid="spec">
          {view.spec}
        </span>
      ) : null}
      {view.broadcast ? (
        <span className="spec" data-testid="broadcast-latency">
          {view.broadcast.latency}
        </span>
      ) : null}
    </div>
  );

  return (
    <>
      <canvas
        ref={canvasRef}
        className={`frames${painted ? " painted" : ""}`}
        aria-hidden="true"
        style={canvasStyle}
        data-testid="frames"
        data-over-broadcast={view.broadcast === null ? undefined : canvasOverBroadcast ? "zoom" : "hidden"}
      />
      {phone ? (
        <div className="phone" data-version={view.version} style={covered ? { visibility: "hidden" } : undefined}>
          <header>
            <span className="site">{view.site}</span>
            <h1>{view.title}</h1>
            {live}
            <div className="actions">
              <GithubLink href={view.isolation.link.href} label={GITHUB_LABEL} />
              <button type="button" className="icon-btn" aria-label="About this page" title="About this page" aria-expanded={drawerOn && drawerPanel === "about"} data-testid="menu" data-explainer-return={view.play ? "" : undefined} onClick={(e) => openDrawer("about", e.currentTarget)}>
                <MenuIcon />
              </button>
            </div>
          </header>
          {/* Over the image, where every other page has it. Its row has no room for the About icon: the card opens from What is this? (Landing.tsx). */}
          <ModeSwitch current="wall" showStarts={showStarts} about={false} />
          {stage}
          {view.race && view.race.clocks.length > 0 ? (
            <div className="race-row">
              {view.race.clocks.map((c) => (
                <HalfClockView key={c.half} c={c} />
              ))}
            </div>
          ) : null}
          {view.sleep ? <WakeCard sleep={view.sleep} onWake={wake} /> : null}
          {/* An opened VM hides this column, and Overlays draws them over it. */}
          {covered ? null : <Banners view={view} />}
          {view.race?.end ? (
            <p className="end-line" data-testid="end-card">
              {view.race.end}
            </p>
          ) : null}
          {info}
          <MachineLine client={client} mode="wall" />
          <Landing landing={view.landing} colour="" sheet="top" />
          <p className="rotate-hint" data-testid="rotate-hint">
            {view.rotateHint}
          </p>
          {view.play ? (
            <button type="button" className="link play-link" data-testid="phone-play" aria-expanded={playOpen} onClick={(e) => openDrawer("play", e.currentTarget)}>
              {view.playButton.phoneLabel}
            </button>
          ) : null}
          <div className="dock">{restart}</div>
        </div>
      ) : (
        <main className={`wall${state.ui.returning ? " arrive" : ""}${idle ? " idle" : ""}`} data-version={view.version} style={covered ? { visibility: "hidden" } : undefined}>
          {stage}
          <header className="hud-top" data-hud="">
            {/* With a snapshot this row is full, and the explainer card opens from the About panel
                (PlayDrawer.tsx). Before one there is no panel and no Play button, so the row has it. */}
            <ModeSwitch current="wall" showStarts={showStarts} about={view.play === null} />
            <div className="actions" data-hud-box="">
              <span className="status">
                {live}
                {view.viewers ? <span className="viewers" data-testid="viewers">{view.viewers}</span> : null}
              </span>
              <button
                type="button"
                className="icon-btn"
                aria-pressed={view.pause.on}
                aria-label={view.pause.label}
                title={view.pause.label}
                onClick={() => client.ui({ paused: !view.pause.on })}
                data-testid="pause"
              >
                <PauseIcon paused={view.pause.on} />
              </button>
              <GithubLink href={view.isolation.link.href} label={GITHUB_LABEL} />
              <button type="button" className="icon-btn" aria-label="About this page" title="About this page" aria-expanded={drawerOn && drawerPanel === "about"} onClick={(e) => openDrawer("about", e.currentTarget)} data-testid="menu" data-explainer-return="">
                <MenuIcon />
              </button>
              {view.play ? (
                <button
                  ref={playButtonRef}
                  type="button"
                  className="btn quiet play"
                  aria-label={view.playButton.label}
                  title={view.playButton.label}
                  aria-expanded={playOpen}
                  onClick={(e) => openDrawer("play", e.currentTarget)}
                  data-testid="play"
                >
                  <DirectIcon />
                  <span className="word">{view.playButton.label}</span>
                </button>
              ) : null}
              {view.ownButton ? (
                <span className="noted">
                  {view.ownButton.disabled ? <span className="note" data-testid="own-note">{view.ownButton.note}</span> : null}
                  <button type="button" className="btn accent" disabled={view.ownButton.disabled} onClick={(e) => getOwnGpu(e.currentTarget)} data-testid="own-gpu" title={view.ownButton.note}>
                    {view.ownButton.label}
                  </button>
                </span>
              ) : null}
            </div>
          </header>
          <footer className="hud-bottom" data-hud="">
            {restart ? <div className="restart-box" data-hud-box="">{restart}</div> : null}
            <div className="words">
              <PageCaption title={view.title} landing={view.landing} />
              {/* One line with the facts: the race clocks sit just above this block. */}
              <div className="facts-row">
                {info}
                <MachineLine client={client} mode="wall" />
              </div>
            </div>
          </footer>
        </main>
      )}
      {view.toast && !covered ? (
        <div className="toast" key={view.toast.key} data-testid="toast" role="status">
          {view.toast.text}
        </div>
      ) : null}
      {hint === "showing" && !hintHidden ? (
        <div className="hint" data-testid="hint">
          {view.hint}
        </div>
      ) : null}
      <Overlays view={view} phone={phone} covered={covered} onWake={wake} />
      {keyGrid}
      {state.ui.drawer && view.play && !covered ? <PlayDrawer client={client} view={view} onClose={closeDrawer} panel={drawerPanel} word={wordDraft} setWord={setWordDraft} /> : null}
      {needsVerifyPrompt ? (
        <div className="verify-pop" role="dialog" aria-label={view.play!.verify.title}>
          <VerifyBox client={client} view={view} />
        </div>
      ) : null}
      {view.focus ? (
        <FocusPanel
          focus={view.focus}
          phone={phone}
          sheetOpen={sheetOpen}
          onSheet={setSheetChoice}
          onClose={closeTile}
          onRestart={() => client.act("relaunch", { tile: view.focus!.id })}
          onPick={pickZoomed}
          onMove={moveZoomed}
        />
      ) : null}
      {view.own ? <OwnGpu own={view.own} client={client} shotRef={ownShotRef} onClose={closeOwn} /> : null}
      {view.ownRefusal ? (
        <div className="refusal" role="alertdialog" aria-labelledby="refusal-text" data-testid="own-refused">
          <p id="refusal-text">{view.ownRefusal.text}</p>
          <button type="button" className="btn" autoFocus onClick={() => client.dispatch({ type: "own-closed" })}>
            {view.ownRefusal.dismiss}
          </button>
        </div>
      ) : null}
      <div className="sr-only" aria-live="polite" data-testid="announce">
        {score?.announce ?? ""}
      </div>
    </>
  );
}
