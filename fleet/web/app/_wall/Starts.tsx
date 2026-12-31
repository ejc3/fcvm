"use client";

// Starts mode (`?mode=starts`): 40x25 Solari split-flap board driven by verified
// microVM launches (`START -> READY -> PING -> PONG -> teardown`), 6x6 stateful SHA-256
// snapshot-restore lineages (`Remember`), and delta-driven split-flap animations (`Show`).

import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import {
  BOARD_COLS,
  BOARD_ROWS,
  BOARD_TILES,
  FLAP_PALETTE,
  fmtVmDuration,
  noVideo,
  REMEMBER_COLS,
  REMEMBER_COUNT,
  REMEMBER_ROWS,
  rememberTileIndex,
  serverNow,
  SHOW_SCENES,
  startsSleepView,
  startsWaitText,
  verifyView,
  type ClientState,
  type InspectedVmReceipt,
  type StartsHudSnapshot,
  type StartsSubMode,
} from "../../core/index.ts";
import { ModeSwitch } from "./ModeSwitch.tsx";
import { press } from "./press.ts";
import { boardKey } from "../../core/machine";
import { MachineLine, MachinePanel } from "./Machine.tsx";
import { StartsNotice } from "./StartsNotice.tsx";
import { WakeCard } from "./Overlays.tsx";
import { VerifyCard } from "./Turnstile.tsx";
import { WallClient } from "./wall-client.ts";
import { useMedia } from "./hooks.ts";
import { StartsClient, type StartsHostUrls } from "./starts-client.ts";
import { SplitFlapBoardRenderer } from "./starts-gl.ts";
import { StartsAudioEngine } from "./starts-audio.ts";
import "./starts.css";

declare global {
  interface Window {
    __starts?: {
      audio: () => unknown;
      client: StartsClient;
      hud: () => StartsHudSnapshot;
      backend: () => string;
    };
  }
}

const ERASER_COLOR = { r: 22, g: 25, b: 31, name: "Eraser", hex: "#16191f" } as const;

function fmtMs(v: number | null): string {
  return v === null ? "—" : `${v.toFixed(1)} ms`;
}

function fmtUs(v: number | null): string {
  if (v === null) return "—";
  return Math.abs(v) >= 1000 ? `${(v / 1000).toFixed(2)} ms` : `${Math.round(v)} µs`;
}

const REMEMBER_TILES: ReadonlySet<number> = new Set(
  Array.from({ length: REMEMBER_COUNT }, (_, i) => rememberTileIndex(i)),
);

function modeHeadline(mode: StartsSubMode, sceneLabel: string, remembered: number): string {
  if (mode === "ping") return "Every flip starts a Firecracker microVM.";
  if (mode === "remember") return `${remembered > 0 ? `${remembered} microVMs` : "MicroVMs"} remember state across restarts.`;
  return `Solari ${sceneLabel}: each changed flap runs a microVM.`;
}

function modeSummary(mode: StartsSubMode, everyFlap: boolean): string {
  if (mode === "ping") {
    return "Each flap starts a new microVM. The flap turns once its VM has answered a signed ping, and the VM is then shut down.";
  }
  if (mode === "remember") {
    return "Each card is a microVM that is stopped and started again from its own snapshot, over and over. Give one a color and it is still there after every restart, because it is in the VM's memory.";
  }
  if (everyFlap) {
    return "Every flap changes from one picture to the next, and every change is a microVM that started and answered, so the board runs at the machine's full start rate.";
  }
  return "Only the flaps that change start a microVM, one each. A flap turns once its VM has answered.";
}

function VolumeIcon({ on }: { on: boolean }) {
  return on ? (
    <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5" />
      <path d="M15.54 8.46a5 5 0 0 1 0 7.07" />
      <path d="M19.07 4.93a10 10 0 0 1 0 14.14" />
    </svg>
  ) : (
    <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5" />
      <line x1="23" y1="9" x2="17" y2="15" />
      <line x1="17" y1="9" x2="23" y2="15" />
    </svg>
  );
}

function PauseIcon({ paused }: { paused: boolean }) {
  return paused ? (
    <svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <polygon points="6 4 20 12 6 20 6 4" />
    </svg>
  ) : (
    <svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <rect x="6" y="4" width="4" height="16" rx="1" />
      <rect x="14" y="4" width="4" height="16" rx="1" />
    </svg>
  );
}

/** The receipt as the page copies it: the host's record, without the page's notes of where and when it came. */
function copyable(receipt: InspectedVmReceipt | null): Omit<InspectedVmReceipt, "auditOrigin" | "arrival"> | null {
  if (receipt === null) return null;
  const { auditOrigin: _origin, arrival: _arrival, ...rest } = receipt;
  return rest;
}

const noopSubscribe = () => () => {};
const nullFleetState = (): ClientState | null => null;

export function Starts({
  coordUrl,
  directUrl,
  startsUrl = null,
  startsDirectUrl = null,
  showStarts = true,
  openScene = null,
}: {
  coordUrl: string;
  directUrl: string | null;
  startsUrl?: string | null;
  startsDirectUrl?: string | null;
  showStarts?: boolean;
  /** The scene the page's link names (`&scene=`), by its id. */
  openScene?: number | null;
}) {
  // When an explicit `startsUrl` is not supplied (production / staging fleet), connect to the
  // coordinator's `/live` socket for Turnstile admission, fleet wake/sleep, and the host's
  // published dual-stack `/starts/v1` endpoints.
  const fleetClient = useMemo(
    () => (startsUrl === null && coordUrl !== "" ? new WallClient(coordUrl, () => [], directUrl, { starts: true, waits: true }) : null),
    [startsUrl, coordUrl, directUrl],
  );
  const fleetState = useSyncExternalStore(
    fleetClient ? fleetClient.subscribe : noopSubscribe,
    fleetClient ? fleetClient.getState : nullFleetState,
    fleetClient ? fleetClient.getState : nullFleetState,
  );
  const [fleetNow, setFleetNow] = useState(0);

  useEffect(() => {
    if (!fleetClient) return;
    fleetClient.setStartsShown(true);
    fleetClient.start();
    const sendVis = () => fleetClient.setVisible(document.visibilityState === "visible");
    sendVis();
    document.addEventListener("visibilitychange", sendVis);
    const tick = setInterval(() => setFleetNow(Date.now()), 500);
    return () => {
      clearInterval(tick);
      document.removeEventListener("visibilitychange", sendVis);
      fleetClient.setStartsShown(false);
      fleetClient.stop();
    };
  }, [fleetClient]);

  const fleetStarts = fleetState?.accepted?.starts ?? null;
  const fleetFamily = fleetState?.net.family ?? null;
  const fleetAdmission = fleetState?.admission ?? null;
  const directToken = fleetAdmission?.direct?.value ?? null;
  const admissionBlocked =
    startsUrl === null &&
    fleetAdmission !== null &&
    (fleetAdmission.locked || (fleetAdmission.verify && directToken === null));

  // The hosts that serve the board, in the order to try them: each host's two families (the
  // viewer's own first), then the next host. A coordinator that lists no hosts names one.
  const startsHosts = useMemo((): StartsHostUrls[] => {
    if (startsUrl !== null) {
      const first = startsDirectUrl ?? startsUrl;
      return [{ host: "", urls: startsDirectUrl && startsDirectUrl !== startsUrl ? [first, startsUrl] : [first] }];
    }
    if (admissionBlocked || !fleetStarts) return [];
    const listed = fleetStarts.hosts.length > 0 ? fleetStarts.hosts : [{ host: fleetStarts.host ?? "", url: fleetStarts.url, v4_url: fleetStarts.v4_url }];
    const out: StartsHostUrls[] = [];
    for (const h of listed) {
      const urls = (fleetFamily === "v4" ? [h.v4_url, h.url] : [h.url, h.v4_url]).filter((u): u is string => u !== null && u !== "");
      if (urls.length > 0) out.push({ host: h.host, urls });
    }
    return out;
  }, [startsUrl, startsDirectUrl, admissionBlocked, fleetStarts, fleetFamily]);
  const primaryStreamUrl = startsHosts[0]?.urls[0] ?? null;

  const waitText = startsWaitText({
    connected: fleetState?.connection === "open",
    hasState: fleetState?.accepted != null,
    noVideo: fleetState === null ? null : noVideo(fleetState),
    verifyNeeded: fleetAdmission?.verify === true,
  });
  // A page of the fleet with no stream URL has nothing to connect to: its overlay says why,
  // and the board offers no control (Pause, inspecting a flap, painting, key shortcuts).
  const noStream = fleetClient !== null && primaryStreamUrl === null;

  const effectiveAdmitToken = startsUrl === null ? directToken : null;
  const admitTokenRef = useRef<string | null>(effectiveAdmitToken);
  admitTokenRef.current = effectiveAdmitToken;

  // One client for the page's life: it keeps the board and the session count when the list of
  // hosts changes, and moves to the host the list puts first.
  const client = useMemo(() => new StartsClient(null, null, undefined, admitTokenRef.current), []);

  useEffect(() => {
    // Losing the seat closes the sockets; a coordinator that names no hosts leaves them be.
    client.setAdmitted(!admissionBlocked);
  }, [client, admissionBlocked]);

  useEffect(() => {
    client.setHosts(startsHosts);
  }, [client, startsHosts]);

  useEffect(() => {
    client.setAdmitToken(effectiveAdmitToken);
  }, [client, effectiveAdmitToken]);
  const hud = useSyncExternalStore(client.subscribeHud, client.getHud, client.getHud);
  // How many lineages the host keeps, as its keyframes list them.
  const remembered = useSyncExternalStore(client.subscribeHud, () => client.state.lineages.size, () => 0);
  // The machine named is the one the board comes from; before one serves it, the first tried.
  const streamHost = useSyncExternalStore(client.subscribeHud, client.servingHost, () => null);
  const serving = boardKey(fleetStarts?.hosts ?? [], streamHost ?? fleetStarts?.host ?? null);
  const reducedMotion = useMedia("(prefers-reduced-motion: reduce)");

  const fleetVerify = fleetState ? verifyView(fleetState) : null;
  const fleetSleep =
    fleetState?.accepted
      ? startsSleepView(
          fleetState.accepted,
          serverNow(fleetState.clock, fleetNow || Date.now()),
          fleetState.connection === "open",
          fleetState.pending.some((p) => p.intent.name === "wake"),
          fleetState.connection !== "open" || admissionBlocked || noVideo(fleetState) !== null,
        )
      : null;

  const [soundOn, setSoundOn] = useState(false);
  // Music is this viewer's own wish; the board keeps the beat while any viewer's wish asks for it.
  const [musicWanted, setMusicWanted] = useState(false);
  const inspectorRef = useRef<HTMLDivElement>(null);
  const [audioBlocked, setAudioBlocked] = useState(false);
  const [failedSong, setFailedSong] = useState<string | null>(null);
  const [paused, setPaused] = useState(false);
  const [selectedColorIdx, setSelectedColorIdx] = useState(1);
  const [eraserOn, setEraserOn] = useState(false);
  const [btOffsetMs, setBtOffsetMs] = useState(0);
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const [queuedFeedback, setQueuedFeedback] = useState<string | null>(null);
  const [auditState, setAuditState] = useState<"idle" | "busy" | "failed" | "empty">("idle");
  // Set at once: a second click can come before the button is drawn disabled.
  const auditBusyRef = useRef(false);
  const auditResetRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);

  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const rendererRef = useRef<SplitFlapBoardRenderer | null>(null);
  const audioRef = useRef<StartsAudioEngine | null>(null);
  const pausedRef = useRef(false);
  const modeRef = useRef<StartsSubMode>(hud.mode);
  const paintingRef = useRef(false);
  const lastPaintedTileRef = useRef<number | null>(null);
  const pointerDownRef = useRef<{ id: number; x: number; y: number } | null>(null);

  useEffect(() => {
    pausedRef.current = paused;
  }, [paused]);

  useEffect(() => {
    modeRef.current = hud.mode;
  }, [hud.mode]);

  useEffect(() => {
    document.title = "Starts · Solari MicroVM Board · fcvm.dev";
  }, []);

  useEffect(() => {
    if (openScene !== null) client.openOn(openScene);
  }, [client, openScene]);

  useEffect(() => {
    client.start();
    const audio = new StartsAudioEngine(() => client.playoutCoordNowMs() - client.state.playoutDelayMs);
    audioRef.current = audio;
    audio.onBlocked = () => setAudioBlocked(audio.blocked);
    const onAudioVisibility = () => audio.setHidden(document.hidden);
    onAudioVisibility();
    document.addEventListener("visibilitychange", onAudioVisibility);

    if (new URLSearchParams(window.location.search).get("debug") === "1") {
      window.__starts = {
        client,
        hud: () => client.getHud(),
        audio: () => audioRef.current,
        backend: () => rendererRef.current?.backend ?? "none",
      };
    }

    const hudTick = setInterval(() => {
      if (!pausedRef.current && !document.hidden) {
        client.emitHud();
      }
    }, 150);
    return () => {
      clearInterval(hudTick);
      document.removeEventListener("visibilitychange", onAudioVisibility);
      audio.destroy();
      audioRef.current = null;
      client.stop();
      delete window.__starts;
    };
  }, [client]);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const force2d = (() => {
      try {
        return window.localStorage.getItem("fleet-wall.canvas") === "cpu";
      } catch {
        return false;
      }
    })();
    const renderer = new SplitFlapBoardRenderer(canvas, force2d);
    rendererRef.current = renderer;

    const resize = () => {
      const rect = canvas.getBoundingClientRect();
      renderer.resize(rect.width, rect.height, window.devicePixelRatio || 1);
      renderer.render(client.state, client.playoutCoordNowMs(), reducedMotion);
    };
    resize();
    const ro = new ResizeObserver(resize);
    ro.observe(canvas);

    let raf = 0;
    const startLoop = () => {
      if (raf !== 0 || document.hidden || pausedRef.current) return;
      raf = window.requestAnimationFrame(loop);
    };
    const stopLoop = () => {
      if (raf !== 0) {
        window.cancelAnimationFrame(raf);
        raf = 0;
      }
    };
    const loop = () => {
      raf = 0;
      if (document.hidden || pausedRef.current) return;
      const flips = client.stepFrame();
      if (flips > 0) {
        audioRef.current?.triggerFlips(flips);
      }
      renderer.render(client.state, client.playoutCoordNowMs(), reducedMotion);
      raf = window.requestAnimationFrame(loop);
    };

    const onVisibility = () => {
      if (document.hidden) {
        stopLoop();
      } else {
        startLoop();
      }
    };
    document.addEventListener("visibilitychange", onVisibility);

    // Always render once when paused toggles or dependencies update, and run loop when active.
    renderer.render(client.state, client.playoutCoordNowMs(), reducedMotion);
    if (!paused) {
      startLoop();
    }

    return () => {
      document.removeEventListener("visibilitychange", onVisibility);
      stopLoop();
      ro.disconnect();
      renderer.destroy();
      rendererRef.current = null;
    };
  }, [client, paused, reducedMotion]);

  // Re-render one frame immediately when selection changes while paused so focus ring updates.
  useEffect(() => {
    if (paused && rendererRef.current) {
      rendererRef.current.render(client.state, client.playoutCoordNowMs(), reducedMotion);
    }
  }, [client, hud.selectedTile, hud.mode, paused, reducedMotion]);

  // Global keyboard shortcuts: Escape closes inspector, Space toggles Pause outside inputs/buttons.
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape" && client.state.selectedTile !== null) {
        client.selectTile(null);
        return;
      }
      if (e.key === " " && !noStream && !e.metaKey && !e.ctrlKey && !e.altKey) {
        const tag = (e.target as HTMLElement | null)?.tagName;
        if (tag === "BUTTON" || tag === "INPUT" || tag === "SELECT" || tag === "TEXTAREA" || tag === "A" || tag === "CANVAS") {
          return;
        }
        e.preventDefault();
        setPaused((p) => !p);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [client, noStream]);

  // Keep holiday music synced to Show + Audio Sync state when sound is enabled.
  useEffect(() => {
    const audio = audioRef.current;
    if (!audio) return;
    const scene = SHOW_SCENES[hud.sceneId] ?? SHOW_SCENES[0]!;
    const music = soundOn && musicWanted && !paused && hud.mode === "show" && hud.audioSyncActive ? scene.music : null;
    audio.btOffsetMs = btOffsetMs;
    void audio.setEnabled(soundOn && !paused, music).then(() => setFailedSong(audio.failedSong));
  }, [client, soundOn, musicWanted, paused, hud.mode, hud.sceneId, hud.audioSyncActive, btOffsetMs]);

  const activeColor = FLAP_PALETTE[selectedColorIdx] ?? FLAP_PALETTE[0]!;
  const isPaintMode = hud.mode === "show" && hud.sceneId === 4;
  // Music is on for this viewer when they asked for it, their sound is on and the board's beat
  // sync, which everyone shares, is on. What the flaps do depends on the beat sync alone.
  const song = hud.mode === "show" ? (SHOW_SCENES[hud.sceneId]?.music ?? null) : null;
  const musicOn = soundOn && musicWanted && hud.audioSyncActive;
  const notPlaying = musicOn && (audioBlocked || (song !== null && failedSong === song.url));
  const sceneOnBeat = hud.beatScenes.includes(hud.sceneId);
  const beatFigure = hud.audioSyncActive && sceneOnBeat && hud.beatErrP99Us !== null && hud.beatErrP99Us > 0 ? fmtUs(hud.beatErrP99Us) : null;
  const onMusic = () => {
    if (musicOn) {
      // Held back by the browser: this press may be what it was waiting for.
      if (audioBlocked && audioRef.current?.resume()) return;
      setMusicWanted(false);
      client.sendAudioSync(false);
      return;
    }
    // In the click itself: a browser lets a page make sound only from one.
    setSoundOn(true);
    setMusicWanted(true);
    // Asked even while others hold the beat, so that it stays when they let it go.
    client.sendAudioSync(true);
  };
  const brushColor = eraserOn ? ERASER_COLOR : activeColor;

  const paintTileAt = useCallback(
    (clientX: number, clientY: number) => {
      if (noStream) return;
      const tile = rendererRef.current?.tileAt(clientX, clientY, modeRef.current);
      if (tile === null || tile === undefined) return;
      if (lastPaintedTileRef.current === tile) return;
      lastPaintedTileRef.current = tile;
      client.sendInjectColor(brushColor.r, brushColor.g, brushColor.b, tile, 32);
    },
    [brushColor, client, noStream],
  );

  const inspectTileAt = useCallback(
    (clientX: number, clientY: number) => {
      if (noStream) return;
      const tile = rendererRef.current?.tileAt(clientX, clientY, modeRef.current);
      if (tile === null || tile === undefined) return;
      // Tapping any card (including Remember cards) is strictly read-only inspection.
      client.selectTile(tile);
    },
    [client, noStream],
  );

  const onCanvasKeyDown = (e: React.KeyboardEvent<HTMLCanvasElement>) => {
    if (noStream) return;
    const isRem = hud.mode === "remember";
    const cols = isRem ? REMEMBER_COLS : BOARD_COLS;
    const rows = isRem ? REMEMBER_ROWS : BOARD_ROWS;
    const currentTile = hud.selectedTile;

    const currentGridIdx = () => {
      if (currentTile === null) return 0;
      if (isRem) {
        for (let i = 0; i < REMEMBER_COUNT; i++) {
          if (rememberTileIndex(i) === currentTile) return i;
        }
        return 0;
      }
      return currentTile;
    };

    let delta: number;
    if (e.key === "ArrowRight") delta = 1;
    else if (e.key === "ArrowLeft") delta = -1;
    else if (e.key === "ArrowDown") delta = cols;
    else if (e.key === "ArrowUp") delta = -cols;
    else if (e.key === "Escape") {
      client.selectTile(null);
      return;
    } else if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      const idx = currentGridIdx();
      const tile = isRem ? rememberTileIndex(idx) : idx;
      if (isPaintMode) {
        client.sendInjectColor(brushColor.r, brushColor.g, brushColor.b, tile, 32);
      } else {
        client.selectTile(tile);
      }
      return;
    } else {
      return;
    }

    e.preventDefault();
    const cur = currentGridIdx();
    const next = Math.max(0, Math.min(cols * rows - 1, cur + delta));
    const nextTile = isRem ? rememberTileIndex(next) : next;
    client.selectTile(nextTile);
  };

  const onModeChange = (m: StartsSubMode) => {
    setPaused(false);
    client.selectTile(null);
    client.choose({ mode: m });
  };

  const onSceneChange = (id: number) => {
    setPaused(false);
    setEraserOn(false);
    client.choose({ sceneId: id });
  };

  const flashQueued = (label: string) => {
    setQueuedFeedback(label);
    setTimeout(() => {
      setQueuedFeedback((cur) => (cur === label ? null : cur));
    }, 1800);
  };

  // The Remember card a colour would go to.
  const card =
    hud.mode === "remember" && hud.selectedTile !== null && REMEMBER_TILES.has(hud.selectedTile)
      ? hud.selectedTile
      : null;

  const onInjectRememberColor = (color: (typeof FLAP_PALETTE)[number]) => {
    if (card === null) return;
    client.sendInjectColor(color.r, color.g, color.b, card, 32);
    flashQueued(`Queued ${color.name}`);
  };

  const onClearPaintBoard = () => {
    for (let i = 0; i < BOARD_TILES; i++) {
      const t = client.state.tiles[i]!;
      if (t.r !== ERASER_COLOR.r || t.g !== ERASER_COLOR.g || t.b !== ERASER_COLOR.b || t.glyph !== 32) {
        client.sendInjectColor(ERASER_COLOR.r, ERASER_COLOR.g, ERASER_COLOR.b, i, 32);
      }
    }
  };

  const onCopyReceipt = async () => {
    if (!hud.selectedReceipt) return;
    const payload = JSON.stringify(
      {
        receipt: copyable(hud.selectedReceipt),
        lineage: hud.selectedLineage,
      },
      null,
      2,
    );
    try {
      if (!navigator.clipboard?.writeText) {
        setCopyState("failed");
      } else {
        await navigator.clipboard.writeText(payload);
        setCopyState("copied");
      }
    } catch {
      setCopyState("failed");
    }
    setTimeout(() => setCopyState("idle"), 1800);
  };

  const activeScene = SHOW_SCENES[hud.sceneId] ?? SHOW_SCENES[0]!;
  const digestOk = hud.digestsMismatched === 0 && hud.gapCount === 0;
  const auditSec = hud.selectedReceipt
    ? Math.floor(hud.selectedReceipt.tPongUs / 1_000_000)
    : hud.lastSummarySec;
  // The record is on the host that produced it. Once that host is gone from the list there is no
  // endpoint to link to, so the link is left out.
  const auditOrigin = hud.selectedReceipt ? hud.selectedReceipt.auditOrigin : hud.lastSummaryOrigin;
  const auditLinkable = auditSec !== null && client.hasAuditOrigin(auditOrigin);
  const onAudit = async () => {
    if (auditSec === null || auditBusyRef.current) return;
    auditBusyRef.current = true;
    clearTimeout(auditResetRef.current);
    setAuditState("busy");
    const receipts = await client.fetchAudit(auditOrigin, auditSec);
    auditBusyRef.current = false;
    if (!receipts) {
      setAuditState(receipts === null ? "failed" : "empty");
      auditResetRef.current = setTimeout(() => setAuditState("idle"), 1800);
      return;
    }
    setAuditState("idle");
    // A file, as a browser takes a link to NDJSON: no window to be blocked, and none left blank.
    const url = URL.createObjectURL(new Blob([receipts], { type: "application/x-ndjson" }));
    const a = document.createElement("a");
    a.href = url;
    a.download = `starts-audit-${auditSec}.ndjson`;
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 60_000);
  };

  const auditText = auditState === "failed" ? "Audit failed" : auditState === "empty" ? "No receipts" : "Audit NDJSON";

  // Unified waterfall scale across visible rows so bar widths compare honestly.
  const waterfallRows = hud.waterfall.slice(-10).reverse();
  const waterfallMaxUs = waterfallRows.reduce((m, r) => Math.max(m, r.totalUs), 100_000);

  const hasRate = hud.lastSummarySec !== null;
  const rateDisplay = !hasRate ? "—" : `${hud.verifiedPerSec.toLocaleString()}/s`;

  const provenanceText = noStream
    ? "Not live"
    : !hud.connected
      ? "Connecting"
      : hud.simulated
        ? "Simulated feed"
        : "Live fleet";
  const provenanceClass = !hud.connected ? "connecting" : hud.simulated ? "sim" : "live";

  const rec = hud.selectedReceipt;
  const recTotalUs = rec ? Math.max(1, rec.totalUs) : 1;

  return (
    <div className="starts-page" data-testid="starts-page">
      <header className="top-bar starts-topbar">
        <ModeSwitch current="starts" showStarts={showStarts} />
        {noStream ? null : (
          <div className="actions starts-header-controls">
            <div className="starts-seg" role="group" aria-label="Starts demo mode" data-testid="starts-submodes">
              <button
                type="button"
                aria-pressed={hud.chosen.mode === "ping"}
                {...press(() => onModeChange("ping"))}
                data-testid="starts-mode-ping"
              >
                Ping
              </button>
              <button
                type="button"
                aria-pressed={hud.chosen.mode === "remember"}
                {...press(() => onModeChange("remember"))}
                data-testid="starts-mode-remember"
              >
                Remember
              </button>
              <button
                type="button"
                aria-pressed={hud.chosen.mode === "show"}
                {...press(() => onModeChange("show"))}
                data-testid="starts-mode-show"
              >
                Show
              </button>
            </div>
            <button
              type="button"
              className="starts-btn starts-sound-btn"
              aria-pressed={soundOn}
              aria-label={soundOn ? "Mute sound" : "Enable split-flap sound"}
              onClick={() => {
                // Sound on is the music too, in the scenes that have a song. Muted, it holds nobody to the beat.
                setSoundOn(!soundOn);
                if (!soundOn) setMusicWanted(true);
                client.sendAudioSync(!soundOn);
              }}
              data-testid="starts-sound"
            >
              <VolumeIcon on={soundOn} />
              <span className="starts-sound-label">{soundOn ? "Sound" : "Muted"}</span>
            </button>
          </div>
        )}
      </header>
      <MachineLine client={fleetClient} mode="starts" serving={serving} />
      <StartsNotice fleet={fleetClient} stream={client} variant="line" />

      <main className="starts-main">
        {/* Above the board, not over it: on a phone the board is shorter than the card. */}
        {fleetClient !== null && fleetSleep !== null ? (
          <div className="starts-sleep-bar" data-testid="starts-sleep-bar">
            <WakeCard sleep={fleetSleep} onWake={() => void fleetClient.act("wake")} />
          </div>
        ) : null}
        <section className="starts-hero" aria-label="MicroVM throughput overview">
          <div className="starts-hero-copy">
            <div className="starts-hero-title-row">
              <h1 className="starts-headline">{modeHeadline(hud.mode, activeScene.label, remembered)}</h1>
              <span className={`starts-pill ${provenanceClass}`} data-testid="starts-provenance">
                <span className="starts-pill-dot" aria-hidden="true" />
                {provenanceText}
              </span>
            </div>
            <p className="starts-subline">
              Shared board · playout {hud.playoutDelayMs} ms ·{" "}
              {hud.digestsMatched > 0 && digestOk
                ? `FNV-64 verified (${hud.digestsMatched}s)`
                : !digestOk
                  ? `gaps ${hud.gapCount}, mismatch ${hud.digestsMismatched}`
                  : "verifying 1 Hz digest"}
            </p>
          </div>

          <div className="starts-kpi-strip" aria-label="Verified start metrics">
            <div className="starts-kpi primary">
              <span className="starts-kpi-value" data-testid="starts-rate">
                {rateDisplay}
              </span>
              <span className="starts-kpi-label">Verified starts / s</span>
              <StartsNotice fleet={fleetClient} stream={client} variant="short" />
            </div>
            <div className="starts-kpi">
              <span className="starts-kpi-value" data-testid="starts-latency">
                {fmtMs(hud.p50StartToPongMs)}
              </span>
              <span className="starts-kpi-label">Start → Pong p50 (p99 {fmtMs(hud.p99StartToPongMs)})</span>
            </div>
            <div className="starts-kpi desktop-only">
              <span className="starts-kpi-value" data-testid="starts-pong-rtt">
                {fmtUs(hud.p50PongRttUs)}
              </span>
              <span className="starts-kpi-label">Vsock RTT p50</span>
            </div>
            <div className="starts-kpi desktop-only">
              <span className="starts-kpi-value ok" data-testid="starts-total">
                {hud.totalVerified.toLocaleString()}
              </span>
              <span className="starts-kpi-label">Session verified</span>
            </div>
          </div>
        </section>

        <div className="starts-workspace">
          <div className="starts-board-col">
            <section className="starts-bezel" aria-label="Solari split-flap board">
              <div className="starts-bezel-bar">
                <span className="starts-bezel-title">
                  {hud.mode === "ping"
                    ? "40×25 MICROVM BOARD · 1,000 CARDS"
                    : hud.mode === "remember"
                      ? `STATEFUL LINEAGES${remembered > 0 ? ` · ${remembered} CHECKPOINTS` : ""}`
                      : `SHOW · ${activeScene.label.toUpperCase()} · DELTA VM FLIPS`}
                </span>
                {noStream ? null : (
                  <div className="starts-bezel-actions">
                    <span className="starts-bezel-hint">
                      {isPaintMode
                        ? "Click or drag any flap to paint"
                        : "Tap any flap to inspect its VM receipt"}
                    </span>
                    <button
                      type="button"
                      className="starts-btn starts-btn-compact"
                      aria-pressed={paused}
                      onClick={() => setPaused((p) => !p)}
                      data-testid="starts-pause"
                      title="Pause or resume board playout (Space)"
                    >
                      <PauseIcon paused={paused} />
                      <span>{paused ? "Resume" : "Pause"}</span>
                    </button>
                  </div>
                )}
              </div>

              <div className="starts-canvas-wrap">
                <canvas
                  ref={canvasRef}
                  tabIndex={noStream ? -1 : 0}
                  role="application"
                  aria-label={
                    noStream
                      ? "MicroVM split-flap board. No stream is live."
                      : hud.mode === "remember"
                        ? "Stateful microVM lineage board. Use arrow keys and Enter to inspect a card."
                        : "40 by 25 microVM split-flap board. Use arrow keys and Enter to inspect a card."
                  }
                  className={`starts-canvas${isPaintMode ? " paint-mode" : ""}`}
                  data-testid="starts-board"
                  onKeyDown={onCanvasKeyDown}
                  onPointerDown={(e) => {
                    if (isPaintMode) {
                      paintingRef.current = true;
                      lastPaintedTileRef.current = null;
                      e.currentTarget.setPointerCapture?.(e.pointerId);
                      paintTileAt(e.clientX, e.clientY);
                    } else {
                      pointerDownRef.current = { id: e.pointerId, x: e.clientX, y: e.clientY };
                    }
                  }}
                  onPointerMove={(e) => {
                    if (isPaintMode && paintingRef.current) {
                      paintTileAt(e.clientX, e.clientY);
                    }
                  }}
                  onPointerUp={(e) => {
                    if (isPaintMode) {
                      paintingRef.current = false;
                      lastPaintedTileRef.current = null;
                      return;
                    }
                    const down = pointerDownRef.current;
                    pointerDownRef.current = null;
                    if (!down || down.id !== e.pointerId) return;
                    const dist = Math.hypot(e.clientX - down.x, e.clientY - down.y);
                    if (dist < 8) {
                      inspectTileAt(e.clientX, e.clientY);
                    }
                  }}
                  onPointerCancel={() => {
                    paintingRef.current = false;
                    lastPaintedTileRef.current = null;
                    pointerDownRef.current = null;
                  }}
                  onPointerLeave={() => {
                    if (isPaintMode && !paintingRef.current) {
                      lastPaintedTileRef.current = null;
                    }
                  }}
                />
                {fleetClient !== null && primaryStreamUrl === null && !fleetSleep ? (
                  <div className="starts-fleet-overlay" data-testid="starts-fleet-overlay">
                    <div className="starts-wait-card" role="status">
                      <span className="starts-wait-title">{waitText.title}</span>
                      <span className="starts-wait-sub">{waitText.sub}</span>
                      {waitText.button ? (
                        <button type="button" className="starts-btn" onClick={() => fleetClient.takeSeat()}>
                          {waitText.button}
                        </button>
                      ) : null}
                    </div>
                  </div>
                ) : null}
              </div>
            </section>

            {/* No board, nothing to control: the overlay above says what is coming. */}
            {noStream ? null : <section className="starts-mode-bar" aria-label="Mode controls">
              {hud.mode === "ping" ? (
                <div className="starts-control-row spread">
                  <div className="starts-legend">
                    <span className="starts-legend-item"><i className="dot ready" />Clone + restore</span>
                    <span className="starts-legend-item"><i className="dot arm" />Arm hold</span>
                    <span className="starts-legend-item"><i className="dot pong" />Ping → Pong</span>
                    <span className="starts-legend-item"><i className="dot gone" />Teardown</span>
                    <span className="starts-legend-item"><i className="dot tail" />Amber flap: p99 tail</span>
                  </div>
                  <span className="starts-kbd-hint">Keys: Arrows inspect · Space pause</span>
                </div>
              ) : null}

              {hud.mode === "remember" ? (
                <div className="starts-control-row spread">
                  <div className="starts-control-group">
                    <span className="starts-control-label">
                      {card === null
                        ? "Pick a card, then a color for it to remember"
                        : `Color for card (${card % BOARD_COLS}, ${Math.floor(card / BOARD_COLS)})`}
                    </span>
                    <div className="starts-palette" role="group" aria-label="Color palette">
                      {FLAP_PALETTE.map((c, idx) => (
                        <button
                          key={c.hex}
                          type="button"
                          className="starts-swatch"
                          style={{ background: c.hex }}
                          title={c.name}
                          aria-label={c.name}
                          disabled={card === null}
                          onClick={() => {
                            setSelectedColorIdx(idx);
                            onInjectRememberColor(c);
                          }}
                          data-testid={`starts-color-${idx}`}
                        />
                      ))}
                    </div>
                    {queuedFeedback ? (
                      <span className="starts-feedback" role="status">{queuedFeedback}</span>
                    ) : null}
                  </div>
                  <button
                    type="button"
                    className="starts-btn"
                    aria-pressed={hud.ramDiskMode}
                    onClick={() => client.sendRamDisk(!hud.ramDiskMode)}
                    data-testid="starts-ram-disk"
                  >
                    {hud.ramDiskMode ? "Also saved to disk: on" : "Also saved to disk: off"}
                  </button>
                </div>
              ) : null}

              {hud.mode === "show" ? (
                <div className="starts-show-controls">
                  <div className="starts-control-row spread">
                    <div className="starts-seg wrap" role="group" aria-label="Show scene" data-testid="starts-scenes">
                      {hud.scenes.map((s) => (
                        <button
                          key={s.key}
                          type="button"
                          aria-pressed={hud.chosen.sceneId === s.id}
                          {...press(() => onSceneChange(s.id))}
                          data-testid={`starts-scene-${s.key}`}
                        >
                          {s.label}
                        </button>
                      ))}
                    </div>

                    {activeScene.music ? (
                      <div className="starts-control-group">
                        <button type="button" className="starts-btn" aria-pressed={musicOn} onClick={onMusic} data-testid="starts-music-sync">
                          {notPlaying ? "Music: not playing" : musicOn ? "Music: on" : "Music: off"}
                        </button>
                        {beatFigure !== null ? (
                          <span className="starts-mono-chip" data-testid="starts-beat-err">
                            Flips land within {beatFigure} of the beat
                          </span>
                        ) : null}
                        {musicOn ? (
                          <label className="starts-slider-wrap" title="For Bluetooth speakers, which play late" data-testid="starts-sound-delay">
                            <span>Sound delay: {btOffsetMs >= 0 ? `+${btOffsetMs}` : btOffsetMs} ms</span>
                            <input
                              type="range"
                              min={-300}
                              max={300}
                              step={10}
                              value={btOffsetMs}
                              onChange={(e) => setBtOffsetMs(Number(e.target.value))}
                            />
                          </label>
                        ) : null}
                      </div>
                    ) : null}
                    {isPaintMode ? (
                      <div className="starts-control-group">
                        <span className="starts-control-label">Brush</span>
                        <div className="starts-palette" role="group" aria-label="Paint color">
                          {FLAP_PALETTE.map((c, idx) => (
                            <button
                              key={c.hex}
                              type="button"
                              className="starts-swatch"
                              style={{ background: c.hex }}
                              title={c.name}
                              aria-label={c.name}
                              aria-pressed={!eraserOn && selectedColorIdx === idx}
                              onClick={() => {
                                setEraserOn(false);
                                setSelectedColorIdx(idx);
                              }}
                            />
                          ))}
                        </div>
                        <button
                          type="button"
                          className="starts-btn starts-btn-compact"
                          aria-pressed={eraserOn}
                          onClick={() => setEraserOn((v) => !v)}
                          data-testid="starts-paint-eraser"
                        >
                          Eraser
                        </button>
                        <button
                          type="button"
                          className="starts-btn starts-btn-compact"
                          onClick={onClearPaintBoard}
                          data-testid="starts-paint-clear"
                        >
                          Clear
                        </button>
                      </div>
                    ) : null}
                    <span className="starts-kbd-hint">Keys: Arrows inspect · Space pause</span>
                  </div>
                </div>
              ) : null}
            </section>}
          </div>

          <aside className="starts-rail" aria-label="Receipt inspector and live activity">
            {rec ? (
              <div className="starts-inspector" data-testid="starts-inspector" ref={inspectorRef} tabIndex={-1}>
                <div className="starts-inspector-head">
                  <div>
                    <div className="starts-inspector-title">
                      Card ({rec.col}, {rec.row}) · VM #{rec.vmSeq}
                    </div>
                    <div className="starts-inspector-sub">
                      store-{rec.hostIdx + 1} · {hud.simulated ? "Simulated" : "Live KVM"}
                    </div>
                  </div>
                  <div className="starts-inspector-head-actions">
                    <button
                      type="button"
                      className="starts-btn starts-btn-compact"
                      onClick={() => client.selectTile(null)}
                      data-testid="starts-inspector-close"
                    >
                      Close
                    </button>
                  </div>
                </div>

                {hud.newerVmSeq !== null ? (
                  <button
                    type="button"
                    className="starts-btn"
                    onClick={() => {
                        client.selectTile(rec.tile);
                        // This button goes away: keep the keyboard in the panel.
                        inspectorRef.current?.focus();
                      }}
                    data-testid="starts-inspector-latest"
                  >
                    Show the latest VM (#{hud.newerVmSeq.toLocaleString("en-US")})
                  </button>
                ) : hud.selectedIsLatest ? (
                  <p className="starts-note">
                    This flap&apos;s latest microVM.{hud.mode === "show" ? " Only flaps that change start one." : ""}
                  </p>
                ) : null}

                <div className={`starts-status-banner${rec.verifiedMac ? " ok" : " bad"}`}>
                  <span>{rec.verifiedMac ? "PONG MAC VERIFIED" : "UNVERIFIED"}</span>
                  <span className="starts-swatch-mini" style={{ background: `rgb(${rec.r}, ${rec.g}, ${rec.b})` }} />
                </div>

                {hud.mode === "remember" && hud.selectedKept !== null ? (
                  <p className="starts-note" data-testid="starts-kept">
                    Kept through {hud.selectedKept} {hud.selectedKept === 1 ? "restart" : "restarts"}
                  </p>
                ) : null}

                <div className="starts-phase-block">
                  <div className="starts-phase-head">
                    <span>Lifecycle</span>
                    <span>{(rec.totalUs / 1000).toFixed(2)} ms total</span>
                  </div>
                  <div className="starts-wf-track tall">
                    <div className="starts-wf-ready" style={{ width: `${(rec.readyUs / recTotalUs) * 100}%` }} />
                    <div className="starts-wf-arm" style={{ width: `${(rec.armWaitUs / recTotalUs) * 100}%` }} />
                    <div className="starts-wf-pong" style={{ width: `${Math.max(1.5, (rec.pongRttUs / recTotalUs) * 100)}%` }} />
                    <div className="starts-wf-gone" style={{ width: `${(rec.teardownUs / recTotalUs) * 100}%` }} />
                  </div>
                </div>

                <dl className="starts-kv">
                  <dt>Clone + Restore</dt>
                  <dd>{(rec.readyUs / 1000).toFixed(2)} ms</dd>
                  <dt>Arm Hold</dt>
                  <dd>{(rec.armWaitUs / 1000).toFixed(2)} ms</dd>
                  <dt>Ping → Pong RTT</dt>
                  <dd>{fmtUs(rec.pongRttUs)}</dd>
                  <dt>Teardown</dt>
                  <dd>{(rec.teardownUs / 1000).toFixed(2)} ms</dd>
                  {hud.selectedLineage ? (
                    <>
                      <dt>Lineage Gen</dt>
                      <dd>g{hud.selectedLineage.gen}</dd>
                      <dt>PID Transition</dt>
                      <dd>
                        {hud.selectedLineage.prevPid} → {hud.selectedLineage.lastPid}
                      </dd>
                      <dt>Snapshot Save</dt>
                      <dd>{(hud.selectedLineage.snapshotUs / 1000).toFixed(1)} ms</dd>
                      <dt>Disk fsync</dt>
                      <dd>{rec.diskVerified ? "VERIFIED" : "RAM only"}</dd>
                    </>
                  ) : null}
                </dl>

                <details className="starts-evidence">
                  <summary>Cryptographic proof</summary>
                  <dl className="starts-kv compact">
                    <dt>Nonce (lo 32b)</dt>
                    <dd>0x{rec.nonceLoHex}</dd>
                    <dt>MAC tag (4B)</dt>
                    <dd>0x{rec.macTagHex}</dd>
                    {hud.selectedLineage ? (
                      <>
                        <dt>SHA-256 chain</dt>
                        <dd>{hud.selectedLineage.chainPrefixHex}…</dd>
                      </>
                    ) : null}
                  </dl>
                  <p className="starts-note">
                    HMAC-SHA256 proves the guest ran inside the microVM and observed the
                    coordinator&apos;s fresh nonce before teardown.
                  </p>
                </details>

                <div className="starts-control-row">
                  <button type="button" className="starts-btn" onClick={() => void onCopyReceipt()}>
                    {copyState === "copied" ? "Copied JSON" : copyState === "failed" ? "Copy failed" : "Copy JSON"}
                  </button>
                  {auditLinkable ? (
                    <button type="button" className="starts-btn" data-testid="starts-audit" disabled={auditState === "busy"} onClick={() => void onAudit()}>
                      {auditText}
                    </button>
                  ) : null}
                </div>
              </div>
            ) : (
              <div className="starts-rail-overview">
                <div className="starts-rail-section" data-testid="starts-how">
                  <h2 className="starts-rail-heading">How this mode works</h2>
                  <p className="starts-note">{modeSummary(hud.mode, activeScene.everyFlap === true)}</p>
                  {song !== null ? (
                    <p className="starts-note">
                      {!sceneOnBeat
                        ? "Turn on Music to hear this scene's song."
                        : `${hud.audioSyncActive ? "The flaps are flipping on the beat." : "Turn on Music and the flaps flip on the beat."} Each microVM starts early and waits. On the next beat, two a second, it is asked to answer.${hud.audioSyncActive && !musicOn ? " Turn on Music to hear the song." : ""}`}
                      {beatFigure !== null ? ` Right now 99 of 100 flips land within ${beatFigure} of the beat.` : ""}
                    </p>
                  ) : null}
                </div>

                <div className="starts-rail-section starts-rail-wf">
                  <div className="starts-rail-heading-row">
                    <h2 className="starts-rail-heading">Recent verified VMs</h2>
                    <span className="starts-mono-sub">scale {(waterfallMaxUs / 1000).toFixed(0)} ms</span>
                  </div>
                  <div className="starts-waterfall" data-testid="starts-waterfall">
                    {waterfallRows.length === 0 ? (
                      <p className="starts-note">Waiting for verified PONG receipts…</p>
                    ) : (
                      waterfallRows.map((r) => (
                        <button
                          key={r.vmSeq}
                          type="button"
                          className="starts-wf-row"
                          onClick={() => client.selectReceipt(r)}
                        >
                          <span className="starts-wf-seq">#{r.vmSeq}</span>
                          <span className="starts-wf-track">
                            <span className="starts-wf-ready" style={{ width: `${(r.readyUs / waterfallMaxUs) * 100}%` }} />
                            <span className="starts-wf-arm" style={{ width: `${(r.armWaitUs / waterfallMaxUs) * 100}%` }} />
                            <span className="starts-wf-pong" style={{ width: `${Math.max(1.5, (r.pongRttUs / waterfallMaxUs) * 100)}%` }} />
                            <span className="starts-wf-gone" style={{ width: `${(r.teardownUs / waterfallMaxUs) * 100}%` }} />
                          </span>
                          <span className="starts-wf-ms">{fmtVmDuration(r.startToPongUs)}</span>
                        </button>
                      ))
                    )}
                  </div>
                </div>

                <div className="starts-rail-foot">
                  <span className="starts-mono-sub">
                    {hud.digestsMatched > 0 && digestOk
                      ? `FNV-64 digest matched (${hud.digestsMatched}s)`
                      : !digestOk
                        ? `gaps: ${hud.gapCount}, mismatch: ${hud.digestsMismatched}`
                        : "Awaiting 1 Hz audit digest"}
                  </span>
                  {auditLinkable ? (
                    <button type="button" className="starts-link" data-testid="starts-audit" disabled={auditState === "busy"} onClick={() => void onAudit()}>
                      {auditText}
                    </button>
                  ) : null}
                </div>
              </div>
            )}
            <MachinePanel client={fleetClient} mode="starts" serving={serving} />
          </aside>
        </div>
      </main>
      {fleetClient && fleetVerify?.prompt ? (
        <div className="verify-pop" role="dialog" aria-label={fleetVerify.title}>
          <VerifyCard client={fleetClient} verify={fleetVerify} />
        </div>
      ) : null}
    </div>
  );
}
