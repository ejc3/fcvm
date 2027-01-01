"use client";

// Pages mode (`?mode=pages`, "One VM per page"): a tile per page per side with its latest
// screenshot, the centre's live comparison, the overlay and transforms, each half's Setup list,
// and the one recorded table. It draws the view model core/pages.ts computes; every word on it
// comes from core/pages-text.ts. Elements marked data-pt hold one of those strings each (the e2e
// suite checks them); data-data marks a value shown as it came, data-shared a card every mode
// shares.

import { useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type CSSProperties, type FormEvent } from "react";
import { pagesText, pagesView, type CurveSideView, type HalfView, type MarkView, type PageTileView, type PagesView, type Pair } from "../../core/index.ts";
import { WallClient } from "./wall-client.ts";
import { NoVideoCard } from "./NoVideoCard.tsx";
import { PagesClient } from "./pages-client.ts";
import { VerifyCard } from "./Turnstile.tsx";
import { ModeSwitch } from "./ModeSwitch.tsx";
import { MachineLine } from "./Machine.tsx";
import { WakeCard } from "./Overlays.tsx";
import { useMedia } from "./hooks.ts";
import "./pages.css";

const localNow = () => performance.timeOrigin + performance.now();
/** The view's clock: tile clocks, the strip and the overlay's seconds move with it. */
const TICK_MS = 250;

declare global {
  interface Window {
    /** With ?debug=1 the pages page exposes its clients and its view. */
    __pages?: { client: WallClient; frames: PagesClient; view: () => PagesView };
  }
}

function Strip({ marks, side }: { marks: MarkView[]; side: string }) {
  const lane = (l: number) => 1 + l * 4;
  return (
    <svg className="pg-strip" viewBox="0 0 100 14" preserveAspectRatio="none" aria-hidden="true">
      {marks.map((m, i) =>
        m.kind === "skipped" ? (
          <rect key={i} className="skipped" x={m.x * 100 - 0.3} y={9} width={0.6} height={4} />
        ) : m.kind === "failed" ? (
          <g key={i} className="failed">
            <line x1={(m.x + m.w) * 100 - 1} y1={1} x2={(m.x + m.w) * 100 + 1} y2={13} />
            <line x1={(m.x + m.w) * 100 + 1} y1={1} x2={(m.x + m.w) * 100 - 1} y2={13} />
          </g>
        ) : (
          <g key={i} className="ok">
            <rect x={m.x * 100} y={lane(m.lane)} width={Math.max(0.4, m.w * 100 - 0.3)} height={3} />
            {side === "fcvm" && m.restore !== 0 ? <rect className="peg" x={m.x * 100} y={0} width={m.restore === null ? 0.6 : Math.max(0.4, m.restore * 100)} height={14} /> : null}
          </g>
        ),
      )}
    </svg>
  );
}

/** A page's name with a line break allowed after each dot and dash, so it wraps between its parts. */
function breakable(name: string) {
  return name.split(/(?<=[.-])/).map((part, i) => (
    <span key={i}>
      {part}
      <wbr />
    </span>
  ));
}

function Tile({ t, onZoom }: { t: PageTileView; onZoom: (key: string) => void }) {
  return (
    <article className="pg-tile" data-testid="pg-tile" data-side={t.side} data-page={t.page} data-status={t.status ?? ""} style={{ ["--c" as string]: `var(--${t.side})` }}>
      <div className="pg-tile-head">
        <a className="pg-name" href={t.url} target="_blank" rel="noopener noreferrer" aria-label={t.aria} title={t.page} data-pt="">
          {breakable(t.name)}
        </a>
      </div>
      <div className={`pg-shot${t.dim ? " dim" : ""}`}>
        {t.img ? <img src={t.img} alt="" data-testid="pg-img" /> : null}
        {t.time ? (
          <span className={`pg-time${t.filled ? " filled" : ""}`} data-testid="pg-ms" data-pt="">
            {t.time}
          </span>
        ) : null}
        {t.rendering ? (
          <span className="pg-rendering" data-testid="pg-rendering" data-pt="">
            {t.rendering}
          </span>
        ) : null}
        {t.status ? (
          <div className="pg-status" data-testid="pg-status" role="status">
            <span data-pt="">{t.status}</span>
            {t.clock ? (
              <span className="clock" data-pt="">
                {t.clock}
              </span>
            ) : null}
            {t.age ? (
              <span className="age" data-pt="">
                {t.age}
              </span>
            ) : null}
          </div>
        ) : null}
        <button type="button" className="pg-open" aria-haspopup="dialog" aria-label={t.zoom.aria} onClick={(e) => {
          // Safari does not focus a button that is clicked, and the zoom gives the focus back to what had it.
          e.currentTarget.focus({ preventScroll: true });
          onZoom(t.key);
        }} data-testid="pg-open" />
      </div>
      <Strip marks={t.marks} side={t.side} />
      <div className="pg-count">
        {t.line.map((x, i) => (
          <span key={i} className={i === 0 ? undefined : x === t.failed ? "failed" : undefined} data-testid={i === 0 ? "pg-count" : "pg-failed-count"} data-pt="">
            {x}
          </span>
        ))}
      </div>
    </article>
  );
}

/**
 * A tile zoomed in on: its picture at full size, following the tile as each new VM draws the page.
 * A native modal dialog: it holds the focus, closes on Escape, and gives the focus back.
 */
function Zoom({ t, onClose }: { t: PageTileView; onClose: () => void }) {
  const ref = useRef<HTMLDialogElement | null>(null);
  const close = useRef<HTMLButtonElement | null>(null);
  const onGround = useRef(false);
  // A layout effect: its cleanup runs while the dialog is still in the document. The focus is moved
  // here and not by `autoFocus`, which React applies before the dialog is modal.
  useLayoutEffect(() => {
    const d = ref.current!;
    const from = document.activeElement;
    d.showModal();
    close.current!.focus({ preventScroll: true });
    return () => {
      d.close();
      if (from instanceof HTMLElement) from.focus({ preventScroll: true });
    };
  }, []);
  return (
    <dialog
      ref={ref}
      className="pg-zoom"
      aria-labelledby="pg-zoom-title"
      data-testid="pg-zoom"
      data-side={t.side}
      style={{ ["--c" as string]: `var(--${t.side})` }}
      onCancel={(e) => {
        e.preventDefault();
        onClose();
      }}
      // A press that begins and ends on the dialog itself is on the ground around the panel; one
      // that began inside (text being selected) and ends out there is not.
      onPointerDown={(e) => {
        onGround.current = e.target === e.currentTarget;
      }}
      onClick={(e) => {
        if (onGround.current && e.target === e.currentTarget) onClose();
      }}
    >
      <div className="pg-zoom-panel">
        <header>
          <h2 id="pg-zoom-title">
            <span className="side" data-pt="">
              {pagesText.SIDE_NAMES[t.side]}
            </span>{" "}
            <a className="pg-zoom-name" href={t.url} target="_blank" rel="noopener noreferrer" aria-label={t.aria} data-pt="">
              {t.name}
            </a>
          </h2>
          <button ref={close} type="button" className="btn" onClick={onClose} data-testid="pg-zoom-close" data-pt="">
            {pagesText.ZOOM_CLOSE}
          </button>
        </header>
        <div className={`pg-shot${t.dim ? " dim" : ""}`}>
          {t.img ? <img src={t.img} alt="" data-testid="pg-zoom-img" /> : null}
          {t.status ? (
            <div className="pg-status" role="status" data-testid="pg-zoom-status">
              <span data-pt="">{t.status}</span>
            </div>
          ) : null}
        </div>
        <Strip marks={t.marks} side={t.side} />
        <dl data-testid="pg-zoom-rows">
          {t.zoom.rows.map((r) => (
            <div key={r.label}>
              <dt data-pt="">{r.label}</dt>
              <dd data-pt="">{r.value}</dd>
            </div>
          ))}
        </dl>
        <p className="pg-zoom-note" data-pt="">
          {t.zoom.note}
        </p>
      </div>
    </dialog>
  );
}

function Half({ h, col, rows, open, onSetup, onZoom }: { h: HalfView; col: number; rows: number; open: boolean; onSetup: () => void; onZoom: (key: string) => void }) {
  const id = `pg-setup-${h.side}`;
  return (
    <section className="pg-half" data-side={h.side} data-testid={`pg-half-${h.side}`} style={{ ["--col" as string]: col }} aria-label={h.name}>
      <header className="pg-half-head">
        <h2 data-pt="">{h.name}</h2>
        {h.header ? (
          <p className="pg-half-line" data-pt="">
            {h.header}
          </p>
        ) : null}
        {h.notApplied ? (
          <p className="pg-not-applied" data-testid="pg-not-applied" data-pt="">
            {h.notApplied}
          </p>
        ) : null}
        <button type="button" className="pg-setup-link" aria-expanded={open} aria-controls={id} onClick={onSetup} data-testid={`pg-setup-${h.side}`} data-pt="">
          {h.setupLabel}
        </button>
        {open ? (
          <div className="pg-setup" id={id} data-testid={`pg-setup-list-${h.side}`}>
            <ul>
              {h.setup.map((x) => (
                <li key={x.text} {...(x.data ? { "data-data": "" } : { "data-pt": "" })}>
                  {x.text}
                </li>
              ))}
            </ul>
            {h.fast ? (
              <div data-testid="pg-fast">
                <h3 data-pt="">{h.fast.label}</h3>
                <ul>
                  {h.fast.items.map((x) => (
                    <li key={x} data-pt="">
                      {x}
                    </li>
                  ))}
                </ul>
                <p data-pt="">
                  {h.fast.gain.before}
                  <a href={h.fast.url} target="_blank" rel="noopener noreferrer">
                    {h.fast.gain.link}
                  </a>
                  {h.fast.gain.after}
                </p>
              </div>
            ) : null}
          </div>
        ) : null}
      </header>
      <div className="pg-tiles">
        {h.tiles.map((t, i) => (
          <div key={t.key} className="pg-cell" style={{ ["--r" as string]: i + 3 }}>
            <Tile t={t} onZoom={onZoom} />
          </div>
        ))}
        <p className="pg-key pg-cell" style={{ ["--r" as string]: rows + 3 }} data-pt="">
          {h.key}
        </p>
      </div>
    </section>
  );
}

function Values({ p, testid }: { p: Pair; testid: string }) {
  return (
    <div className="pg-fig" data-testid={testid}>
      <span className="label" data-pt="">
        {p.label}
      </span>
      <span className="v fcvm" data-pt="">
        {p.values[0]}
      </span>
      <span className="v kitesurf" data-pt="">
        {p.values[1]}
      </span>
    </div>
  );
}

function Curve({ c, side }: { c: CurveSideView; side: string }) {
  if (c.rate === null || c.time === null) {
    return (
      <p className="pg-curve waiting" data-side={side} data-pt="">
        {c.waiting}
      </p>
    );
  }
  return (
    <svg className="pg-curve" viewBox="0 0 100 40" preserveAspectRatio="none" aria-hidden="true" data-side={side}>
      <polyline className="rate" points={c.rate} />
      <polyline className="time" points={c.time} />
    </svg>
  );
}

export function Centre({ v }: { v: PagesView }) {
  const c = v.centre;
  return (
    <section className="pg-centre" data-testid="pg-centre">
      {c.live ? (
        <p className="pg-live" data-pt="">
          {c.live}
        </p>
      ) : null}
      {c.status || c.age ? (
        <p className="pg-centre-status" data-testid="pg-centre-status" role="status">
          {c.status ? <span data-pt="">{c.status}</span> : null}
          {c.status && c.age ? " " : null}
          {c.age ? (
            <span className="age" data-pt="">
              {c.age}
            </span>
          ) : null}
        </p>
      ) : null}
      {c.withheld ? (
        <p className="pg-withheld" data-data="">
          {c.withheld.text}
        </p>
      ) : null}
      <div className="pg-heads" aria-hidden="true">
        <span className="fcvm" data-pt="">
          {v.halves[0]?.name ?? ""}
        </span>
        <span className="kitesurf" data-pt="">
          {v.halves[1]?.name ?? ""}
        </span>
      </div>
      {c.inFlight ? (
        <>
          <Values p={c.inFlight} testid="pg-in-flight" />
          <div className="pg-fig small">
            <span className="fcvm" data-pt="">
              {c.inFlight.limits[0] ?? ""}
            </span>
            <span className="kitesurf" data-pt="">
              {c.inFlight.limits[1] ?? ""}
            </span>
          </div>
        </>
      ) : null}
      <div className="pg-fig small" data-testid="pg-states">
        {c.states.map((s, i) => (
          <span key={i} className={i === 0 ? "fcvm" : "kitesurf"} data-testid={`pg-state-${i === 0 ? "fcvm" : "kitesurf"}`}>
            {s ? <span data-pt="">{s}</span> : null}
            {c.backoffs[i] ? (
              <span className="backoff" data-pt="">
                {c.backoffs[i]}
              </span>
            ) : null}
          </span>
        ))}
      </div>
      {c.sooner ? (
        <div className="pg-fig big" data-testid="pg-sooner">
          <span className="label" data-pt="">
            {c.sooner.label}
          </span>
          <span className="v fcvm" data-pt="">
            {c.sooner.values[0]}
          </span>
          <span className="v kitesurf" data-pt="">
            {c.sooner.values[1]}
          </span>
          <span className="of" data-pt="">
            {c.sooner.of}
          </span>
        </div>
      ) : null}
      {c.rate ? <Values p={c.rate} testid="pg-rate" /> : null}
      {c.cpu ? <Values p={c.cpu} testid="pg-cpu" /> : null}
      {c.around[0] || c.around[1] ? (
        <div className="pg-around">
          {c.around[0] ? (
            <p className="fcvm" data-pt="">
              {c.around[0]}
            </p>
          ) : null}
          {c.around[1] ? (
            <p className="kitesurf" data-pt="">
              {c.around[1]}
            </p>
          ) : null}
        </div>
      ) : null}
      {c.failed ? (
        <p className="pg-failed" data-testid="pg-failed" data-pt="">
          {c.failed}
        </p>
      ) : null}
      {c.curve ? (
        <figure className="pg-curves">
          <div className="pair">
            <Curve c={c.curve.sides[0]} side="fcvm" />
            <Curve c={c.curve.sides[1]} side="kitesurf" />
          </div>
          <figcaption data-pt="">{c.curve.caption}</figcaption>
        </figure>
      ) : null}
      <ul className="pg-legend">
        {c.legend.map((l) => (
          <li key={l} data-pt="">
            {l}
          </li>
        ))}
      </ul>
    </section>
  );
}

function Controls({ v, client }: { v: PagesView; client: WallClient }) {
  const c = v.controls!;
  const [draft, setDraft] = useState("");
  const submit = (e: FormEvent) => {
    e.preventDefault();
    const text = draft.trim();
    if (text === "" || c.disabled) return;
    client.act("renders_overlay", { text });
    setDraft("");
  };
  return (
    <section className="pg-controls" data-testid="pg-controls" aria-label={c.placeholder}>
      <form className="pg-write" onSubmit={submit}>
        <input
          type="text"
          value={draft}
          maxLength={c.maxChars}
          placeholder={c.placeholder}
          aria-label={c.placeholder}
          onChange={(e) => setDraft(e.target.value)}
          data-testid="pg-text"
          enterKeyHint="send"
        />
        <button type="submit" className="btn" disabled={c.add.disabled || draft.trim() === ""} data-testid="pg-add" data-pt="">
          {c.add.label}
        </button>
      </form>
      {c.groups.map((g) => (
        <div key={g.heading} className="pg-group" role="group" aria-label={g.heading}>
          <span className="pg-group-head" data-pt="">
            {g.heading}
          </span>
          {g.buttons.map((b) => (
            <button key={b.name} type="button" className="btn pg-transform" aria-pressed={b.pressed} disabled={b.disabled} onClick={() => client.act("renders_transform", { name: b.name })} data-testid={`pg-transform-${b.name}`} data-pt="">
              {b.label}
            </button>
          ))}
        </div>
      ))}
      <button type="button" className="btn" disabled={c.clear.disabled} onClick={() => client.act("renders_clear")} data-testid="pg-clear" data-pt="">
        {c.clear.label}
      </button>
      {c.note ? (
        <p className="pg-note" data-testid="pg-note" data-pt="">
          {c.note}
        </p>
      ) : null}
      {c.refused ? (
        <p className="pg-refused" role="alert" data-testid="pg-refused" data-pt="">
          {c.refused}
        </p>
      ) : null}
    </section>
  );
}

function Reference({ v }: { v: PagesView }) {
  const r = v.reference;
  return (
    <section className="pg-reference" data-testid="pg-reference" aria-labelledby="pg-reference-h">
      <h2 id="pg-reference-h" data-pt="">
        {r.heading}
      </h2>
      <p className="pg-not-live" data-testid="pg-not-live" data-pt="">
        {r.notLive.before}
        <a href={r.href} target="_blank" rel="noopener noreferrer">
          {r.notLive.link}
        </a>
        {r.notLive.after}
      </p>
      {r.rows === null ? (
        <p className="pg-no-run" data-testid="pg-no-run" data-pt="">
          {r.none}
        </p>
      ) : (
      <table data-testid="pg-table">
        <caption>
          <span className="cap" data-pt="">
            {r.caption}
          </span>
          <span className="sub" data-testid="pg-table-sub" data-pt="">
            {r.sub}
          </span>
        </caption>
        <thead>
          <tr>
            <td />
            <th scope="col" className="fcvm" data-pt="">
              {r.columns[0]}
            </th>
            <th scope="col" className="kitesurf" data-pt="">
              {r.columns[1]}
            </th>
          </tr>
        </thead>
        <tbody>
          {r.rows.map((row) => (
            <tr key={row.label} data-testid="pg-table-row">
              <th scope="row" data-pt="">
                {row.label}
              </th>
              <td data-pt="">{row.values[0]}</td>
              <td data-pt="">{row.values[1]}</td>
            </tr>
          ))}
        </tbody>
      </table>
      )}
      <p className="pg-build" data-pt="">
        {r.build.before}
        <a href={r.buildHref} target="_blank" rel="noopener noreferrer">
          {r.build.link}
        </a>
        {r.build.after}
      </p>
      <p className="pg-hosted" data-pt="">
        {r.line.before}
        <a href={r.href} target="_blank" rel="noopener noreferrer">
          {r.line.link}
        </a>
        {r.line.after}
      </p>
    </section>
  );
}

export function Pages({ coordUrl, directUrl, showStarts = true }: { coordUrl: string; directUrl: string | null; showStarts?: boolean }) {
  // No wall streams: the coordinator for the state, the host's own socket for the frames.
  const client = useMemo(() => new WallClient(coordUrl, () => [], directUrl, { waits: true }), [coordUrl, directUrl]);
  const frames = useMemo(() => new PagesClient(), []);
  const state = useSyncExternalStore(client.subscribe, client.getState, client.getState);
  const fs = useSyncExternalStore(frames.subscribe, frames.getState, frames.getState);
  const [now, setNow] = useState(0);
  const [setup, setSetup] = useState<string | null>(null);
  const [whatIs, setWhatIs] = useState(false);
  const [zoomed, setZoomed] = useState<string | null>(null);
  const phone = useMedia("(max-width: 600px)");
  const viewRef = useRef<PagesView | null>(null);

  useEffect(() => {
    document.title = pagesText.TITLE;
  }, []);
  useEffect(() => {
    // Strict Mode runs this effect, its cleanup and the effect again with the same clients: both start again.
    frames.start();
    client.start();
    setNow(localNow());
    const id = setInterval(() => setNow(localNow()), TICK_MS);
    return () => {
      clearInterval(id);
      client.stop();
      frames.stop();
    };
  }, [client, frames]);
  // Hidden tabs do not count as viewers.
  useEffect(() => {
    const send = () => client.setVisible(document.visibilityState === "visible");
    send();
    document.addEventListener("visibilitychange", send);
    return () => document.removeEventListener("visibilitychange", send);
  }, [client]);
  // The host's socket follows the coordinator's state of the mode; an asleep fleet runs no host.
  const renders = state.accepted?.renders ?? null;
  const awake = state.accepted?.fleet.power.state === "awake";
  // Every socket there starts with this page's seat: without one, or hidden for long, it has none open.
  const admission = state.ui.suspended ? null : (state.admission?.direct?.value ?? null);
  useEffect(() => {
    frames.update(awake ? renders : null, admission);
  }, [frames, renders, awake, admission]);

  const view = useMemo(
    () => pagesView({ state, now: now || localNow(), frames: fs.frames, link: fs.link, images: fs.images, lastRenders: fs.lastRenders, phone }),
    [state, now, fs, phone],
  );
  viewRef.current = view;
  useEffect(() => {
    frames.setWant(view.want, view.imageCapMs);
  }, [frames, view.want, view.imageCapMs]);

  useEffect(() => {
    if (new URLSearchParams(window.location.search).get("debug") === "1") {
      window.__pages = { client, frames, view: () => viewRef.current! };
    }
  }, [client, frames]);

  const rows = view.halves[0]?.tiles.length ?? 0;
  const zoom = view.halves.flatMap((h) => h.tiles).find((t) => t.key === zoomed);
  const gone = zoomed !== null && zoom === undefined;
  // A tile that left the page closes its zoom for good: it does not open by itself if the tile returns.
  useEffect(() => {
    if (gone) setZoomed(null);
  }, [gone]);
  return (
    <main className="pages-page" data-testid="pages">
      <header className="top-bar pages-top">
        <ModeSwitch current="pages" showStarts={showStarts} />
        <div className="actions">
          <button type="button" className="btn quiet pg-what" aria-expanded={whatIs} aria-controls="pg-what-is" onClick={() => setWhatIs((x) => !x)} data-testid="pg-what" data-pt="">
            {view.whatIs.label}
          </button>
        </div>
      </header>
      <MachineLine client={client} mode="pages" />
      <h1 className="pages-title" data-pt="">
        {view.title}
      </h1>
      {whatIs ? (
        <section className="pg-what-is" id="pg-what-is" data-testid="pg-what-is" aria-label={view.whatIs.label}>
          {view.whatIs.lines.map((l) => (
            <p key={l} data-pt="">
              {l}
            </p>
          ))}
        </section>
      ) : null}
      <p className="pages-landing">
        <span className="wide" data-pt="">
          {view.landing}
        </span>
        <span className="narrow" data-pt="">
          {view.landingPhone}
        </span>
      </p>
      {view.sleep ? (
        <div className="pages-sleep" data-shared="">
          <WakeCard sleep={view.sleep} onWake={() => void client.act("wake")} />
        </div>
      ) : null}
      {view.noVideo ? (
        <div className="pages-no-video" data-shared="">
          <NoVideoCard noVideo={view.noVideo} onTake={() => client.takeSeat()} />
        </div>
      ) : null}
      {view.controls ? <Controls v={view} client={client} /> : null}
      {view.overlay ? (
        <p className="pg-band" role="status" data-testid="pg-band" data-pt="">
          {view.overlay}
        </p>
      ) : null}
      {view.empty ? (
        <p className="pages-empty" data-testid="pg-empty" role="status" data-pt="">
          {view.empty}
        </p>
      ) : null}
      {view.halves.length > 0 ? (
        <div className="pages-wall" style={{ ["--n" as string]: rows } as CSSProperties}>
          <Half h={view.halves[0]!} col={1} rows={rows} open={setup === "fcvm"} onSetup={() => setSetup((s) => (s === "fcvm" ? null : "fcvm"))} onZoom={setZoomed} />
          <Centre v={view} />
          <Half h={view.halves[1]!} col={2} rows={rows} open={setup === "kitesurf"} onSetup={() => setSetup((s) => (s === "kitesurf" ? null : "kitesurf"))} onZoom={setZoomed} />
        </div>
      ) : null}
      {zoom ? <Zoom key={zoom.key} t={zoom} onClose={() => setZoomed(null)} /> : null}
      <Reference v={view} />
      {view.verify.prompt ? (
        <div className="verify-pop" role="dialog" aria-label={view.verify.title} data-shared="">
          <VerifyCard client={client} verify={view.verify} />
        </div>
      ) : null}
    </main>
  );
}
