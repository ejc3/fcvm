"use client";

// The machine this mode runs on (PROTOCOL.md, "Machine reports"): one line under the top row, and
// the panel it opens. core/machine.ts makes the words and numbers; nothing is drawn until the
// fleet has said what the machine is.

import { useEffect, useRef, useState, useSyncExternalStore, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { machineView, serverNow, sparkPoints, type MachineMode, type MachineRow, type MachineView } from "../../core/index.ts";
import { RELEASE_HELD_EVENT } from "./ExplainerButton.tsx";
import type { WallClient } from "./wall-client.ts";
import "./machine.css";

const localNow = () => performance.timeOrigin + performance.now();
const noSubscribe = () => () => {};
const noState = () => null;
/** Readings before the line of recent CPU use says anything: half a minute of them. */
const SPARK_AFTER = 6;

/** The view for `mode`, its ages counted by the second; null without a fleet or a report. */
function useMachine(client: WallClient | null, mode: MachineMode, serving?: string | null): MachineView | null {
  const state = useSyncExternalStore(client ? client.subscribe : noSubscribe, client ? client.getState : noState, client ? client.getState : noState);
  const [, setSecond] = useState(0);
  const any = (state?.machines.hosts.length ?? 0) > 0;
  useEffect(() => {
    if (!any) return;
    const id = setInterval(() => setSecond((n) => n + 1), 1000);
    return () => clearInterval(id);
  }, [any]);
  if (state === null) return null;
  return machineView({ machines: state.machines, mode, serving, tiles: mode === "wall" ? state.accepted?.tiles : undefined, now: serverNow(state.clock, localNow()) });
}

/** The line and its controls keep their keys from a taken-over server, which listens on the window. */
const keepKeys = (e: ReactKeyboardEvent) => {
  if (e.key !== "Escape") e.stopPropagation();
};

function Row({ r, titled }: { r: MachineRow; titled: boolean }) {
  return (
    <section className="machine-host" data-testid="machine-host">
      {titled ? <h3>{r.name}</h3> : null}
      {r.stale ? (
        <p className="machine-stale" data-testid="machine-stale">
          {r.stale}
        </p>
      ) : null}
      {r.meters.map((m) => (
        <div className="machine-meter" key={m.key}>
          <span className="machine-label">{m.label}</span>
          <span className="machine-bar" role="meter" aria-label={m.label} aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(m.fraction * 100)} aria-valuetext={m.text}>
            <i style={{ width: `${(Math.min(1, m.fraction) * 100).toFixed(0)}%` }} />
          </span>
          <span className="machine-value" data-testid={`machine-${m.key}`}>
            {m.text}
          </span>
        </div>
      ))}
      {r.history.length >= SPARK_AFTER ? (
        <figure className="machine-spark">
          <svg viewBox="0 0 100 100" preserveAspectRatio="none" role="img" aria-label="CPU use over the last few minutes" data-testid="machine-spark">
            <polyline points={sparkPoints(r.history)} />
          </svg>
          <figcaption>CPU, last few minutes</figcaption>
        </figure>
      ) : null}
      <dl>
        {r.facts.map((f) => (
          <div key={f.label}>
            <dt>{f.label}</dt>
            <dd>{f.value}</dd>
          </div>
        ))}
      </dl>
    </section>
  );
}

const titleOf = (view: MachineView) => (view.rows.length > 1 ? "Host machines" : "Host machine");

function Body({ view }: { view: MachineView }) {
  return (
    <>
      {view.rows.map((r) => (
        <Row key={r.key} r={r} titled />
      ))}
      {view.also.length > 0 ? (
        <p className="machine-also" data-testid="machine-also">
          Also in use: {view.also.join(", ")}
        </p>
      ) : null}
    </>
  );
}

/** The line, always on the page, and the dialog it opens. */
export function MachineLine({ client, mode, serving }: { client: WallClient | null; mode: MachineMode; serving?: string | null }) {
  const view = useMachine(client, mode, serving);
  const dialog = useRef<HTMLDialogElement | null>(null);
  const [open, setOpen] = useState(false);
  // The line goes while no host reports, and its dialog with it: it comes back closed.
  if (view === null && open) setOpen(false);
  if (view === null) return null;
  return (
    <div className="machine-line" data-hud-box="" data-shared="">
      <button
        type="button"
        aria-haspopup="dialog"
        aria-expanded={open}
        data-testid="machine-line"
        onKeyDown={keepKeys}
        onKeyUp={keepKeys}
        onFocus={() => window.dispatchEvent(new Event(RELEASE_HELD_EVENT))}
        onClick={() => {
          dialog.current?.showModal();
          setOpen(true);
        }}
      >
        <span className="machine-name">{view.line}</span>
        {view.lineCpu ? <span className="machine-cpu">{view.lineCpu}</span> : null}
      </button>
      {/* A native dialog: Escape closes it and focus goes back to the line. */}
      <dialog ref={dialog} className="machine-dialog" aria-label={titleOf(view)} data-testid="machine-dialog" onClose={() => setOpen(false)} onKeyDown={(e) => e.stopPropagation()} onKeyUp={(e) => e.stopPropagation()}>
        <div className="machine-head">
          <h2>{titleOf(view)}</h2>
          <form method="dialog">
            <button type="submit" className="btn quiet" autoFocus>
              Close
            </button>
          </form>
        </div>
        {open ? <Body view={view} /> : null}
      </dialog>
    </div>
  );
}

/** The panel laid open in a column that has room for it (Starts, on a wide screen). */
export function MachinePanel({ client, mode, serving }: { client: WallClient | null; mode: MachineMode; serving?: string | null }) {
  const view = useMachine(client, mode, serving);
  if (view === null) return null;
  return (
    <section className="machine-panel" aria-label={titleOf(view)} data-testid="machine-panel">
      <h2 className="starts-rail-heading">{titleOf(view)}</h2>
      <Body view={view} />
    </section>
  );
}
