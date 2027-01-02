"use client";

// Moves mode (`?mode=moves`, docs/fleet/moves.md): a VM that hops between two machines while two
// connections stay open, drawn from the director's state and counted at the connections' ends.
// Every word and number comes from core/moves.ts.

import { useEffect, useState, useSyncExternalStore } from "react";
import type { MovesUrls, MovesView, ProxyView, StepKind } from "../../core/moves.ts";
import { addressIn, isAddress, seconds, vmName } from "../../core/moves.ts";
import { ModeSwitch } from "./ModeSwitch.tsx";
import { MovesClient } from "./moves-client.ts";
import { useMedia } from "./hooks.ts";
import "./moves.css";

const BUTTONS: Readonly<Record<StepKind, string>> = { move: "Move it now", upgrade: "Upgrade a proxy", kill: "Kill a proxy" };

/** The bar that is as tall as the chart. */
const TALLEST_MS = 2000;

/**
 * The public IPv4 address that `name` leads to, or null when nobody says. A page cannot ask the browser's own resolver,
 * so this asks Cloudflare's over HTTPS, which answers any origin.
 */
async function publicAddress(name: string): Promise<string | null> {
  if (isAddress(name)) return name;
  try {
    const answer = await fetch(`https://cloudflare-dns.com/dns-query?name=${encodeURIComponent(name)}&type=A`, { headers: { accept: "application/dns-json" } });
    return answer.ok ? addressIn(await answer.json()) : null;
  } catch {
    return null;
  }
}

const subscribeHidden = (fn: () => void) => {
  document.addEventListener("visibilitychange", fn);
  return () => document.removeEventListener("visibilitychange", fn);
};

export function Moves({ urls, showStarts }: { urls: MovesUrls; showStarts: boolean }) {
  const [client] = useState(() => new MovesClient());
  useEffect(() => client.start(urls), [client, urls.director, urls.vm]);
  const [address, setAddress] = useState(() => vmName(urls));
  useEffect(() => {
    let here = true;
    void publicAddress(vmName(urls)).then((found) => here && found !== null && setAddress(found));
    return () => void (here = false);
  }, [urls.vm]);
  const view = useSyncExternalStore(client.subscribe, client.snapshot, () => client.initial);
  const hidden = useSyncExternalStore(subscribeHidden, () => document.visibilityState === "hidden", () => false);
  return (
    <main className="moves-page" data-testid="moves" data-hidden={hidden ? "true" : undefined}>
      <header className="top-bar moves-top">
        <ModeSwitch current="moves" showStarts={showStarts} />
      </header>
      <div className="moves-body">
        <h1>This VM keeps moving and its connections stay open.</h1>
        <p className="moves-lead">Your browser is connected to a VM that hops between two machines. Each hop stops it, sends what changed and starts it on the other one.</p>
        <p className="moves-address" data-testid="moves-address">
          The VM&rsquo;s public address, on either machine: <b>{address}</b>
        </p>
        <Stage view={view} />
        <div className="moves-bar">
          {view.actions.map((a) => (
            <button key={a.kind} type="button" className={a.kind === "move" ? "go" : undefined} disabled={a.disabled} data-testid={`moves-${a.kind}`} onClick={() => client.ask(a.kind)}>
              {BUTTONS[a.kind]}
            </button>
          ))}
          <p className="moves-next" role="status" data-testid="moves-next">
            {view.next}
          </p>
        </div>
        <div className="moves-notes" role="status" data-testid="moves-notes">
          {view.notes.map((n) => (
            <p key={n}>{n}</p>
          ))}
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
            <h2>Silent for, each time</h2>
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
      </div>
    </main>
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
  host: readonly [Box, Box];
  vm: readonly [number, number];
  hostName: (n: string) => string;
}

const WIDE: Shape = {
  w: 1132,
  h: 452,
  you: [40, 8, 300, 62],
  server: [792, 8, 300, 62],
  proxy: [
    [226, 150, 250, 84],
    [656, 150, 250, 84],
  ],
  host: [
    [40, 300, 500, 140],
    [592, 300, 500, 140],
  ],
  vm: [190, 56],
  hostName: (n) => `Machine ${n}`,
};
const NARROW: Shape = {
  w: 400,
  h: 520,
  you: [6, 6, 180, 62],
  server: [214, 6, 180, 62],
  proxy: [
    [6, 156, 180, 84],
    [214, 156, 180, 84],
  ],
  host: [
    [6, 330, 180, 176],
    [214, 330, 180, 176],
  ],
  vm: [150, 62],
  hostName: (n) => n,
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

function Stage({ view }: { view: MovesView }) {
  // Its text has the size that moves.css gives it only at its full width.
  const wide = useMedia("(min-width: 1180px)");
  const s = wide ? WIDE : NARROW;
  const through = s.proxy[view.carrier]!;
  const hostIndex = view.vmAt === "b" ? 1 : 0;
  const host = s.host[hostIndex];
  const vmX = mid(host) - s.vm[0] / 2;
  const vmY = bottom(host) - s.vm[1] - 16;
  const x = mid(host);
  const wires = [
    ...[s.you, s.server].flatMap((e) => s.proxy.map((p) => curve(mid(e), bottom(e), mid(p), p[1]))),
    ...s.proxy.flatMap((p) => s.host.map((h) => curve(mid(p), bottom(p), mid(h), h[1]))),
  ];
  const known = view.vmAt !== null;
  return (
    <svg className={`moves-stage${wide ? "" : " narrow"}`} viewBox={`0 0 ${s.w} ${s.h}`} role="img" aria-label={view.aria} data-testid="moves-stage">
      {wires.map((d) => (
        <path key={d} className="wire" d={d} />
      ))}
      {s.host.map((h) => (
        <rect key={h[0]} className="box" x={h[0]} y={h[1]} width={h[2]} height={h[3]} rx={12} />
      ))}
      {known ? (
        <>
          <g className={view.inWaiting ? "wait" : undefined}>
            <path className="flow" d={curve(mid(s.you) - 5, bottom(s.you), mid(through) - 7, through[1])} />
            <path className="flow" d={curve(mid(through) - 7, bottom(through), x - 7, vmY)} />
          </g>
          <g className={view.outWaiting ? "wait" : undefined}>
            <path className="flow back" d={curve(mid(s.server) + 5, bottom(s.server), mid(through) + 7, through[1])} />
            <path className="flow back" d={curve(mid(through) + 7, bottom(through), x + 7, vmY)} />
          </g>
        </>
      ) : null}
      <Named box={s.you} title="You" lines={["this browser"]} />
      <Named box={s.server} title="A server" lines={["on the internet"]} />
      {view.proxies.map((p, i) => (
        <Named key={p.label} box={s.proxy[i]!} title={p.label} lines={p.build ? [p.state, p.build] : [p.state]} kind={proxyKind(p)} />
      ))}
      {(["a", "b"] as const).map((h, i) => (
        <g key={h}>
          <text x={s.host[i]![0] + (wide ? 20 : 12)} y={s.host[i]![1] + 30}>
            {s.hostName(h.toUpperCase())}
          </text>
          {view.hosts === null || !view.hosts[h] ? (
            <text className="small" x={s.host[i]![0] + (wide ? 20 : 12)} y={s.host[i]![1] + 54}>
              {view.hosts === null ? "not known yet" : "cannot be reached"}
            </text>
          ) : null}
        </g>
      ))}
      {known ? (
        // A new layout draws the VM afresh: it does not slide there from the old one's place.
        <g key={wide ? "wide" : "narrow"} className={`moves-vm${view.moving ? " moving" : ""}`} style={{ transform: `translate(${vmX}px, ${vmY}px)` }} data-testid="moves-vm" data-at={view.vmAt}>
          <rect width={s.vm[0]} height={s.vm[1]} rx={9} />
          <text x={s.vm[0] / 2} y={s.vm[1] / 2 + 7} textAnchor="middle">
            {view.moving ? "moving" : "your VM"}
          </text>
        </g>
      ) : null}
    </svg>
  );
}
