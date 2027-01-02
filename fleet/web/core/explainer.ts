// The card each mode opens over its demo the first time a visitor comes to it: what is running, what
// to try, and what is notable. Every claim is from the code on main and its design documents:
//
// - wall: the renderer path-traces one procedural planet (fleet/renderer/README.md); fcvm GPUs are
//   passed through to their own VM on bare-metal hosts and a restart restores from a snapshot, the
//   other half gets GPUs from AWS at each restart: new EC2 machines from a prepared AMI
//   (docs/fleet/ARCHITECTURE.md, "Hosts and capacity", "EC2 tiles"), or a new Lambda environment on
//   a GPU instance already running (core/view.ts CAPTIONS.lambda); with no new arrival the GPU hosts are terminated and the recording
//   plays until an arrival wakes them (fleet/PROTOCOL.md, `fleet.power`; fleet/web/README.md).
// - phones: Android 15 built from AOSP (fleet/phone/aosp.xml) in the Android Emulator, itself QEMU
//   with KVM inside the phone VM, which has its GPU passed through (ARCHITECTURE.md, "The phone");
//   each host's phones are clones of one warm snapshot with Robot Park running (`--phone-snapshot`,
//   src/cli/args.rs; fleet/ami/host/warm-phone.sh); the zoom is shared (fleet/web/README.md).
// - potato: players are CPU-only VMs holding colour and counter in guest RAM; each catch steps the
//   colour and the coordinator checks it (core/landing.ts POTATO_CATCH_NOTE); a thrower is saved
//   with `snapshot create --stop`; only awake, waking or saving players hold one of the ring's K
//   CPUs; the hold shrinks a tenth a lap, Faster takes a fifth, Restart plays the size again, every
//   drop moves the ladder a rung (ARCHITECTURE.md, "Potato mode"; fleet/core/src/potato.rs).
// - windows: Firecracker has no firmware to boot Windows, so Cloud Hypervisor runs Windows Server
//   2025 evaluation (docs/fleet/windows-sandboxes.md, "Which VMM"); every sandbox of a host is a
//   clone of one idle logged-on desktop, read over Remote Desktop by the bridge
//   (src/fleet/agent/windows.rs, fleet/PROTOCOL.md "Windows bridge"); reset when a borrow ends.
// - minecraft: Pumpkin servers, many per core, each host's restored from one snapshot with the world
//   loaded and the bots joined; fork is `snapshot create` of a running server restored into the
//   next available server on its host; the game port is IPv6 only and Join names the version
//   (src/fleet/agent/minecraft.rs, docs/fleet/minecraft.md, core/minecraft.ts).
// - pages: core/pages-text.ts, which holds the owner's words for the mode.
// - starts: src/fleet/starts.rs (a clone per flip, PING with a fresh nonce over vsock, HMAC-checked
//   PONG, teardown; Remember's GET, SET and snapshot per step; Paint launches a VM per painted
//   flap) and the agent pausing launches with no viewer (`--starts-image`, src/cli/args.rs); the
//   receipt hint is app/_wall/Starts.tsx's.
// - moves: docs/fleet/moves.md (one VM, two hosts, `snapshot create --move --overlay`, two proxies,
//   one connection in and one out) and docs/proxy.md (the VM's address does not change; a proxy
//   can be restarted or upgraded while VMs run).
//
// core/test/explainer.test.ts holds every card to its bounds and the cookie to its format.

import { EC2_COMPARISON } from "./flags.ts";
import { SHARED_LINE } from "./landing.ts";

/** The eight views of the page, as `?mode=` names them; anything else is the wall. */
export const EXPLAINER_MODES = ["wall", "phones", "potato", "windows", "minecraft", "pages", "starts", "moves"] as const;
export type ExplainerMode = (typeof EXPLAINER_MODES)[number];

export function isExplainerMode(s: unknown): s is ExplainerMode {
  return typeof s === "string" && (EXPLAINER_MODES as readonly string[]).includes(s);
}

/** The mode a `?mode=` value shows, as page.tsx decides it. */
export function explainerModeOf(param: string | string[] | undefined): ExplainerMode {
  return isExplainerMode(param) ? param : "wall";
}

export interface Explainer {
  title: string;
  /** What is running, in short paragraphs. */
  body: readonly string[];
  /** The list's heading, and what to try (for Starts, its three modes and what to do in each). */
  listTitle: string;
  list: readonly string[];
}

/** Over every card's paragraphs: what fcvm is, for a visitor who has never heard of it. */
export const LEAD = SHARED_LINE;
export const CLOSE = "Close";
/** The top row's control that opens the card again. */
export const REOPEN = "About this demo";

const TRY = "Try";

/** The wall's card, with or without the comparison with AWS's GPUs (core/flags.ts). */
export function wallExplainer(comparison: boolean): Explainer {
  return {
    title: "The wall",
    body: [
      `This is one live picture of a planet, each tile drawn by its own NVIDIA GPU. ${comparison ? "Left: each" : "Each"} GPU is passed through to its own fcvm VM on bare-metal EC2; a restart restores a fresh VM from a snapshot.`,
      ...(comparison ? ["Right: the same renderer on GPUs AWS provides at each restart: new EC2 machines from an image, or Lambda environments on GPU instances already running."] : []),
      "With no new visitor for a while, the GPU hosts are turned off. The next visitor wakes them; a video plays meanwhile.",
    ],
    listTitle: TRY,
    list: [
      comparison ? "Press Restart all and compare how long each half takes to return." : "Press Restart all and see how long the GPUs take to return.",
      "On desktop, where offered, borrow a GPU with your own camera.",
      "Open Direct the scene to write a word into the picture.",
    ],
  };
}

export const EXPLAINERS: Readonly<Record<ExplainerMode, Explainer>> = {
  wall: wallExplainer(EC2_COMPARISON),
  phones: {
    title: "Phones",
    body: [
      "Each phone is Android 15, built from Google's open-source Android code (AOSP), in the Android Emulator. The emulator is itself a VM, running inside the phone's own fcvm VM, which has an NVIDIA GPU passed through for it to draw on.",
      "Every phone on a host is restored from one snapshot of a phone with its app, Robot Park, already running. Together the phones draw one scene.",
    ],
    listTitle: TRY,
    list: [
      "Zoom out to see each phone's whole screen. Everyone watching sees the zoom.",
      "Open a phone to see how long its restore took.",
      "Take over a phone for a short time: fixed actions, and taps inside the app.",
    ],
  },
  potato: {
    title: "Hot potato",
    body: [
      "Each player is a CPU-only fcvm VM that keeps its colour and catch count only in memory. The ball is a network message between VMs, and each catch steps the colour to prove the memory survived.",
      "After a throw, fcvm snapshots the player and stops it. Only players awake, waking or being saved hold one of the ring's fixed CPUs, so it fits several players per CPU.",
      "Each player holds the ball for a set time, which shrinks a tenth each lap until a player is not restored in time. Then the ball drops and play moves to the next ring size.",
    ],
    listTitle: TRY,
    list: ["Press Faster to cut the hold by a fifth.", "Press Restart to start this ring size again."],
  },
  windows: {
    title: "Windows",
    body: [
      "Each tile is a Windows Server 2025 evaluation desktop in its own VM, with no GPU. fcvm usually runs VMs on Firecracker, which has no firmware to boot Windows, so these run on Cloud Hypervisor.",
      "Every sandbox on a host is restored from one snapshot of an idle, logged-on desktop. A program on the host reads each desktop over Remote Desktop and streams it here as video.",
    ],
    listTitle: TRY,
    list: [
      "Click a tile to throw its sandbox away and restore a fresh one. Its timer runs from your click to the new desktop's first frame.",
      "Take over a sandbox for fixed actions. Nothing you type reaches Windows, and the sandbox is reset when the borrow ends.",
    ],
  },
  minecraft: {
    title: "Minecraft",
    body: [
      "Each tile is a Minecraft server in its own fcvm VM: Pumpkin, a Java Edition server written in Rust, with bots that walk about and build. A host runs many servers per CPU core.",
      "Every server on a host is restored from one snapshot taken with its world loaded and its bots joined. This page draws each world in 3D from the server's map data.",
    ],
    listTitle: TRY,
    list: [
      "Fork snapshots a running server and restores the copy into the next available server on its host. The two worlds start the same, then drift apart.",
      "Take over a server to drive one of its bots.",
      "With Minecraft Java Edition and an IPv6 connection, join a server: Join gives the address and the version.",
    ],
  },
  pages: {
    title: "One VM per page",
    body: [
      "This compares two ways to render the same web pages, on one host with no GPU.",
      "Left: each render restores a new fcvm VM from a snapshot of our running Chromium build, renders one page and discards the VM. Right: Cloudflare's Kitesurf engine, a release build on workerd (the open-source Workers runtime), kept warm.",
      "Each side gets the same number of pinned CPUs and adds renders in flight until its CPUs are full or render time spikes. The pages are the ones Cloudflare published Kitesurf figures for, captured once and replayed from the host.",
    ],
    listTitle: TRY,
    list: [
      "Add text or a transform to every page before it renders. Tilt applies on the left only.",
      "Open Setup to see how each side is configured.",
    ],
  },
  starts: {
    title: "Starts",
    body: [
      "This board has 1,000 flaps. A flap flips only after an fcvm VM started for it has answered.",
      "Each start restores a VM from a snapshot, sends it a fresh challenge over its host socket (vsock), checks the keyed hash (HMAC) on its reply and tears the VM down. VMs start only while a viewer is connected.",
    ],
    listTitle: "Its three modes",
    list: [
      "Ping: every flip is one such start. Tap a flap to see its VM's receipt.",
      "Remember: some flaps each follow a chain of VMs. Each VM restores the previous one's snapshot, checks the colour and hash in its memory, and writes the next.",
      "Show: animations in which every changed flap runs a VM. In Paint, each flap you click gets its own VM.",
    ],
  },
  moves: {
    title: "Migrate",
    body: [
      "One fcvm VM runs on one of two hosts. A migration stops it, sends what changed since a snapshot that both hosts hold, and starts it on the other host.",
      "Your browser has a connection into the VM, and the VM has one out to a server on the internet. Both go through fcvm's proxy, which keeps the VM's address the same wherever it runs.",
    ],
    listTitle: TRY,
    list: [
      "Press Migrate now and see how long the connections are silent.",
      "Press Upgrade a proxy or Kill a proxy. A second proxy takes over the traffic.",
    ],
  },
};

/** Every sentence a card shows, in order: the lead, the paragraphs, the list. */
export function explainerText(mode: ExplainerMode): string[] {
  const e = EXPLAINERS[mode];
  return [e.title, LEAD, ...e.body, e.listTitle, ...e.list, CLOSE];
}

// ---- the cookie ------------------------------------------------------------------------------

/**
 * A dismissed mode is remembered in a first-party cookie of its own, `fleet_explained_<mode>=1`
 * (`fleet_explained_phones=1`). Writing one mode's cookie never rewrites another's, so two
 * dismissals whose writes arrive out of order cannot undo each other. The cookies carry nothing
 * else and are read only by page.tsx, which leaves a dismissed mode's card out of the server's HTML.
 */
export const EXPLAINER_COOKIE_PREFIX = "fleet_explained_";
export const EXPLAINER_COOKIE_MAX_AGE_S = 365 * 24 * 60 * 60;
/** The one value the page writes. Any other value is not a dismissal. */
const DISMISSED = "1";

export function explainerCookieName(mode: ExplainerMode): string {
  return `${EXPLAINER_COOKIE_PREFIX}${mode}`;
}

/** The cookie that remembers `mode`, as the server's Set-Cookie and as `document.cookie` is assigned it: first-party, the whole site, a year, Lax, and Secure over HTTPS. */
export function explainedCookie(mode: ExplainerMode, opts: { secure: boolean }): string {
  return `${explainerCookieName(mode)}=${DISMISSED}; Path=/; Max-Age=${EXPLAINER_COOKIE_MAX_AGE_S}; SameSite=Lax${opts.secure ? "; Secure" : ""}`;
}

/** The dismissed modes, given a lookup of a cookie's value by name (Next's `cookies()`). */
export function explainedFrom(get: (name: string) => string | undefined): Set<ExplainerMode> {
  return new Set(EXPLAINER_MODES.filter((m) => get(explainerCookieName(m)) === DISMISSED));
}

/** The dismissed modes in a `Cookie` header or `document.cookie` string. */
export function explainedFromCookieHeader(header: string): Set<ExplainerMode> {
  const jar = new Map<string, string>();
  for (const part of header.split(";")) {
    const eq = part.indexOf("=");
    if (eq < 0) continue;
    const name = part.slice(0, eq).trim();
    if (!jar.has(name)) jar.set(name, part.slice(eq + 1).trim());
  }
  return explainedFrom((name) => jar.get(name));
}

/**
 * Whether a mode's card opens on its own. `FLEET_EXPLAINERS=closed` keeps every card closed until
 * the top row's control opens it (a screen nobody dismisses cards on; the e2e suites of the modes
 * themselves).
 */
export function explainerOpensItself(mode: ExplainerMode, dismissed: ReadonlySet<ExplainerMode>, setting: string | undefined): boolean {
  return setting !== "closed" && !dismissed.has(mode);
}
