"use client";

// Starts mode (`?mode=starts`): 40x25 Solari split-flap board driven by verified
// microVM launches (`START -> READY -> PING -> PONG -> teardown`), stateful SHA-256
// snapshot-restore lineages (`Remember`), and delta-driven split-flap images/animations (`Show`).

import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import {
  FLAP_PALETTE,
  SHOW_SCENES,
  type StartsHudSnapshot,
  type StartsSubMode,
} from "../../core/index.ts";
import { ModeSwitch } from "./ModeSwitch.tsx";
import { useMedia } from "./hooks.ts";
import { startsAuditUrl, StartsClient } from "./starts-client.ts";
import { SplitFlapBoardRenderer } from "./starts-gl.ts";
import { StartsAudioEngine } from "./starts-audio.ts";
import "./starts.css";

declare global {
  interface Window {
    __starts?: {
      client: StartsClient;
      hud: () => StartsHudSnapshot;
      backend: () => string;
    };
  }
}

function fmtMs(v: number | null): string {
  return v === null ? "—" : `${v.toFixed(1)} ms`;
}

function fmtUs(v: number | null): string {
  return v === null ? "—" : v >= 1000 ? `${(v / 1000).toFixed(2)} ms` : `${Math.round(v)} us`;
}

export function Starts({ coordUrl, directUrl, showStarts = true }: { coordUrl: string; directUrl: string | null; showStarts?: boolean }) {
  const client = useMemo(() => new StartsClient(coordUrl, directUrl), [coordUrl, directUrl]);
  const hud = useSyncExternalStore(client.subscribeHud, client.getHud, client.getHud);
  const portrait = useMedia("(max-width: 640px) and (orientation: portrait)");
  const reducedMotion = useMedia("(prefers-reduced-motion: reduce)");

  const [soundOn, setSoundOn] = useState(false);
  const [selectedColorIdx, setSelectedColorIdx] = useState(1);
  const [btOffsetMs, setBtOffsetMs] = useState(0);
  const [copiedJson, setCopiedJson] = useState(false);

  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const rendererRef = useRef<SplitFlapBoardRenderer | null>(null);
  const audioRef = useRef<StartsAudioEngine | null>(null);
  const paintingRef = useRef(false);
  const lastPaintedTileRef = useRef<number | null>(null);

  useEffect(() => {
    document.title = "Starts — Solari VM Board";
  }, []);

  useEffect(() => {
    client.start();
    const audio = new StartsAudioEngine(() => client.playoutCoordNowMs() - client.state.playoutDelayMs);
    audioRef.current = audio;

    if (new URLSearchParams(window.location.search).get("debug") === "1") {
      window.__starts = {
        client,
        hud: () => client.getHud(),
        backend: () => rendererRef.current?.backend ?? "none",
      };
    }

    const hudTick = setInterval(() => client.emitHud(), 150);
    return () => {
      clearInterval(hudTick);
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
      renderer.resize(rect.width, rect.height, window.devicePixelRatio || 1, portrait);
    };
    resize();
    const ro = new ResizeObserver(resize);
    ro.observe(canvas);

    let raf = 0;
    const loop = () => {
      const flips = client.stepFrame();
      if (flips > 0) {
        audioRef.current?.triggerFlips(flips);
      }
      renderer.render(client.state, client.playoutCoordNowMs(), reducedMotion);
      raf = window.requestAnimationFrame(loop);
    };
    raf = window.requestAnimationFrame(loop);

    return () => {
      window.cancelAnimationFrame(raf);
      ro.disconnect();
      renderer.destroy();
      rendererRef.current = null;
    };
  }, [client, portrait, reducedMotion]);

  // Keep holiday music synced to Show + Audio Sync state when sound is enabled.
  useEffect(() => {
    const audio = audioRef.current;
    if (!audio) return;
    const scene = SHOW_SCENES[hud.sceneId] ?? SHOW_SCENES[0]!;
    const wantMusic = soundOn && hud.mode === "show" && hud.audioSyncActive && scene.hasMusic;
    audio.btOffsetMs = btOffsetMs;
    void audio.setEnabled(soundOn, wantMusic);
  }, [soundOn, hud.mode, hud.sceneId, hud.audioSyncActive, btOffsetMs]);

  const activeColor = FLAP_PALETTE[selectedColorIdx] ?? FLAP_PALETTE[0]!;

  const handleTileAction = useCallback(
    (clientX: number, clientY: number, isDrag: boolean) => {
      const tile = rendererRef.current?.tileAt(clientX, clientY);
      if (tile === null || tile === undefined) return;
      if (hud.mode === "show" && hud.sceneId === 4) {
        if (lastPaintedTileRef.current === tile) return;
        lastPaintedTileRef.current = tile;
        client.sendInjectColor(activeColor.r, activeColor.g, activeColor.b, tile, 32);
        return;
      }
      if (isDrag) return;
      if (hud.mode === "remember" && client.state.lineages.has(tile)) {
        client.sendInjectColor(activeColor.r, activeColor.g, activeColor.b, tile, 32);
      }
      client.selectTile(tile);
    },
    [activeColor, client, hud.mode, hud.sceneId],
  );

  const onModeChange = (m: StartsSubMode) => {
    client.sendMode(m);
  };

  const onSceneChange = (id: number) => {
    client.sendScene(id);
  };

  const onToggleSound = () => {
    setSoundOn((prev) => !prev);
  };

  const onCopyReceipt = () => {
    if (!hud.selectedReceipt) return;
    const payload = JSON.stringify(
      {
        receipt: hud.selectedReceipt,
        lineage: hud.selectedLineage,
      },
      null,
      2,
    );
    void navigator.clipboard?.writeText(payload).catch(() => {});
    setCopiedJson(true);
    setTimeout(() => setCopiedJson(false), 1500);
  };

  const activeScene = SHOW_SCENES[hud.sceneId] ?? SHOW_SCENES[0]!;
  const digestOk = hud.digestsMismatched === 0 && hud.gapCount === 0;
  const auditSec = hud.selectedReceipt
    ? Math.floor(hud.selectedReceipt.tPongUs / 1_000_000)
    : hud.lastSummarySec;

  return (
    <div className="starts-page" data-testid="starts-page">
      <header className="top-bar starts-topbar">
        <ModeSwitch current="starts" showStarts={showStarts} />
        <div className="actions starts-header-controls">
          <div className="starts-seg" role="group" aria-label="Starts demo mode" data-testid="starts-submodes">
            <button
              type="button"
              aria-pressed={hud.mode === "ping"}
              onClick={() => onModeChange("ping")}
              data-testid="starts-mode-ping"
            >
              Ping
            </button>
            <button
              type="button"
              aria-pressed={hud.mode === "remember"}
              onClick={() => onModeChange("remember")}
              data-testid="starts-mode-remember"
            >
              Remember
            </button>
            <button
              type="button"
              aria-pressed={hud.mode === "show"}
              onClick={() => onModeChange("show")}
              data-testid="starts-mode-show"
            >
              Show
            </button>
          </div>
          <button
            type="button"
            className="starts-btn"
            aria-pressed={soundOn}
            onClick={onToggleSound}
            data-testid="starts-sound"
          >
            {soundOn ? "Sound" : "Muted"}
          </button>
        </div>
      </header>

      <main className="starts-main">
        <section className="starts-metrics" aria-label="Verified start metrics">
          <div className="starts-stat">
            <span className="starts-stat-label">Verified Starts / s</span>
            <span className="starts-stat-value accent" data-testid="starts-rate">
              {hud.verifiedPerSec.toLocaleString()}/s
            </span>
            <span className="starts-stat-sub">PING → PONG → teardown</span>
          </div>
          <div className="starts-stat">
            <span className="starts-stat-label">Start → Pong</span>
            <span className="starts-stat-value" data-testid="starts-latency">
              {fmtMs(hud.p50StartToPongMs)}
            </span>
            <span className="starts-stat-sub">p99 {fmtMs(hud.p99StartToPongMs)}</span>
          </div>
          <div className="starts-stat">
            <span className="starts-stat-label">Guest Vsock RTT</span>
            <span className="starts-stat-value" data-testid="starts-pong-rtt">
              {fmtUs(hud.p50PongRttUs)}
            </span>
            <span className="starts-stat-sub">HMAC-SHA256 verified</span>
          </div>
          <div className="starts-stat">
            <span className="starts-stat-label">Playout Buffer</span>
            <span className="starts-stat-value" data-testid="starts-playout">
              {hud.playoutDelayMs} ms
            </span>
            <span className="starts-stat-sub">exact t_pong + D</span>
          </div>
          <div className="starts-stat">
            <span className="starts-stat-label">Session Verified</span>
            <span className="starts-stat-value ok" data-testid="starts-total">
              {hud.totalVerified.toLocaleString()}
            </span>
            <span className="starts-stat-sub">
              {digestOk
                ? `FNV-64 verified (${hud.digestsMatched}s)`
                : `gaps: ${hud.gapCount}, mismatch: ${hud.digestsMismatched}`}
            </span>
          </div>
        </section>

        <div className={`starts-stage-row${hud.selectedReceipt ? " with-inspector" : ""}`}>
          <section className="starts-bezel" aria-label="Solari split-flap board">
            <div className="starts-bezel-bar">
              <span className="starts-bezel-title">
                {hud.mode === "ping"
                  ? "DEPARTURE SWEEP · 40×25 MICROVM BOARD (1,000 CARDS)"
                  : hud.mode === "remember"
                    ? "STATEFUL RESTORE · 6×6 SHA-256 SNAPSHOT LINEAGES"
                    : `SOLARI SHOW · ${activeScene.label.toUpperCase()} (DELTA VM FLIPS)`}
              </span>
              <span>
                {hud.mode === "show" && hud.sceneId === 4
                  ? "Click or drag any card to launch a VM"
                  : "Tap any card to inspect its VM receipt"}
              </span>
            </div>
            <div className={`starts-canvas-wrap${portrait ? " portrait" : ""}`}>
              <canvas
                ref={canvasRef}
                className="starts-canvas"
                data-testid="starts-board"
                onPointerDown={(e) => {
                  paintingRef.current = true;
                  lastPaintedTileRef.current = null;
                  handleTileAction(e.clientX, e.clientY, false);
                }}
                onPointerMove={(e) => {
                  if (!paintingRef.current) return;
                  handleTileAction(e.clientX, e.clientY, true);
                }}
                onPointerUp={() => {
                  paintingRef.current = false;
                  lastPaintedTileRef.current = null;
                }}
                onPointerLeave={() => {
                  paintingRef.current = false;
                  lastPaintedTileRef.current = null;
                }}
              />
            </div>
          </section>

          {hud.selectedReceipt ? (
            <aside className="starts-inspector" data-testid="starts-inspector">
              <div className="starts-inspector-head">
                <strong>
                  Card ({hud.selectedReceipt.col}, {hud.selectedReceipt.row}) · VM #{hud.selectedReceipt.vmSeq}
                </strong>
                <button
                  type="button"
                  className="starts-btn"
                  onClick={() => client.selectTile(null)}
                  data-testid="starts-inspector-close"
                >
                  Close
                </button>
              </div>
              <dl className="starts-kv">
                <dt>Status</dt>
                <dd>{hud.selectedReceipt.verifiedMac ? "PONG MAC VERIFIED" : "UNVERIFIED"}</dd>
                <dt>Host / Store</dt>
                <dd>store-{hud.selectedReceipt.hostIdx + 1}</dd>
                <dt>Clone + Restore</dt>
                <dd>{(hud.selectedReceipt.readyUs / 1000).toFixed(2)} ms</dd>
                <dt>Arm Hold</dt>
                <dd>{(hud.selectedReceipt.armWaitUs / 1000).toFixed(2)} ms</dd>
                <dt>Ping → Pong</dt>
                <dd>{hud.selectedReceipt.pongRttUs} us</dd>
                <dt>Teardown</dt>
                <dd>{(hud.selectedReceipt.teardownUs / 1000).toFixed(2)} ms</dd>
                <dt>Nonce (lo)</dt>
                <dd>0x{hud.selectedReceipt.nonceLoHex}</dd>
                <dt>MAC Tag</dt>
                <dd>0x{hud.selectedReceipt.macTagHex}</dd>
                {hud.selectedLineage ? (
                  <>
                    <dt>Lineage Gen</dt>
                    <dd>g{hud.selectedLineage.gen}</dd>
                    <dt>PID Transition</dt>
                    <dd>
                      {hud.selectedLineage.prevPid} → {hud.selectedLineage.lastPid}
                    </dd>
                    <dt>SHA-256 Chain</dt>
                    <dd>{hud.selectedLineage.chainPrefixHex}…</dd>
                    <dt>Snapshot Save</dt>
                    <dd>{(hud.selectedLineage.snapshotUs / 1000).toFixed(1)} ms</dd>
                    <dt>Disk fsync</dt>
                    <dd>{hud.selectedReceipt.diskVerified ? "VERIFIED" : "RAM only"}</dd>
                  </>
                ) : null}
              </dl>
              <p className="starts-note">
                HMAC-SHA256 proves the guest process ran inside the microVM and observed the
                coordinator&apos;s fresh nonce.
              </p>
              <div className="starts-control-row">
                <button type="button" className="starts-btn" onClick={onCopyReceipt}>
                  {copiedJson ? "Copied JSON" : "Copy Receipt JSON"}
                </button>
                {auditSec !== null ? (
                  <a
                    className="starts-btn"
                    href={startsAuditUrl(client.auditBaseCoordUrl, auditSec)}
                    target="_blank"
                    rel="noreferrer"
                  >
                    Audit NDJSON
                  </a>
                ) : null}
              </div>
            </aside>
          ) : null}
        </div>

        <section className="starts-controls-panel" aria-label="Mode controls">
          {hud.mode === "ping" ? (
            <>
              <div className="starts-control-row">
                <strong style={{ fontSize: 13 }}>Rolling Phase Waterfall</strong>
                <span className="starts-note">
                  Blue: clone+restore · Purple: arm · Gold: ping→pong · Green: teardown
                </span>
              </div>
              <div className="starts-waterfall" data-testid="starts-waterfall">
                {hud.waterfall.slice(-10).reverse().map((r) => {
                  const maxUs = Math.max(120_000, r.totalUs);
                  return (
                    <div
                      key={r.vmSeq}
                      className="starts-wf-row"
                      onClick={() => client.selectTile(r.tile)}
                    >
                      <span>#{r.vmSeq}</span>
                      <div className="starts-wf-track">
                        <div className="starts-wf-ready" style={{ width: `${(r.readyUs / maxUs) * 100}%` }} />
                        <div className="starts-wf-arm" style={{ width: `${(r.armWaitUs / maxUs) * 100}%` }} />
                        <div className="starts-wf-pong" style={{ width: `${Math.max(1, (r.pongRttUs / maxUs) * 100)}%` }} />
                        <div className="starts-wf-gone" style={{ width: `${(r.teardownUs / maxUs) * 100}%` }} />
                      </div>
                      <span>{(r.startToPongUs / 1000).toFixed(1)} ms</span>
                    </div>
                  );
                })}
              </div>
            </>
          ) : null}

          {hud.mode === "remember" ? (
            <>
              <div className="starts-control-row">
                <strong style={{ fontSize: 13 }}>Inject Color Into Next Generation</strong>
                <div className="starts-palette" role="group" aria-label="Color palette">
                  {FLAP_PALETTE.map((c, idx) => (
                    <button
                      key={c.hex}
                      type="button"
                      className="starts-swatch"
                      style={{ background: c.hex }}
                      title={c.name}
                      aria-label={c.name}
                      aria-pressed={selectedColorIdx === idx}
                      onClick={() => {
                        setSelectedColorIdx(idx);
                        client.sendInjectColor(c.r, c.g, c.b);
                      }}
                      data-testid={`starts-color-${idx}`}
                    />
                  ))}
                </div>
                <button
                  type="button"
                  className="starts-btn"
                  aria-pressed={hud.ramDiskMode}
                  onClick={() => client.sendRamDisk(!hud.ramDiskMode)}
                  data-testid="starts-ram-disk"
                >
                  {hud.ramDiskMode ? "Durability: RAM + Disk fsync" : "Durability: RAM only"}
                </button>
              </div>
              <p className="starts-note">
                Each active card runs RESTORE(gen N) → GET(nonce) → SET(gen N+1) → SNAPSHOT --stop →
                destroy. Cards stay empty outlines until GET verifies the restored color and SHA-256
                chain from the new VM PID.
              </p>
            </>
          ) : null}

          {hud.mode === "show" ? (
            <>
              <div className="starts-control-row">
                <div className="starts-seg" role="group" aria-label="Show scene" data-testid="starts-scenes">
                  {SHOW_SCENES.map((s) => (
                    <button
                      key={s.key}
                      type="button"
                      aria-pressed={hud.sceneId === s.id}
                      onClick={() => onSceneChange(s.id)}
                      data-testid={`starts-scene-${s.key}`}
                    >
                      {s.label}
                    </button>
                  ))}
                </div>

                {activeScene.hasMusic ? (
                  <>
                    <button
                      type="button"
                      className="starts-btn"
                      aria-pressed={hud.audioSyncActive}
                      onClick={() => client.sendAudioSync(!hud.audioSyncActive)}
                      data-testid="starts-music-sync"
                    >
                      {hud.audioSyncActive ? "Beat Arm: On" : "Beat Arm: Off"}
                    </button>
                    {hud.audioSyncActive ? (
                      <span className="starts-stat-sub" data-testid="starts-beat-err">
                        Beat err p50 {fmtUs(hud.beatErrP50Us)} · p99 {fmtUs(hud.beatErrP99Us)}
                      </span>
                    ) : null}
                    <label className="starts-slider-wrap">
                      BT Sync {btOffsetMs >= 0 ? `+${btOffsetMs}` : btOffsetMs} ms
                      <input
                        type="range"
                        min={-300}
                        max={300}
                        step={10}
                        value={btOffsetMs}
                        onChange={(e) => setBtOffsetMs(Number(e.target.value))}
                      />
                    </label>
                  </>
                ) : null}
              </div>

              {hud.sceneId === 4 ? (
                <div className="starts-control-row">
                  <span style={{ fontSize: 12, color: "#9ba6bc" }}>Brush:</span>
                  <div className="starts-palette" role="group" aria-label="Paint color">
                    {FLAP_PALETTE.map((c, idx) => (
                      <button
                        key={c.hex}
                        type="button"
                        className="starts-swatch"
                        style={{ background: c.hex }}
                        title={c.name}
                        aria-label={c.name}
                        aria-pressed={selectedColorIdx === idx}
                        onClick={() => setSelectedColorIdx(idx)}
                      />
                    ))}
                  </div>
                </div>
              ) : (
                <p className="starts-note">{activeScene.description}</p>
              )}
            </>
          ) : null}
        </section>
      </main>
    </div>
  );
}
