// What the Starts page says while it is served by the shared GPU host instead of the Starts
// machine (docs/fleet/ARCHITECTURE.md, "The Starts host").

import type { StartsBoot, StartsHost } from "./protocol.ts";

export interface StartsNoticeInput {
  /** The coordinator has a Starts machine to launch. */
  startsClass: boolean;
  shortage: { since: number } | null;
  boot: StartsBoot | null;
  /** The starts a second the last Starts machine was set to. */
  machineRate: number | null;
  hosts: readonly StartsHost[];
  /** The host the page streams from, by name. */
  serving: string | null;
  /** The coordinator's clock, Unix ms. */
  now: number;
}

export interface StartsNotice {
  /** The sentences under the machine line. */
  line: string;
  /** The few words beside the rate. */
  short: string;
}

/** How far the Starts machine has got, by the coordinator's `starts_boot.step`. */
export const STARTS_BOOT_STEPS: Record<string, string> = {
  instance_pending: "waiting for EC2",
  booted: "booting",
  agent_connected: "starting the demo",
};

function elapsed(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  return s < 60 ? `${s} s` : `${Math.floor(s / 60)} min ${s % 60} s`;
}

export function startsNotice(i: StartsNoticeInput): StartsNotice | null {
  const host = i.hosts.find((h) => h.host === i.serving);
  if (!i.startsClass || host?.kind !== "gpu") return null;
  const cap = host.rate === null ? "" : `, up to ${host.rate.toLocaleString("en-US")} starts a second`;
  const base = `On the shared GPU host for now${cap}.`;
  const short = host.rate === null ? "shared host" : `shared host, up to ${host.rate.toLocaleString("en-US")}/s`;
  let rest: string;
  // The list is in the order a page tries: a Starts machine ahead of the serving host is one the
  // page is going to. One listed after it (a name missing in one address family) is not.
  const own = i.hosts.findIndex((h) => h.kind === "starts");
  if (own >= 0) {
    rest = own < i.hosts.indexOf(host) ? " The Starts machine is up; this page is moving to it." : " The Starts machine is up but not fully reachable yet, so the board stays here.";
  } else if (i.shortage !== null && i.boot === null) {
    rest = " EC2 has no spot machine for Starts right now; still trying.";
  } else {
    const step = i.boot === null ? undefined : STARTS_BOOT_STEPS[i.boot.step];
    const so = i.boot === null ? "" : `${step === undefined ? "" : `: ${step}`}, ${elapsed(i.now - i.boot.since)} so far`;
    const then = i.machineRate === null ? "" : ` That one does about ${i.machineRate.toLocaleString("en-US")} a second.`;
    rest = i.boot === null ? ` Its own machine is not up yet.${then}` : ` Its own machine is starting${so}.${then}`;
  }
  return { line: base + rest, short };
}
