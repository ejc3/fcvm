"use client";

// Phones mode (`?mode=phones`): the phones' own image on the canvas, seamless until the fleet
// zooms out, then each phone apart in a body of its own. The zoom is shared by every viewer
// (state.phones.zoomed_out); which phone is opened is this viewer's own. The page measures the
// stage, forwards input as actions and draws the view model core/phones.ts computes.

import { PageCaption } from "./Landing.tsx";
import { useEffect, useMemo, useRef, useState, useSyncExternalStore, type CSSProperties } from "react";
import {
  PHONES_LINK,
  mirrorLeadMs,
  mirrorBanded,
  serverNow,
  zoomProgressAt,
  phonesView,
  sameViewer,
  askTap,
  tapAsked,
  tapPoint,
  TAP,
  TAP_INTERVAL_MS,
  type Box,
  type MirrorPicture,
  type PhoneCard,
  type PhonePanel,
  type PhonesView,
  type SceneClock,
  type StreamReadout,
  type TakeoverView,
  type TapAsk,
  type TapTarget,
} from "../../core/index.ts";
import { RateMeter } from "../../core/meter.ts";
import type { MirrorIn, MirrorOut, MirrorStatsMsg } from "./mirror/mirror-msgs.ts";
import { canDecodeH264, WallClient } from "./wall-client.ts";
import { VerifyCard } from "./Turnstile.tsx";
import { ModeSwitch } from "./ModeSwitch.tsx";
import { MachineLine } from "./Machine.tsx";
import { NoVideoCard } from "./NoVideoCard.tsx";
import { WakeCard } from "./Overlays.tsx";
import { Timeline } from "./FocusPanel.tsx";
import { boxOf, budgetParam, sameBox, saveData, useMedia, useTabVisibility } from "./hooks.ts";
import "./phones.css";

const localNow = () => performance.timeOrigin + performance.now();

declare global {
  interface Window {
    /** With ?debug=1 the phones page exposes the same hook as the wall, with its own view. */
    __phones?: { client: WallClient; view: () => PhonesView; mirror: () => MirrorStatsMsg | null };
  }
}


const at = (b: Box): CSSProperties => ({ left: b.x, top: b.y, width: b.w, height: b.h });

/** The line under a phone. Its parts are elements of their own, so a narrow label box can lay them out again (phones.css). */
function PhoneLine({ label }: { label: string }) {
  const [name, status] = label.split(" · ");
  const verb = "restored in ";
  return (
    <span className="phone-line">
      {name}
      {status === undefined ? null : (
        <>
          <i> · </i>
          <em>
            {status.startsWith(verb) ? (
              <>
                <b>{verb}</b>
                {status.slice(verb.length)}
              </>
            ) : (
              status
            )}
          </em>
        </>
      )}
    </span>
  );
}

function Bezel({ card }: { card: PhoneCard }) {
  if (!card.bezel || card.bezelOpacity <= 0.001) return null;
  const p = card.pad;
  return (
    <div
      className="phone-body"
      data-testid="phone-bezel"
      data-phone={card.id}
      aria-hidden="true"
      style={{
        ...at(card.bezel),
        borderWidth: `${p.top}px ${p.right}px ${p.bottom}px ${p.left}px`,
        borderRadius: card.radius,
        opacity: card.bezelOpacity,
        ["--pt" as string]: `${p.top}px`,
      }}
    />
  );
}

function PanelView({
  panel,
  narrow,
  top,
  client,
  slot,
  onBack,
  backRef,
  onView,
  onAction,
  takeRef,
  takeAsked,
  onTakeBlur,
}: {
  panel: PhonePanel;
  narrow: boolean;
  top: number;
  client: WallClient;
  slot: string | null;
  onBack: () => void;
  backRef: React.RefObject<HTMLButtonElement | null>;
  onView: (v: TakeoverView) => void;
  onAction: (action: string, claim: string) => void;
  /** The take-over button, which a click on a screen that is not held moves focus to. */
  takeRef: React.RefObject<HTMLButtonElement | null>;
  /** That click moved focus here: the button is outlined until focus leaves it. */
  takeAsked: boolean;
  onTakeBlur: () => void;
}) {
  const b = panel.borrow;
  // The buttons of a phone that was held go with the claim, given back or timed out: the focus one
  // of them had stays in the panel.
  const held = b.kind === "yours";
  const wasHeld = useRef(held);
  useEffect(() => {
    if (wasHeld.current && !held && (document.activeElement === null || document.activeElement === document.body)) backRef.current?.focus();
    wasHeld.current = held;
  }, [held, backRef]);
  return (
    <aside className={`phone-sheet${narrow ? " narrow" : ""}`} role="dialog" aria-labelledby="phone-title" data-testid="phone-panel" style={narrow ? { top } : undefined}>
      <div className="phone-sheet-head">
        <button ref={backRef} type="button" className="btn" onClick={onBack} data-testid="phone-back">
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <path d="M15 18l-6-6 6-6" />
          </svg>
          {panel.back}
        </button>
        {b.kind === "yours" ? (
          // Outside the part that scrolls: the time left and the way to give the phone back are in
          // view whatever the panel shows.
          <>
            <button type="button" className="btn" onClick={() => client.act("release_phone", { claim: b.session })} data-testid="phone-give-back">
              {b.giveBack}
            </button>
            <span className="total" data-testid="phone-countdown">
              {b.countdown}
            </span>
          </>
        ) : null}
      </div>
      <div className="phone-sheet-body">
        <section className="card">
          <div className="head">
            <h1 id="phone-title">{panel.title}</h1>
            <span className="state" data-testid="phone-state">
              {panel.state}
            </span>
          </div>
          <dl data-testid="phone-rows">
            {panel.rows.map((r) => (
              <div key={r.term} style={{ display: "contents" }}>
                <dt>{r.term}</dt>
                <dd>{r.value}</dd>
              </div>
            ))}
            {panel.stats.map((r) => (
              <div key={r.key} style={{ display: "contents" }} data-testid="phone-stat">
                <dt>{r.term}</dt>
                <dd data-testid={`stat-${r.key}`}>
                  <span className="stat">
                    <span className="num">{r.text}</span>
                    {r.meter !== null && r.fraction !== null && (
                      <span className="bar" role="meter" aria-label={r.meter.name} aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(r.fraction * 100)} aria-valuetext={r.meter.valuetext}>
                        <i style={{ width: `${(r.fraction * 100).toFixed(0)}%` }} />
                      </span>
                    )}
                  </span>
                </dd>
              </div>
            ))}
          </dl>
        </section>
        <section className="card" aria-labelledby="borrow-h" data-testid="phone-borrow" data-kind={b.kind}>
          {b.kind === "free" ? (
            <>
              <h2 id="borrow-h">Take over</h2>
              <p className="note">{b.note}</p>
              <button ref={takeRef} type="button" className="btn primary" style={{ justifyContent: "center" }} disabled={b.button.disabled} onClick={() => client.act("claim_phone", slot === null ? {} : { phone: slot })} onBlur={onTakeBlur} data-asked={takeAsked ? "true" : undefined} data-testid="phone-take">
                {b.button.label}
              </button>
            </>
          ) : b.kind === "yours" ? (
            <>
              <h2 id="borrow-h">Your phone</h2>
              <div className="view-switch" role="group" aria-label="View" data-testid="phone-views">
                {b.views.map((v) => (
                  <button key={v.name} type="button" className="btn" aria-pressed={v.pressed} disabled={v.disabled} onClick={() => onView(v.name)} data-testid={`phone-view-${v.name}`}>
                    {v.label}
                  </button>
                ))}
              </div>
              {b.viewsNote ? <p className="note">{b.viewsNote}</p> : null}
              <dl className="readouts" data-testid="phone-readouts">
                {b.readouts.map((r) => (
                  <div key={r.name} data-testid={`phone-readout-${r.name}`}>
                    <dt>{r.label}</dt>
                    <dd>{r.value}</dd>
                    {r.detail ? <dd className="detail">{r.detail}</dd> : null}
                  </div>
                ))}
              </dl>
              <div className="actions-grid" role="group" aria-label="Actions">
                {b.actions.map((a) => (
                  <button key={a.name} type="button" className="btn" disabled={a.disabled} title={a.title} onClick={() => onAction(a.name, b.session)} data-testid={`phone-action-${a.name}`}>
                    {a.label}
                  </button>
                ))}
              </div>
            </>
          ) : (
            <>
              <h2 id="borrow-h">Borrowed</h2>
              <p className="note" data-testid="phone-lent">
                {b.text}
              </p>
            </>
          )}
        </section>
        <section className="card" aria-labelledby="restore-h">
          <div className="head">
            <h2 id="restore-h">{panel.restoreTitle}</h2>
            <span className="total" data-testid="phone-restore-total">
              {panel.restoreTotal}
            </span>
          </div>
          <p className="note">{panel.restoreNote}</p>
          {panel.restoreNow ? <p className="now">{panel.restoreNow}</p> : null}
          <Timeline steps={panel.timeline} ec2={false} />
        </section>
      </div>
    </aside>
  );
}

export function Phones({ coordUrl, directUrl, showStarts = true }: { coordUrl: string; directUrl: string | null; mediaUrl: string; showStarts?: boolean }) {
  const client = useMemo(() => new WallClient(coordUrl, (st) => st.phones?.tiles ?? [], directUrl, { link: PHONES_LINK, waits: true }), [coordUrl, directUrl]);
  const state = useSyncExternalStore(client.subscribe, client.getState, client.getState);
  const [now, setNow] = useState(0);
  const [canDecode, setCanDecode] = useState(true);
  const [painted, setPainted] = useState(false);
  const [dpr, setDpr] = useState(1);
  const [viewport, setViewport] = useState({ w: 0, h: 0 });
  const [stage, setStage] = useState<Box | null>(null);
  const [openId, setOpenId] = useState<string | null>(null);
  const narrow = useMedia("(max-width: 700px)");
  const reducedMotion = useMedia("(prefers-reduced-motion: reduce)");
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const stageRef = useRef<HTMLDivElement | null>(null);
  const viewRef = useRef<PhonesView | null>(null);
  const backRef = useRef<HTMLButtonElement | null>(null);
  const cardButtons = useRef(new Map<string, HTMLButtonElement>());
  const returnTo = useRef<string | null>(null);

  useEffect(() => {
    document.title = "Phones";
  }, []);

  // Clock, capability, connection.
  useEffect(() => {
    setNow(localNow());
    const id = setInterval(() => setNow(localNow()), 250);
    client.start();
    void canDecodeH264().then(setCanDecode);
    const off = client.onPainted(() => setPainted(true));
    return () => {
      clearInterval(id);
      off();
      client.stop();
    };
  }, [client]);

  useTabVisibility(client);

  // Screen size and the stage.
  useEffect(() => {
    const measure = () => {
      setDpr(window.devicePixelRatio || 1);
      setViewport((v) => (v.w === window.innerWidth && v.h === window.innerHeight ? v : { w: window.innerWidth, h: window.innerHeight }));
      setStage((a) => {
        const next = boxOf(stageRef.current);
        return sameBox(a, next) ? a : next;
      });
    };
    measure();
    const ro = new ResizeObserver(measure);
    if (stageRef.current) ro.observe(stageRef.current);
    window.addEventListener("resize", measure);
    const mq = window.matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`);
    mq.addEventListener("change", measure);
    return () => {
      ro.disconnect();
      window.removeEventListener("resize", measure);
      mq.removeEventListener("change", measure);
    };
  }, [narrow]);

  // The zoom is the fleet's: it moves toward state.phones.zoomed_out over ZOOM_MS from the moment
  // the snapshot flips. The first snapshot sets it without a run, and so does reduced motion.
  const phones = state.accepted?.phones ?? null;
  const target = phones?.zoomed_out ? 1 : 0;
  const hasPhones = phones !== null;
  const [progress, setProgress] = useState(0);
  const progressRef = useRef(0);
  const settled = useRef<number | null>(null);
  useEffect(() => {
    if (!hasPhones) return;
    const set = (p: number) => {
      progressRef.current = p;
      setProgress(p);
    };
    if (settled.current === null || reducedMotion) {
      settled.current = target;
      set(target);
      return;
    }
    if (settled.current === target) return;
    settled.current = target;
    const from = progressRef.current;
    const start = performance.now();
    let id = 0;
    const tick = () => {
      const p = zoomProgressAt(from, target, start, performance.now());
      set(p);
      if (p !== target) id = requestAnimationFrame(tick);
    };
    id = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(id);
  }, [hasPhones, target, reducedMotion]);

  // ---- the take-over views and their readouts (docs/fleet/ARCHITECTURE.md, "The GPU mirror") ----

  const [takeoverWanted, setTakeover] = useState<TakeoverView>("video");
  const [mirrorStats, setMirrorStats] = useState<MirrorStatsMsg | null>(null);
  const mirrorStatsRef = useRef<MirrorStatsMsg | null>(null);
  mirrorStatsRef.current = mirrorStats;
  const [mirrorNote, setMirrorNote] = useState<string | null>(null);
  // whether this browser's canvas has WebGL2: without it the mirror cannot open and the video stays
  const [mirrorGl, setMirrorGl] = useState<"unknown" | "ready" | "unavailable">("unknown");
  const takeover: TakeoverView = mirrorGl === "unavailable" ? "video" : takeoverWanted;
  const held = state.accepted?.phones?.tiles.find((t) => t.borrowed?.session !== undefined && sameViewer(t.borrowed.viewer ?? null, state.you)) ?? null;
  const heldSession = held?.borrowed?.session ?? null;
  const videoMeter = useRef({ meter: new RateMeter(), last: null as number | null, session: null as string | null });
  const videoStats = held ? state.frames?.tiles[`d:${held.id}`] : undefined;
  const vm = videoMeter.current;
  if (vm.session !== heldSession) {
    vm.meter.reset();
    vm.last = null;
    vm.session = heldSession;
  }
  if (videoStats?.bytes !== undefined && state.frames) {
    if (vm.last !== null && videoStats.bytes >= vm.last) vm.meter.add(state.frames.at, videoStats.bytes - vm.last);
    vm.last = videoStats.bytes;
  }
  useEffect(() => {
    if (heldSession === null) setTakeover("video");
  }, [heldSession]);
  // the scene clock, to tell Robot Park's stamp from a screen that only reads as one; a stamp's age
  // is judged at the mirror's report that carries it
  const epoch = state.accepted?.scene.epoch_unix_ms ?? null;
  const sceneClock: SceneClock = { now: mirrorStats?.at ?? localNow(), sceneAt: (local) => (epoch === null ? null : serverNow(state.clock, local) - epoch) };
  const readouts = {
    video:
      held && takeover !== "mirror"
        ? ({ bps: vm.meter.perSecond(localNow()), total: vm.meter.total, fps: videoStats?.fps ?? 0 } satisfies StreamReadout)
        : null,
    mirror:
      held && takeover !== "video"
        ? ({
            bps: mirrorStats?.wireBps ?? 0,
            total: mirrorStats?.wireBytes ?? 0,
            fps: mirrorStats?.fps ?? 0,
            repliesPerSec: mirrorStats?.repliesPerSec ?? 0,
            note: mirrorNote,
            partial: !held.actions.includes("restart_app"),
            leadMs: mirrorLeadMs(mirrorStats?.stamp ?? null, videoStats?.newestT ?? null, state.frames?.at ?? null, sceneClock),
            codec: mirrorStats ? "zstd" : null,
            ratio: mirrorStats && mirrorStats.wireBytes > 0 ? mirrorStats.tapBytes / mirrorStats.wireBytes : null,
            decodeMsPerSec: mirrorStats?.decodeMsPerSec ?? null,
          } satisfies StreamReadout)
        : null,
  };
  const mirrorPicture: MirrorPicture | null =
    held && takeover !== "video" && mirrorStats && mirrorStats.width > 0
      ? { id: held.id, w: mirrorStats.width, h: mirrorStats.height, banded: mirrorBanded(mirrorStats.stamp, sceneClock.sceneAt) }
      : null;

  const view = useMemo(
    () =>
      phonesView({
        state,
        now: now || 0,
        dpr,
        stage,
        progress,
        narrow,
        reducedMotion,
        openId,
        canDecode,
        takeover,
        readouts,
        mirrorPicture,
        mirrorUnavailable: mirrorGl === "unavailable" ? "This browser has no WebGL2, so it can show the video only." : null,
        // ?budget= fixes it; a browser asking to save data stays at lo
        budgetBps: budgetParam() ?? (saveData() ? PHONES_LINK.startBps : client.linkBudgetBps),
      }),
    // readouts and the link's budget change with now and the worker's reports
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [state, now, dpr, stage, progress, narrow, reducedMotion, openId, canDecode, takeover, mirrorStats, mirrorNote, mirrorGl],
  );
  viewRef.current = view;

  // The mirror's worker draws on a canvas of its own. A canvas can be handed to a worker only once,
  // so each mount makes a new one (React runs a mount twice in development). Its messages are
  // handled from the start, so a WebGL2 failure is known before the mirror is asked for.
  const mirrorHostRef = useRef<HTMLDivElement | null>(null);
  const mirrorWorker = useRef<Worker | null>(null);
  const onMirror = useRef<(x: MirrorOut) => void>(() => {});
  useEffect(() => {
    const host = mirrorHostRef.current;
    if (!host) return;
    const c = document.createElement("canvas");
    c.width = 720;
    c.height = 1280;
    c.setAttribute("aria-label", "The GPU mirror: this phone drawn by your browser from its GL commands");
    host.appendChild(c);
    const w = new Worker(new URL("./mirror/mirror.worker.ts", import.meta.url), { type: "module" });
    mirrorWorker.current = w;
    w.onmessage = (e: MessageEvent<MirrorOut>) => onMirror.current(e.data);
    const off = c.transferControlToOffscreen();
    w.postMessage({ type: "canvas", canvas: off } satisfies MirrorIn, [off]);
    return () => {
      w.terminate();
      mirrorWorker.current = null;
      c.remove();
    };
  }, []);
  const m = view.mirror;
  // The stream is the borrow's, not the token's: a renewed token is used by the next open,
  // and never reopens a stream that runs.
  const mirrorKey = m && m.url && mirrorGl === "ready" ? `${m.url} ${m.session}` : null;
  const admitRef = useRef<string>("");
  admitRef.current = m?.admit ?? "";
  const joinedFor = useRef<string | null>(null);
  // the restart below is a phone action, so it goes only to a phone whose host lists it
  const canRestartRef = useRef(false);
  canRestartRef.current = held?.actions.includes("restart_app") ?? false;
  const [retry, setRetry] = useState(0);
  // The coordinator takes one action a second from a phone's holder: the page spaces its own,
  // so the restart that joins the mirror is not refused after a click or a quick reopen.
  const nextActionAt = useRef(0);
  const actPhone = useMemo(
    () => (action: string, claim: string) => {
      const t = localNow();
      const at = Math.max(t, nextActionAt.current);
      nextActionAt.current = at + 1100;
      const send = () => client.act("phone_action", { action, claim });
      if (at > t) setTimeout(send, at - t);
      else send();
    },
    [client],
  );
  useEffect(() => {
    let retryTimer: ReturnType<typeof setTimeout> | null = null;
    onMirror.current = (x) => {
      if (x.type === "ready") setMirrorGl("ready");
      else if (x.type === "unavailable") setMirrorGl("unavailable");
      else if (mirrorKey === null) return;
      else if (x.type === "stats") setMirrorStats(x);
      else if (x.type === "joined") {
        setMirrorNote(null);
        // A join with the GL state draws every process as it runs. Without one (an emulator
        // that refused it) the mirror starts with the app: restart it into the copy, once per
        // borrow and stream. A host that does not list restart_app gets no restart, and the
        // mirror draws only what the app creates from then on (the readout says so).
        if (!x.snapshot && canRestartRef.current && joinedFor.current !== `${mirrorKey} ${retry}`) {
          joinedFor.current = `${mirrorKey} ${retry}`;
          actPhone("restart_app", m!.session);
        }
      } else if (x.type === "closed") {
        setMirrorNote(x.reason ? `closed: ${x.reason}` : "closed");
        // one rejoin every 10 s at most
        retryTimer ??= setTimeout(() => setRetry((r) => r + 1), 10_000);
      }
    };
    const w = mirrorWorker.current;
    if (!w) return;
    if (mirrorKey === null || !m) {
      w.postMessage({ type: "close" } satisfies MirrorIn);
      setMirrorStats(null);
      // a stream opened again starts a fresh replay, which joins with the app's next start
      joinedFor.current = null;
      return;
    }
    setMirrorNote("joining");
    // without a direct token (a fleet with no admission keys) the streamer refuses the mirror, and the page says why
    w.postMessage({ type: "open", url: m.url!, admit: admitRef.current } satisfies MirrorIn);
    return () => {
      if (retryTimer) clearTimeout(retryTimer);
    };
    // m is read through mirrorKey
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [mirrorKey, retry, client, actPhone]);

  // The frame worker gets the canvas once, then plans.
  useEffect(() => {
    const c = canvasRef.current;
    if (!c || !canDecode || viewport.w === 0) return;
    client.attachCanvas(c, viewport.w, viewport.h, dpr);
  }, [client, canDecode, viewport.w, viewport.h, dpr]);
  useEffect(() => {
    client.resize(viewport.w, viewport.h, dpr);
  }, [client, viewport.w, viewport.h, dpr]);
  useEffect(() => {
    client.plan(view.plan, { background: "#000000", dimAlpha: 0.5, fadeInMs: 280 });
  }, [client, view.plan]);

  // Test hook, only with ?debug=1.
  useEffect(() => {
    if (new URLSearchParams(window.location.search).get("debug") === "1") {
      window.__phones = { client, view: () => viewRef.current!, mirror: () => mirrorStatsRef.current };
    }
  }, [client]);

  // ---- taps on the held phone's screen ----------------------------------------------

  // The coordinator takes one tap every TAP_INTERVAL_MS from a holder: a quicker click is
  // dropped here rather than refused there, which would put its refusal on screen.
  const nextTapAt = useRef(0);
  const onTap = (target: TapTarget, e: React.MouseEvent<HTMLDivElement>) => {
    const taps = viewRef.current?.taps;
    if (!taps || taps.session === null) return;
    const p = tapPoint(target, e.clientX, e.clientY);
    if (p === null) return;
    const t = localNow();
    if (t < nextTapAt.current) return;
    nextTapAt.current = t + TAP_INTERVAL_MS + 10;
    client.act("phone_action", { action: TAP, x: p.x, y: p.y, claim: taps.session });
  };

  // A click on the screen of an opened phone this viewer does not hold sends nothing: the
  // line under the screen says why, and the click points at it and at the take-over button.
  // The mark belongs to the line it was made on (core/phones.ts, `tapAsked`): it is gone as
  // soon as the line says something else or the phone stops being takeable, and the button's
  // outline goes when focus leaves the button.
  const takeRef = useRef<HTMLButtonElement | null>(null);
  const [asked, setAsked] = useState<TapAsk | null>(null);
  const [takeMarked, setTakeMarked] = useState(false);
  const onLockedTap = () => {
    const taps = viewRef.current?.taps;
    if (!taps?.locked) return;
    setAsked((a) => askTap(a, taps));
    setTakeMarked(taps.locked.takeable);
    if (taps.locked.takeable) takeRef.current?.focus();
  };
  const askedHere = tapAsked(asked, view.taps);
  // a mark whose state is over does not come back when that state does
  useEffect(() => {
    if (asked !== null && askedHere === 0) {
      setAsked(null);
      setTakeMarked(false);
    }
  }, [asked, askedHere]);

  // ---- opening a phone -------------------------------------------------------------

  const panelOpen = view.panel !== null;
  const open = (id: string) => {
    returnTo.current = id;
    setOpenId(id);
  };
  const close = () => {
    setOpenId(null);
    const id = returnTo.current;
    returnTo.current = null;
    requestAnimationFrame(() => (id ? cardButtons.current.get(id) : null)?.focus());
  };
  useEffect(() => {
    if (panelOpen) backRef.current?.focus();
  }, [panelOpen]);
  useEffect(() => {
    if (!panelOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setOpenId(null);
        const id = returnTo.current;
        returnTo.current = null;
        requestAnimationFrame(() => (id ? cardButtons.current.get(id) : null)?.focus());
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [panelOpen]);

  const zoomPending = state.pending.some((p) => p.intent.name === "phones_zoom");
  const needsVerifyPrompt = view.verify.prompt;
  const sheetTop = stage ? Math.round(stage.y + stage.h * 0.5 + 8) : 0;
  const openedSlot = openId === null ? null : (phones?.tiles.find((t) => t.id === openId)?.slot ?? null);

  return (
    <>
      <canvas ref={canvasRef} className={`frames${painted ? " painted" : ""}`} aria-hidden="true" />
      <main className="phones-page" data-testid="phones" data-progress={view.layout?.eased.toFixed(3) ?? ""}>
        <header className="top-bar">
          <ModeSwitch current="phones" showStarts={showStarts} />
          <div className="actions">
            {!panelOpen ? (
              <button
                type="button"
                className="btn quiet"
                disabled={view.zoom.disabled || zoomPending}
                aria-pressed={view.zoom.out}
                onClick={() => client.act("phones_zoom", { out: !view.zoom.out })}
                data-testid="phones-zoom"
              >
                {view.zoom.label}
              </button>
            ) : null}
          </div>
        </header>
        <MachineLine client={client} mode="phones" />
        {/* in the page's flow, under the top bar: on a phone the top bar wraps, and a fixed card covered the mode tabs */}
        {view.banner ? (
          <p className="phones-banner" role="status" data-testid="phones-banner">
            {view.banner}
          </p>
        ) : null}
        <div ref={stageRef} className="phones-stage" data-testid="phones-stage" />
        {view.sleep ? (
          <div className="phones-sleep">
            <WakeCard sleep={view.sleep} onWake={() => void client.act("wake")} />
          </div>
        ) : null}
        <footer className="page-foot">
          <PageCaption title={view.title} landing={view.landing} />
        </footer>
      </main>
      {view.noVideo ? <NoVideoCard noVideo={view.noVideo} onTake={() => client.takeSeat()} /> : null}
      {view.empty ? (
        <p className="phones-empty" role="status" data-testid="phones-empty">
          {view.empty}
        </p>
      ) : null}
      <div className="phones-layer">
        {view.cards.map((c) => (
          <Bezel key={c.id} card={c} />
        ))}
        {view.cards.map((c) =>
          c.note && c.box ? (
            <p key={c.id} className="phone-dark" style={at(c.box)} data-testid={`phone-note-${c.id}`}>
              {c.note}
            </p>
          ) : null,
        )}
        {!panelOpen
          ? view.cards.map((c) =>
              c.bezel ? (
                <button
                  key={c.id}
                  ref={(el) => {
                    if (el) cardButtons.current.set(c.id, el);
                    else cardButtons.current.delete(c.id);
                  }}
                  type="button"
                  className="phone-hit"
                  style={at(c.bezel)}
                  aria-label={c.ariaLabel}
                  title={c.title}
                  data-testid={`phone-hit-${c.id}`}
                  onClick={() => open(c.id)}
                />
              ) : null,
            )
          : null}
        {view.cards.map((c) =>
          c.labelBox && c.bezelOpacity > 0.001 ? (
            <div key={c.id} className="phone-label" style={{ ...at(c.labelBox), opacity: c.bezelOpacity }} data-testid={`phone-label-${c.id}`}>
              <PhoneLine label={c.label} />
              {view.taps?.tileId === c.id && view.taps.note ? (
                <span key={askedHere} className={`tap-note${askedHere > 0 ? " asked" : ""}`} data-testid="phone-tap-note">
                  {view.taps.note}
                </span>
              ) : null}
            </div>
          ) : null,
        )}
      </div>
      <div ref={mirrorHostRef} className="phone-mirror" data-testid="phone-mirror" style={m ? ({ position: "fixed", ...at(m.box), "--mirror-h": `${m.canvasHeight}px` } as CSSProperties) : { display: "none" }} />
      {/* above the video and the mirror: a click on the screen is a tap on the phone */}
      <div className="phone-taps">
        {view.taps?.targets.map((t) => (
          <div key={t.name} className="phone-tap" style={at(t.box)} aria-hidden="true" data-testid={`phone-tap-${t.name}`} onClick={(e) => onTap(t, e)} />
        ))}
        {view.taps?.locked ? <div className="phone-tap locked" style={at(view.taps.locked.box)} aria-hidden="true" data-testid="phone-tap-locked" onClick={onLockedTap} /> : null}
      </div>
      {view.panel ? (
        <PanelView panel={view.panel} narrow={narrow} top={sheetTop} client={client} slot={openedSlot} onBack={close} backRef={backRef} onView={setTakeover} onAction={actPhone} takeRef={takeRef} takeAsked={askedHere > 0 && takeMarked} onTakeBlur={() => setTakeMarked(false)} />
      ) : null}
      {needsVerifyPrompt ? (
        <div className="verify-pop" role="dialog" aria-label={view.verify.title}>
          <VerifyCard client={client} verify={view.verify} />
        </div>
      ) : null}
      {view.notice ? (
        <p className="phones-notice" role="alert" data-testid="phone-notice">
          {view.notice}
        </p>
      ) : null}
    </>
  );
}
