"use client";

// Everything drawn over the frames: the line between the halves, each half's
// tag, dark tiles' clocks, glyphs and phases, the race's clocks and result,
// the wake's progress,
// the stats switch's per-tile lines, the seams and the hovered tile's outline
// and label, banners and notices.

import type { CSSProperties } from "react";
import type { Glyph, HalfClock, SleepView, TileView, WallView } from "../../core/index.ts";

function accent(color: string): CSSProperties {
  return { ["--accent" as string]: color };
}

/** A restart's progress as a ring of steps, or the mark for what is wrong. */
export function GlyphMark({ g, size }: { g: Glyph; size: number }) {
  const r = 9;
  if (g.kind === "failed") {
    return (
      <svg width={size} height={size} viewBox="0 0 24 24" aria-hidden="true" className="glyph failed">
        <circle cx="12" cy="12" r={r} fill="none" stroke="currentColor" strokeWidth="2" />
        <path d="M12 7v6M12 16.5v.5" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" />
      </svg>
    );
  }
  if (g.kind === "borrowed") {
    return (
      <svg width={size} height={size} viewBox="0 0 24 24" aria-hidden="true" className="glyph borrowed">
        <circle cx="12" cy="8" r="3.5" fill="none" stroke="currentColor" strokeWidth="2" />
        <path d="M5 20c1-4 4-6 7-6s6 2 7 6" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" />
      </svg>
    );
  }
  if (g.kind === "capacity" || g.kind === "empty") {
    return (
      <svg width={size} height={size} viewBox="0 0 24 24" aria-hidden="true" className="glyph empty">
        <circle cx="12" cy="12" r={r} fill="none" stroke="currentColor" strokeWidth="2" strokeDasharray="3 3" />
      </svg>
    );
  }
  // Progress: one arc per step, the finished ones filled in.
  const gap = 0.18;
  const arcs = [];
  for (let i = 0; i < g.steps; i++) {
    const a0 = (i / g.steps) * Math.PI * 2 - Math.PI / 2 + gap / 2;
    const a1 = ((i + 1) / g.steps) * Math.PI * 2 - Math.PI / 2 - gap / 2;
    const p = (a: number) => `${(12 + r * Math.cos(a)).toFixed(2)} ${(12 + r * Math.sin(a)).toFixed(2)}`;
    arcs.push(
      <path
        key={i}
        d={`M ${p(a0)} A ${r} ${r} 0 0 1 ${p(a1)}`}
        fill="none"
        stroke="currentColor"
        strokeWidth={i < g.done ? 3 : 1.5}
        opacity={i < g.done ? 1 : 0.45}
      />,
    );
  }
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" aria-hidden="true" className="glyph progress" data-done={g.done} data-steps={g.steps}>
      {arcs}
    </svg>
  );
}

function DarkTile({ t }: { t: TileView }) {
  const b = t.box!;
  // The glyph and phase go in the band of the tile no control over the image covers.
  const c = t.content;
  const big = c !== null && c.h >= 64 && c.w >= 110;
  const size = c === null ? 0 : Math.max(14, Math.min(34, c.h / (t.clock ? 5 : 3.2)));
  return (
    <div
      className={`dark-tile${t.hatch ? " hatched" : ""} ${t.glyph.kind}`}
      data-testid={`dark-${t.id}`}
      data-kind={t.glyph.kind}
      style={{ ...accent(t.accent), left: b.x, top: b.y, width: b.w, height: b.h }}
    >
      {c !== null && c.h >= size + 4 ? (
        <div className="content" style={{ top: c.y - b.y, height: c.h }}>
          {t.clock && big ? (
            <span className="clock" data-testid={`clock-${t.id}`} style={{ fontSize: `clamp(18px, ${Math.round(c.h / 5)}px, 56px)` }}>
              {t.clock}
            </span>
          ) : null}
          <GlyphMark g={t.glyph} size={size} />
          {big ? (
            <span className="phase plate" data-testid={`phase-${t.id}`}>
              {t.phase}
              {t.detail ? <span className="detail">{t.detail}</span> : null}
            </span>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

/** One half's big clock: on the image (absolute), or in the phone's strip under it. */
export function HalfClockView({ c, style }: { c: HalfClock; style?: CSSProperties }) {
  return (
    <div className={`half-clock ${c.half} ${c.state}${style ? " on-image" : ""}`} data-testid={`race-clock-${c.half}`} data-state={c.state} style={style}>
      <span className="value" data-testid={`race-value-${c.half}`}>
        {c.value}
      </span>
      <span className="sub" data-testid={`race-sub-${c.half}`}>
        {c.sub}
      </span>
      {c.hatch ? (
        <span className="hatch-line" data-testid={`race-hatch-${c.half}`}>
          {c.hatch}
        </span>
      ) : null}
      {c.steps.length > 0 ? (
        <span className="steps" data-testid={`race-steps-${c.half}`}>
          {c.steps.map((st, i) => (
            <span key={st.label} className={st.state}>
              {i > 0 ? <span className="arrow" aria-hidden="true">→</span> : null}
              {st.label}
            </span>
          ))}
        </span>
      ) : null}
    </div>
  );
}

/**
 * Asleep or waking, in one lower third: on the image, or under it on an upright phone (and in
 * phones mode). Asleep, its Wake button sends `wake`.
 */
export function WakeCard({ sleep, style, onWake }: { sleep: SleepView; style?: CSSProperties; onWake: () => void }) {
  return (
    <div className={`lower-third ${sleep.state}${style ? " on-image" : ""}`} data-testid="sleep-card" style={style} role="status">
      <span className="title">
        {sleep.title}
        {sleep.clock ? (
          <span className="clock" data-testid="wake-clock">
            {sleep.clock}
          </span>
        ) : null}
      </span>
      {sleep.state === "asleep" ? <span className="line">{sleep.line}</span> : null}
      {sleep.wake ? (
        <button type="button" className="btn primary wake" disabled={sleep.wake.disabled} onClick={onWake} data-testid="wake">
          {sleep.wake.label}
        </button>
      ) : null}
      {sleep.steps.length > 0 ? (
        <ol className="dots" data-testid="wake-steps">
          {sleep.steps.map((st) => (
            <li key={st.phase} className={st.state} data-testid={`wake-${st.phase}`} data-state={st.state}>
              <span className="mark" aria-hidden="true" />
              <span className="label">{st.label}</span>
              {st.value ? <span className="v">{st.value}</span> : null}
            </li>
          ))}
        </ol>
      ) : null}
    </div>
  );
}

/** What the whole page has to say: over the image, or under it on an upright phone, where the waking card is. */
export function Banners({ view }: { view: WallView }) {
  return view.banners.length > 0 ? (
    <div className="banners" role="status">
      {view.banners.map((b) => (
        <div key={b.kind} className={`banner ${b.kind}`} data-testid={`banner-${b.kind}`}>
          {b.text}
        </div>
      ))}
    </div>
  ) : null;
}

export function Overlays({ view, phone, covered, onWake }: { view: WallView; phone: boolean; covered: boolean; onWake: () => void }) {
  const L = view.layout;
  const showMosaic = L !== null && view.focus === null && view.own === null;
  const img = L?.image;
  const seams = view.seams;
  const statsOn = view.play?.stats.on ?? false;
  return (
    <div className="layer" data-testid="overlays">
      {showMosaic && img ? (
        <>
          {L.halfLineX !== null ? (
            <div className="lines" aria-hidden="true">
              <div className="half-line" data-testid="half-line" style={{ left: L.halfLineX - 1, top: img.y, height: img.h }} />
            </div>
          ) : null}
          {view.labels.empty ? (
            <span
              className={`empty-side plate ${view.labels.empty.half}`}
              data-testid={`empty-${view.labels.empty.half}`}
              data-avoid=""
              style={view.labels.empty.align === "right" ? { right: `calc(100vw - ${view.labels.empty.x}px)`, top: view.labels.empty.y } : { left: view.labels.empty.x, top: view.labels.empty.y }}
            >
              {view.labels.empty.text}
            </span>
          ) : null}
          <div className="lines">{view.tiles.map((t) => (t.dark && t.box ? <DarkTile key={t.id} t={t} /> : null))}</div>
          {view.tiles.map((t) =>
            t.chip && t.box ? (
              <div
                key={`relit-${t.id}`}
                className={`relit ${t.half}${t.chip.fresh ? " fresh" : ""}`}
                style={{ left: t.box.x, top: t.box.y, width: t.box.w, height: t.box.h }}
                data-testid={`relit-${t.id}`}
              >
                {t.box.w >= 56 && t.box.h >= 28 ? (
                  <span className="chip" data-testid={`chip-${t.id}`}>
                    {t.chip.text}
                  </span>
                ) : null}
              </div>
            ) : null,
          )}
          {phone ? null : view.race?.clocks.map((c) => <HalfClockView key={c.half} c={c} style={{ left: c.x, top: c.y, maxWidth: c.bounded ? Math.ceil(c.width) : undefined, ["--clock-size" as string]: `${Math.round(c.size)}px` }} />)}
          {view.race?.end && !phone ? (
            <div className="end-card" data-testid="end-card" style={{ left: img.x + img.w / 2, top: img.y + img.h * 0.68 }}>
              {view.race.end}
            </div>
          ) : null}
          {statsOn
            ? view.tiles.map((t) =>
                t.box ? (
                  <div key={`s-${t.id}`}>
                    <div className="tile-frame" style={{ left: t.box.x, top: t.box.y, width: t.box.w, height: t.box.h }} />
                    <div className="tile-stats" data-testid={`stats-${t.id}`} style={{ left: t.box.x, top: t.box.y, maxWidth: t.box.w - 8 }}>
                      {t.stats.map((line, i) => (
                        <div key={i} className={i === t.stats.length - 1 ? "kind" : undefined} style={i === t.stats.length - 1 ? { color: t.accent } : undefined}>
                          {line}
                        </div>
                      ))}
                    </div>
                  </div>
                ) : null,
              )
            : null}
          <div className="lines">
            <svg className={`seams${seams.visible ? " on" : ""}`} data-testid="seams" data-visible={seams.visible ? "1" : "0"} aria-hidden="true">
              {seams.segments.map((s, i) => (
                <line key={i} x1={s.x0} y1={s.y0} x2={s.x1} y2={s.y1} stroke="rgba(255,255,255,0.25)" strokeWidth={seams.lineWidth} shapeRendering="crispEdges" />
              ))}
            </svg>
            {seams.outline ? (
              <div
                className="hover-outline"
                data-testid="hover-outline"
                data-tile={seams.label?.id}
                style={{ ...accent(seams.outline.color), left: seams.outline.box.x, top: seams.outline.box.y, width: seams.outline.box.w, height: seams.outline.box.h }}
              />
            ) : null}
          </div>
          {view.labels.sides.map((l) => (
            <span
              key={l.half}
              data-avoid=""
              className={`side-tag ${l.half}`}
              data-testid={`side-${l.half}`}
              style={l.align === "right" ? { right: `calc(100vw - ${l.x}px)`, top: l.y } : { left: l.x, top: l.y }}
            >
              <b>{l.tag}</b>
              {l.text ? ` · ${l.text}` : null}
            </span>
          ))}
          {seams.label ? (
            <div className="hover-label" data-testid="hover-label" style={{ ...accent(seams.label.accent), left: seams.label.x, top: seams.label.y }}>
              <span className="row1">
                <span className="id">{seams.label.id}</span>
                <span className="tag">{seams.label.kind}</span>
              </span>
              <span className="gpu">{seams.label.gpu}</span>
              <span className="host">{seams.label.host}</span>
              <span className="last">{seams.label.last}</span>
            </div>
          ) : null}
          {view.play?.light.on ? (
            <span className="light-hint plate" style={{ left: img.x + img.w / 2, top: img.y + img.h - 48 }}>
              {view.play.light.label}
            </span>
          ) : null}
          {statsOn ? (
            <span className="stats-note plate" data-testid="bandwidth" style={{ left: img.x + 12, top: img.y + img.h - 40 }}>
              {view.bandwidth}
            </span>
          ) : null}
          {statsOn && view.wallRate !== "" ? (
            <span className="stats-note plate" data-testid="wall-rate" style={{ left: img.x + 12, top: img.y + img.h - 68 }}>
              {view.wallRate}
            </span>
          ) : null}
        </>
      ) : null}
      {view.sleep && img && !phone ? <WakeCard sleep={view.sleep} style={{ left: img.x + img.w / 2, top: img.y + img.h * 0.74 }} onWake={onWake} /> : null}
      {phone && !covered ? null : <Banners view={view} />}
      {view.notices.length > 0 ? (
        <div className="notices" role="status">
          {view.notices.map((n) => (
            <div key={n.key} className="notice">
              {n.text}
            </div>
          ))}
        </div>
      ) : null}
    </div>
  );
}
