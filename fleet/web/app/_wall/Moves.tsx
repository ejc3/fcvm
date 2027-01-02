"use client";

// Moves mode (`?mode=moves`, docs/fleet/moves.md): a VM that migrates between two hosts while two
// connections stay open, drawn from the director's state and counted at the connections' ends.
// Every word and number comes from core/moves.ts.

import { Fragment, useEffect, useState, useSyncExternalStore, type CSSProperties } from "react";
import type { MovesUrls, MovesView, Play, ProxyView, StepKind } from "../../core/moves.ts";
import { seconds } from "../../core/moves.ts";
import { ModeSwitch } from "./ModeSwitch.tsx";
import { MovesClient } from "./moves-client.ts";
import { useMedia } from "./hooks.ts";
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
  const [held, hold] = useState<Held | null>(null);
  const hidden = useSyncExternalStore(subscribeHidden, () => document.visibilityState === "hidden", () => false);
  return (
    <main className="moves-page" data-testid="moves" data-hidden={hidden ? "true" : undefined}>
      <header className="top-bar moves-top">
        <ModeSwitch current="moves" showStarts={showStarts} />
      </header>
      <div className="moves-body">
        <h1>This VM migrates between two hosts and its connections stay open.</h1>
        <p className="moves-lead" data-testid="moves-lead">
          You are connected to the VM at <b>{address}</b> through{" "}
          <a href="https://github.com/ejc3/fcvm/blob/main/docs/proxy.md" target="_blank" rel="noreferrer">
            fcvm proxy
          </a>
          , which keeps the VM&rsquo;s address the same on either host. Each migration stops the VM, sends what changed and starts it on the other host.{" "}
          {/* Its room is kept until a migration has been timed. */}
          <span className={view.took === null ? "untimed" : undefined}>
            The last one took <b>{view.took ?? "0.00 s"}</b>.
          </span>
        </p>
        <div className="moves-cols">
          <div className="moves-live">
            <Stage view={view} held={held} />
            <div className="moves-bar">
              {view.actions.map((a) => (
                <button key={a.kind} type="button" className={a.kind === "move" ? "go" : undefined} disabled={a.disabled} data-testid={`moves-${a.kind}`} onClick={() => client.ask(a.kind)}>
                  {BUTTONS[a.kind]}
                </button>
              ))}
              <button type="button" className="moves-slowly" data-testid="moves-slowly" disabled={view.play === null} onClick={() => hold(held || view.play === null ? null : slowly(view.play))}>
                {held ? "Back to live" : "Play slowly"}
              </button>
              <p className="moves-next" role="status" data-testid="moves-next">
                {held ? `${held.step + 1}. ${stepsOf(held)[held.step]![0]}.` : view.next}
              </p>
            </div>
            <div className="moves-notes" role="status" data-testid="moves-notes">
              {view.notes.map((n) => (
                <p key={n}>{n}</p>
              ))}
            </div>
          </div>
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
              <h2>Silence during each step</h2>
              <div className="moves-bars" role="img" aria-label={view.bars.length ? `Silences, oldest first: ${view.bars.map((b) => seconds(b.ms)).join(", ")}` : "No silence measured yet"}>
                {view.bars.map((b, i) => (
                  // Bars are only added at the end and dropped from the front, and each is the same size wherever it stands.
                  <i key={i} className={b.kind === "move" ? undefined : "p"} style={{ height: `${Math.min(100, (b.ms / TALLEST_MS) * 100)}%` }} title={seconds(b.ms)} />
                ))}
              </div>
              <p className="note" data-testid="moves-last">
                {view.lastText}
              </p>
            </div>
          </div>
          <How play={held ?? view.play} held={held !== null} hold={hold} />
        </div>
      </div>
    </main>
  );
}

// ---- a migration, step by step --------------------------------------------------------------

/** A step that the visitor looks at, in place of what happens now. */
type Held = Play & { slow: boolean };

/** The same way, from its first step. */
const slowly = ({ from, to }: Play): Held => ({ from, to, step: 0, slow: true });

const SLOW_MS = 2800;
const NAME = { a: "Host A", b: "Host B" } as const;

function stepsOf({ from, to }: Pick<Play, "from" | "to">): readonly (readonly [title: string, text: string])[] {
  return [
    [`${NAME[from]} runs the VM`, "It sends its packets to a proxy over mutual TLS, and they leave from the VM\u2019s own address."],
    [`${NAME[from]} stops and saves it`, "Only what changed since a base snapshot, which both hosts hold."],
    [`The changes go to ${NAME[to].toLowerCase().replace(/.$/, to.toUpperCase())}`, "Straight from host to host. Packets that arrive meanwhile are dropped, and TCP sends them again."],
    [`${NAME[to]} starts it`, "The proxies record in S3 that it has the VM, and send its packets here. The open connections are in its memory."],
  ];
}

function How({ play, held, hold }: { play: Play | null; held: boolean; hold: (h: Held | null) => void }) {
  const way: Play = play ?? { step: 0, from: "a", to: "b" };
  const slow = held && (play as Held).slow;
  useEffect(() => {
    if (!slow) return;
    const next = setTimeout(() => hold(way.step === 3 ? null : { from: way.from, to: way.to, step: (way.step + 1) as Play["step"], slow: true }), SLOW_MS);
    return () => clearTimeout(next);
  }, [slow, way.step, way.from, way.to, hold]);
  return (
    <section className={`moves-how${slow ? " slow" : ""}`} data-testid="moves-how" style={{ "--slow": `${SLOW_MS}ms` } as CSSProperties}>
      <div className="moves-how-head">
        <h2>How a migration works</h2>
        <button type="button" data-testid="moves-how-mode" disabled={play === null} onClick={() => hold(held || play === null ? null : slowly(play))}>
          {held ? "Back to live" : "Play slowly"}
        </button>
      </div>
      <ol>
        {stepsOf(way).map(([title, text], i) => (
          <li key={i}>
            <button type="button" aria-current={play !== null && i === way.step ? "step" : undefined} disabled={play === null} onClick={() => hold({ from: way.from, to: way.to, step: i as Play["step"], slow: false })}>
              <b>
                {i + 1}. {title}
              </b>
              <span>{text}</span>
            </button>
          </li>
        ))}
      </ol>
      <p>
        <b>HA</b>: each host keeps a tunnel to both proxies, and both read in S3 which host has the VM. When one is upgraded or killed, the router sends the packets through the other.
      </p>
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
  proxy: readonly [Box, Box];
  /** Around both proxies and the store that they share, with its lines to them. */
  ha: Box;
  s3: Box;
  toS3: readonly [string, string];
  host: readonly [Box, Box];
  /** From a host's left edge. */
  inset: number;
}

/** A host's parts, from its top: the VM, the changes and the base. */
const PARTS = { vm: [46, 54], changes: [112, 38], base: [158, 38] } as const;

const WIDE: Shape = {
  w: 640,
  h: 504,
  you: [2, 4, 256, 60],
  server: [382, 4, 256, 60],
  proxy: [
    [20, 138, 250, 86],
    [370, 138, 250, 86],
  ],
  ha: [2, 120, 636, 122],
  s3: [290, 158, 60, 46],
  toS3: ["M270,181 H290", "M370,181 H350"],
  host: [
    [2, 292, 296, 210],
    [342, 292, 296, 210],
  ],
  inset: 16,
};
const NARROW: Shape = {
  w: 400,
  h: 554,
  you: [2, 4, 184, 60],
  server: [214, 4, 184, 60],
  proxy: [
    [10, 146, 176, 82],
    [214, 146, 176, 82],
  ],
  ha: [1, 130, 398, 146],
  s3: [168, 234, 64, 32],
  toS3: ["M140,228 V250 H168", "M260,228 V250 H232"],
  host: [
    [2, 340, 184, 210],
    [214, 340, 184, 210],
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

function Stage({ view, held }: { view: MovesView; held: Held | null }) {
  // Its text has the size that moves.css gives it only at its full width.
  const wide = useMedia("(min-width: 1180px)");
  const s = wide ? WIDE : NARROW;
  const play = held ?? view.play;
  const through = s.proxy[view.carrier]!;
  const hostAt = (h: "a" | "b") => s.host[h === "b" ? 1 : 0];
  const at = play === null ? null : play.step === 3 ? play.to : play.from;
  const stopped = play !== null && (play.step === 1 || play.step === 2);
  const slab = s.host[0][2] - 2 * s.inset;
  const wires = [
    ...[s.you, s.server].flatMap((e) => s.proxy.map((p) => curve(mid(e), bottom(e), mid(p), p[1]))),
    ...s.proxy.flatMap((p) => s.host.map((h) => curve(mid(p), bottom(p), mid(h), h[1]))),
  ];
  const part = (name: string, kind: keyof typeof PARTS) => (
    <>
      <rect width={slab} height={PARTS[kind][1]} rx={8} />
      <text x={slab / 2} y={PARTS[kind][1] / 2 + 6} textAnchor="middle">
        {name}
      </text>
    </>
  );
  const place = (h: "a" | "b", kind: keyof typeof PARTS) => `translate(${hostAt(h)[0] + s.inset}px, ${hostAt(h)[1] + PARTS[kind][0]}px)`;
  const flow = (waiting: boolean, e: Box, side: -1 | 1) => {
    if (at === null) return null;
    const x = mid(hostAt(at));
    return (
      <g className={waiting ? "wait" : undefined}>
        <path className={side === 1 ? "flow back" : "flow"} d={curve(mid(e) + side * 5, bottom(e), mid(through) + side * 7, through[1])} />
        <path className={side === 1 ? "flow back" : "flow"} d={curve(mid(through) + side * 7, bottom(through), x + side * 7, hostAt(at)[1] + PARTS.vm[0])} />
      </g>
    );
  };
  return (
    <svg className={`moves-stage${wide ? "" : " narrow"}${held?.slow ? " slow" : ""}`} viewBox={`0 0 ${s.w} ${s.h}`} role="img" aria-label={view.aria} data-testid="moves-stage" data-step={play === null ? undefined : play.step + 1}>
      {wires.map((d) => (
        <path key={d} className="wire" d={d} />
      ))}
      <rect className="ha" x={s.ha[0]} y={s.ha[1]} width={s.ha[2]} height={s.ha[3]} rx={14} />
      <g className="ha-name">
        <rect x={mid(s.ha) - 24} y={s.ha[1] - 12} width={48} height={24} />
        <text x={mid(s.ha)} y={s.ha[1] + 6} textAnchor="middle">
          HA
        </text>
      </g>
      <g className={`moves-s3${play?.step === 3 ? " on" : ""}`}>
        {s.toS3.map((d) => (
          <path key={d} d={d} />
        ))}
        <rect className="box" x={s.s3[0]} y={s.s3[1]} width={s.s3[2]} height={s.s3[3]} rx={8} />
        <text x={mid(s.s3)} y={s.s3[1] + s.s3[3] / 2 + 6} textAnchor="middle">
          S3
        </text>
      </g>
      {s.host.map((h) => (
        <rect key={h[0]} className="box" x={h[0]} y={h[1]} width={h[2]} height={h[3]} rx={12} />
      ))}
      {flow(held ? stopped : view.inWaiting, s.you, -1)}
      {flow(held ? stopped : view.outWaiting, s.server, 1)}
      <Named box={s.you} title="You" lines={["this browser"]} />
      <Named box={s.server} title="A server" lines={["on the internet"]} />
      {view.proxies.map((p, i) => (
        <Named key={p.label} box={s.proxy[i]!} title={p.label} lines={p.build ? [p.state, p.build] : [p.state]} kind={proxyKind(p)} />
      ))}
      {(["a", "b"] as const).map((h) => (
        <Fragment key={h}>
          <text x={hostAt(h)[0] + s.inset} y={hostAt(h)[1] + 30}>
            {NAME[h]}
          </text>
          {view.hosts?.[h] ? (
            <g className="moves-base" style={{ transform: place(h, "base") }}>
              {part("base", "base")}
            </g>
          ) : (
            <text className="small" x={hostAt(h)[0] + s.inset} y={hostAt(h)[1] + 54}>
              {view.hosts === null ? "not known yet" : "cannot be reached"}
            </text>
          )}
        </Fragment>
      ))}
      {play !== null && at !== null ? (
        <>
          <g key={`changes ${wide}`} className={`moves-changes${play.step === 0 ? " none" : ""}`} style={{ transform: place(play.step >= 2 ? play.to : play.from, "changes") }}>
            {part("changes", "changes")}
          </g>
          {/* It does not slide over: it stops on the one host and starts on the other. */}
          <g key={`vm ${at}`} className={`moves-vm${stopped ? " stopped" : ""}`} style={{ transform: place(at, "vm") }} data-testid="moves-vm" data-at={at}>
            {part(stopped ? "stopped" : "VM", "vm")}
          </g>
        </>
      ) : null}
    </svg>
  );
}
