"use client";

// Moves mode (`?mode=moves`, docs/fleet/moves.md): a VM that migrates between two hosts while two
// connections stay open, drawn from the director's state and counted at the connections' ends.
// Every word and number comes from core/moves.ts.

import { Fragment, useCallback, useEffect, useRef, useState, useSyncExternalStore, type CSSProperties } from "react";
import type { MovesUrls, MovesView, Play, ProxyView, StepKind } from "../../core/moves.ts";
import type { MovesTerm } from "../../core/moves-terms.ts";
import { isAddress, seconds } from "../../core/moves.ts";
import { ModeSwitch } from "./ModeSwitch.tsx";
import { MovesClient } from "./moves-client.ts";
import { useMedia } from "./hooks.ts";
import { MovesTerms, Term } from "./MovesTerms.tsx";
import "./moves.css";

const BUTTONS: Readonly<Record<StepKind, string>> = { move: "Migrate now", upgrade: "Upgrade a proxy", kill: "Kill a proxy" };

/** The bar that is as tall as the chart. */
const TALLEST_MS = 2000;

const subscribeHidden = (fn: () => void) => {
  document.addEventListener("visibilitychange", fn);
  return () => document.removeEventListener("visibilitychange", fn);
};

export function Moves({ urls, address, showStarts }: { urls: MovesUrls; address: string; showStarts: boolean }) {
  const [client] = useState(() => new MovesClient());
  useEffect(() => client.start(urls), [client, urls.director, urls.vm]);
  const view = useSyncExternalStore(client.subscribe, client.snapshot, () => client.initial);
  // The drawing's text has the size that moves.css gives it only at its full width.
  const wide = useMedia("(min-width: 1180px)");
  // While a step is held the drawing keeps what it showed then, and the demo goes on.
  const [held, setHeld] = useState<{ step: Held; seen: MovesView } | null>(null);
  const latest = useRef(view);
  useEffect(() => {
    latest.current = view;
  });
  const hold = useCallback((step: Held | null) => setHeld((was) => (step === null ? null : { step, seen: was?.seen ?? latest.current })), []);
  const step = held?.step ?? null;
  const stage = useRef<HTMLDivElement>(null);
  // Where the steps are far below the drawing, a step that was picked shows itself.
  const show = step !== null && !wide && (!step.slow || step.step === 0) ? step : null;
  useEffect(() => {
    if (show !== null) stage.current?.scrollIntoView({ block: "start" });
  }, [show]);
  const term = (id: MovesTerm, word: string) => <Term id={id}>{word}</Term>;
  const hidden = useSyncExternalStore(subscribeHidden, () => document.visibilityState === "hidden", () => false);
  return (
    <main className="moves-page" data-testid="moves" data-hidden={hidden ? "true" : undefined}>
      <header className="top-bar moves-top">
        <ModeSwitch current="moves" showStarts={showStarts} />
      </header>
      <div className="moves-body">
        <h1>This VM migrates between two hosts and its connections stay open.</h1>
        <p className="moves-lead" data-testid="moves-lead">
          Moving a VM to another host normally changes its IP address, which breaks its TCP connections.{" "}
          <a href="https://github.com/ejc3/fcvm/blob/main/docs/proxy.md" target="_blank" rel="noreferrer">
            fcvm proxy
          </a>{" "}
          keeps the address fixed, so <b>{address}</b> reaches it on either host.{" "}
          {/* Its room is kept until a migration has been timed. */}
          <span className={view.took === null ? "untimed" : undefined}>
            The last migration took <b>{view.took ?? "0.00 s"}</b>, from stop to start.
          </span>
        </p>
        <div className="moves-cols">
          <div className="moves-live">
            <div ref={stage} className="moves-drawing">
              <Stage view={held?.seen ?? view} held={step} address={isAddress(address) ? address : ""} wide={wide} />
            </div>
            <div className="moves-bar">
              {view.actions.map((a) => (
                <button key={a.kind} type="button" className={a.kind === "move" ? "go" : undefined} disabled={a.disabled} data-testid={`moves-${a.kind}`} onClick={() => (hold(null), client.ask(a.kind))}>
                  {BUTTONS[a.kind]}
                </button>
              ))}
              <button type="button" className="moves-slowly" data-testid="moves-slowly" disabled={held === null && view.play === null} onClick={() => hold(held || view.play === null ? null : slowly(view.play))}>
                {held ? "Back to live" : "Play slowly"}
              </button>
              {/* A countdown is not read out at every second. */}
              <p className="moves-next" aria-live={step === null && view.next.startsWith("Next: ") ? "off" : "polite"} data-testid="moves-next">
                {step === null ? (
                  view.next
                ) : wide ? (
                  "A replay. The demo goes on, and the counters below are live."
                ) : (
                  <span>
                    <b>
                      {step.step + 1}. {stepsOf(step)[step.step]![0]}.
                    </b>{" "}
                    {stepsOf(step)[step.step]![1]}
                  </span>
                )}
              </p>
            </div>
            <div className="moves-notes" role="status" data-testid="moves-notes">
              {view.notes.map((n) => (
                <p key={n}>{n}</p>
              ))}
            </div>
          </div>
          <How play={step ?? view.play} held={held !== null} hidden={hidden} hold={hold} />
          <div className="moves-facts">
            <div data-testid="moves-in">
              <h2>You to the VM</h2>
              <p className="big" data-testid="moves-in-count">
                {view.inCount}
              </p>
              <p className="note">{view.inNote}</p>
            </div>
            <div data-testid="moves-out">
              <h2>The VM to a server on the internet</h2>
              <p className="big" data-testid="moves-out-count">
                {view.outCount}
              </p>
              <p className="note">{view.outNote}</p>
            </div>
            <div data-testid="moves-silences">
              <h2>Longest gap between replies, each time</h2>
              <div className="moves-bars" role="img" aria-label={view.bars.length ? `Gaps, oldest first: ${view.bars.map((b) => seconds(b.ms)).join(", ")}` : "No gap measured yet"}>
                {view.bars.map((b, i) => (
                  // Bars are only added at the end and dropped from the front, and each is the same size wherever it stands.
                  <i key={i} className={b.kind === "move" ? undefined : "p"} style={{ height: `${Math.min(100, (b.ms / TALLEST_MS) * 100)}%` }} title={`${{ move: "Migration", upgrade: "Proxy upgrade", kill: "Proxy kill" }[b.kind]}: ${seconds(b.ms)}`} />
                ))}
              </div>
              <p className="note" data-testid="moves-last">
                {view.lastText}
              </p>
            </div>
          </div>
        </div>
        <MovesTerms className="moves-ha" testId="moves-ha">
          {term("ha", "HA")}: either proxy can carry the VM&rsquo;s traffic. Both announce its {term("slash32", "/32")} to the router over {term("bgp", "BGP")} from one {term("as", "AS")}, and the router takes the route with the lower {term("med", "MED")}. A proxy that
          stops withdraws its route. If its machine is lost, {term("bfd", "BFD")} detects that in about 300 ms, and the router takes the other route. The VM&rsquo;s host keeps an {term("mtls", "mTLS")} {term("tunnel", "tunnel")} to each proxy, and switches when one
          closes or is silent for about 1 s. The proxies hold no {term("state", "connection state")}. One S3 object names the host that has the VM (nothing of the VM itself is in S3), and is updated only by {term("cas", "compare-and-swap")} ({term("ifmatch", "If-Match")}).
        </MovesTerms>
      </div>
    </main>
  );
}

// ---- a migration, step by step --------------------------------------------------------------

/** A step that the visitor looks at, in place of what happens now. */
type Held = Play & { slow: boolean };

/** The same way, from its first step. */
const slowly = ({ from, to }: Play): Held => ({ from, to, step: 0, done: true, slow: true });

const SLOW_MS = 2800;
const NAME = { a: "Host A", b: "Host B" } as const;

function stepsOf({ from, to }: Pick<Play, "from" | "to">): readonly (readonly [title: string, text: string])[] {
  return [
    [`${NAME[from]} runs the VM`, "It keeps a mutual TLS tunnel to each proxy, and the VM\u2019s packets go through one of them."],
    [`${NAME[from]} stops and saves it`, "It saves the VM\u2019s state, and the memory and disk that changed since the base, a snapshot that both hosts hold. The open TCP connections are in that memory."],
    [`The changes go to ${NAME[to]}`, "Straight from host to host. Packets for the VM can be lost meanwhile, and TCP sends their data again."],
    [`${NAME[to]} starts it`, "It loads the snapshot. Just before the VM resumes, it claims the VM at a proxy, which records that in S3, so no second copy can run."],
  ];
}

function How({ play, held, hidden, hold }: { play: Play | null; held: boolean; hidden: boolean; hold: (h: Held | null) => void }) {
  const way: Play = play ?? { step: 0, from: "a", to: "b", done: true };
  const slow = held && !hidden && (play as Held).slow;
  useEffect(() => {
    if (!slow) return;
    const next = setTimeout(() => hold(way.step === 3 ? null : { from: way.from, to: way.to, step: (way.step + 1) as Play["step"], done: true, slow: true }), SLOW_MS);
    return () => clearTimeout(next);
  }, [slow, way.step, way.from, way.to, hold]);
  return (
    <section className={`moves-how${slow ? " slow" : ""}`} data-testid="moves-how" style={{ "--slow": `${SLOW_MS}ms` } as CSSProperties}>
      <div className="moves-how-head">
        <h2>How a migration works</h2>
        <button type="button" data-testid="moves-how-mode" disabled={play === null && !held} onClick={() => hold(held || play === null ? null : slowly(play))}>
          {held ? "Back to live" : "Play slowly"}
        </button>
      </div>
      <p className="note">Pick a step to hold the drawing there.</p>
      <ol>
        {stepsOf(way).map(([title, text], i) => (
          <li key={i}>
            <button type="button" aria-current={play !== null && i === way.step ? "step" : undefined} aria-labelledby={`moves-step-${i}`} aria-describedby={`moves-step-${i}-text`} disabled={play === null} onClick={() => hold({ from: way.from, to: way.to, step: i as Play["step"], done: true, slow: false })}>
              <b id={`moves-step-${i}`}>
                {i + 1}. {title}
              </b>
              <span id={`moves-step-${i}-text`}>{text}</span>
            </button>
          </li>
        ))}
      </ol>
    </section>
  );
}

// ---- the drawing ------------------------------------------------------------------------

type Box = readonly [x: number, y: number, w: number, h: number];
interface Shape {
  w: number;
  h: number;
  you: Box;
  server: Box;
  router: Box;
  proxy: readonly [Box, Box];
  /** Around both proxies and the store that they share, with its lines to them. */
  ha: Box;
  s3: Box;
  toS3: readonly [string, string];
  host: readonly [Box, Box];
  /** From a host's left edge. */
  inset: number;
}

/** A host's parts: the VM and the changes side by side, over the base. From its top, and high. */
const PARTS = { vm: [42, 34], changes: [42, 34], base: [84, 28] } as const;
const GAP = 8;

const WIDE: Shape = {
  w: 640,
  h: 444,
  you: [2, 2, 256, 56],
  server: [382, 2, 256, 56],
  router: [125, 82, 390, 38],
  proxy: [
    [20, 184, 250, 82],
    [370, 184, 250, 82],
  ],
  ha: [2, 168, 636, 112],
  s3: [284, 198, 72, 54],
  toS3: ["M270,225 H284", "M370,225 H356"],
  host: [
    [2, 318, 296, 124],
    [342, 318, 296, 124],
  ],
  inset: 16,
};
const NARROW: Shape = {
  w: 400,
  h: 520,
  you: [2, 2, 184, 58],
  server: [214, 2, 184, 58],
  router: [50, 86, 300, 40],
  proxy: [
    [10, 200, 176, 82],
    [214, 200, 176, 82],
  ],
  ha: [1, 182, 398, 148],
  s3: [148, 290, 104, 30],
  toS3: ["M130,282 V305 H148", "M270,282 V305 H252"],
  host: [
    [2, 394, 184, 124],
    [214, 394, 184, 124],
  ],
  inset: 12,
};

const mid = (b: Box) => b[0] + b[2] / 2;
const bottom = (b: Box) => b[1] + b[3];
const curve = (a: number, b: number, c: number, d: number) => `M${a},${b} C${a},${(b + d) / 2} ${c},${(b + d) / 2} ${c},${d}`;

function Named({ box, title, lines, kind }: { box: Box; title: string; lines: readonly string[]; kind?: string }) {
  return (
    <g className={kind}>
      <rect className="box" x={box[0]} y={box[1]} width={box[2]} height={box[3]} rx={10} />
      <text x={mid(box)} y={box[1] + 27} textAnchor="middle">
        {title}
      </text>
      {lines.map((l, i) => (
        <text key={i === 0 ? "state" : "build"} className={i === 0 ? "small" : "small build"} x={mid(box)} y={box[1] + 49 + i * 21} textAnchor="middle">
          {l}
        </text>
      ))}
    </g>
  );
}

const proxyKind = (p: ProxyView) => `proxy${p.off ? " off" : p.on ? " on" : ""}`;

function Stage({ view, held, address, wide }: { view: MovesView; held: Held | null; address: string; wide: boolean }) {
  const s = wide ? WIDE : NARROW;
  const play = held ?? view.play;
  const through = view.carrier === null ? null : s.proxy[view.carrier]!;
  const hostAt = (h: "a" | "b") => s.host[h === "b" ? 1 : 0];
  const at = play === null ? null : play.step === 3 ? play.to : play.from;
  const stopped = play !== null && (play.step === 1 || play.step === 2 || !play.done);
  const told = held ? stepsOf(held)[held.step]! : null;
  const whole = s.host[0][2] - 2 * s.inset;
  const widths = { vm: (whole - GAP) / 2, changes: (whole - GAP) / 2, base: whole };
  const overVm = (h: "a" | "b") => hostAt(h)[0] + s.inset + widths.vm / 2;
  const wires = [
    ...[s.you, s.server].map((e) => curve(mid(e), bottom(e), mid(s.router), s.router[1])),
    ...s.proxy.map((p) => `M${mid(p)},${bottom(s.router)} V${p[1]}`),
    // Only the host that runs the VM has tunnels, one to each proxy that runs.
    ...(at === null || stopped ? [] : s.proxy.filter((_, i) => !view.proxies[i]?.off).map((p) => curve(mid(p), bottom(p), overVm(at), hostAt(at)[1]))),
  ];
  const part = (name: string, kind: keyof typeof PARTS) => (
    <>
      <rect width={widths[kind]} height={PARTS[kind][1]} rx={8} />
      <text x={widths[kind] / 2} y={PARTS[kind][1] / 2 + 6} textAnchor="middle">
        {name}
      </text>
    </>
  );
  const place = (h: "a" | "b", kind: keyof typeof PARTS) => `translate(${hostAt(h)[0] + s.inset + (kind === "changes" ? widths.vm + GAP : 0)}px, ${hostAt(h)[1] + PARTS[kind][0]}px)`;
  const flow = (waiting: boolean, e: Box, side: -1 | 1) => {
    if (at === null) return null;
    const x = overVm(at);
    return (
      <g className={waiting ? "wait" : undefined}>
        <path className={side === 1 ? "flow back" : "flow"} d={curve(mid(e), bottom(e), mid(s.router) + side * 7, s.router[1])} />
        {through === null ? null : <path className={side === 1 ? "flow back" : "flow"} d={`M${mid(through) + side * 7},${bottom(s.router)} V${through[1]}`} />}
        {through === null || stopped ? null : <path className={side === 1 ? "flow back" : "flow"} d={`${curve(mid(through) + side * 7, bottom(through), x + side * 7, hostAt(at)[1])} V${hostAt(at)[1] + PARTS.vm[0]}`} />}
      </g>
    );
  };
  return (
    <svg className={`moves-stage${wide ? "" : " narrow"}${held ? (held.slow ? " slow" : " still") : ""}`} viewBox={`0 0 ${s.w} ${s.h}`} role="img" aria-label={held && told ? `Step ${held.step + 1} of 4. ${told[0]}. ${told[1]}` : view.aria} data-testid="moves-stage" data-step={play === null ? undefined : play.step + 1}>
      {wires.map((d) => (
        <path key={d} className="wire" d={d} />
      ))}
      <rect className="ha" x={s.ha[0]} y={s.ha[1]} width={s.ha[2]} height={s.ha[3]} rx={14} />
      <g className={`moves-s3${play?.step === 3 ? " on" : ""}`}>
        {s.toS3.map((d) => (
          <path key={d} d={d} />
        ))}
        <rect className="box" x={s.s3[0]} y={s.s3[1]} width={s.s3[2]} height={s.s3[3]} rx={8} />
        {/* It holds who has the VM, and nothing of the VM itself. */}
        <text x={mid(s.s3)} y={s.s3[1] + (wide ? 23 : 21)} textAnchor="middle">
          S3
          {wide ? (
            <tspan className="small" x={mid(s.s3)} dy={20}>
              claims
            </tspan>
          ) : (
            <tspan className="small"> claims</tspan>
          )}
        </text>
      </g>
      {s.host.map((h) => (
        <rect key={h[0]} className="box" x={h[0]} y={h[1]} width={h[2]} height={h[3]} rx={12} />
      ))}
      {flow((held ? stopped : view.inWaiting) || through === null, s.you, -1)}
      {flow((held ? stopped : view.outWaiting) || through === null, s.server, 1)}
      <g className="ha-name">
        <rect x={mid(s.ha) - 24} y={s.ha[1] - 12} width={48} height={24} />
        <text x={mid(s.ha)} y={s.ha[1] + 6} textAnchor="middle">
          HA
        </text>
      </g>
      {view.proxies.map((p, i) => (
        <g key={p.label} className={`moves-bgp${p.on ? " on" : p.off ? " off" : ""}`} data-testid={`moves-bgp-${i + 1}`}>
          <rect x={mid(s.proxy[i]!) - 74} y={bottom(s.router) + 10} width={148} height={26} />
          <text className="small" x={mid(s.proxy[i]!)} y={bottom(s.router) + 29} textAnchor="middle">
            {p.bgp}
          </text>
        </g>
      ))}
      <Named box={s.you} title="You" lines={["this browser"]} />
      <Named box={s.server} title="A server" lines={["on the internet"]} />
      <g className="moves-router">
        <rect className="box" x={s.router[0]} y={s.router[1]} width={s.router[2]} height={s.router[3]} rx={10} />
        <text x={mid(s.router)} y={s.router[1] + 27} textAnchor="middle">
          Router{address === "" ? null : <tspan dx={9}>{address}</tspan>}
        </text>
      </g>
      {view.proxies.map((p, i) => (
        <Named key={p.label} box={s.proxy[i]!} title={p.label} lines={p.build ? [p.state, p.build] : [p.state]} kind={proxyKind(p)} />
      ))}
      {(["a", "b"] as const).map((h) => (
        <Fragment key={h}>
          <text x={hostAt(h)[0] + hostAt(h)[2] - s.inset} y={hostAt(h)[1] + 29} textAnchor="end">
            {NAME[h]}
          </text>
          {view.hosts?.[h] ? (
            <g className="moves-base" style={{ transform: place(h, "base") }}>
              {part("base", "base")}
            </g>
          ) : (
            <text className="small" x={hostAt(h)[0] + s.inset} y={hostAt(h)[1] + 54}>
              {view.hosts === null ? "not known yet" : "unreachable"}
            </text>
          )}
        </Fragment>
      ))}
      {play !== null && at !== null ? (
        <>
          {/* It does not slide over: it stops on the one host and starts on the other. */}
          <g key={`vm ${at}`} className={`moves-vm${stopped ? " stopped" : ""}`} style={{ transform: place(at, "vm") }} data-testid="moves-vm" data-at={at}>
            {part(play.step === 0 || play.done && !stopped ? "VM" : play.step === 3 ? "starting" : "stopped", "vm")}
          </g>
          <g key={`changes ${wide}`} className={`moves-changes${play.step === 0 ? " none" : play.step === 2 ? " sent" : ""}`} style={{ transform: place(play.step >= 2 ? play.to : play.from, "changes") }}>
            {part("changes", "changes")}
          </g>
        </>
      ) : null}
    </svg>
  );
}
