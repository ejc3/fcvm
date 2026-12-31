// The video shown while the fleet is asleep or waking, with a badge that says what
// it is: a recording of the real wall, or a video rendered ahead of time. Every
// file name, date and number of it comes from /media/wall-reel.json.

import * as fmt from "./format.ts";

/** Cloudflare's limit for one static asset (a file at it or over is not deployed). */
export const MAX_MEDIA_BYTES = 25 * 2 ** 20;

export type ReelKind = "recorded" | "rendered";

export interface ReelSource {
  src: string;
  /** The full MIME type, codecs included, so the browser skips what it cannot decode. */
  type: string;
}

/** One picture size, in one or more encodings. */
export interface ReelTier {
  /** The video's height in pixels. */
  height: number;
  /** The bits a second its largest file needs. */
  bps: number;
  /** File names beside wall-reel.json. */
  files: ReelSource[];
}

/** What /media/wall-reel.json says about the video. */
export interface ReelMeta {
  kind: ReelKind;
  /** When it was recorded or rendered, Unix ms. */
  recorded_at: number;
  duration_s: number;
  /** The numbers measured in a recording, or null when it shows no race. */
  measured: { gpus: number; fcvm_ms: number; ec2_ms: number | null } | null;
  /** The video's first frame, a file name beside wall-reel.json. */
  poster: string;
  tiers: ReelTier[];
}

const num = (x: unknown): number | null => (typeof x === "number" && Number.isFinite(x) ? x : null);
const record = (x: unknown): Record<string, unknown> | null => (typeof x === "object" && x !== null && !Array.isArray(x) ? (x as Record<string, unknown>) : null);
/** A plain file name: nothing that reaches outside the media directory. */
const fileName = (x: unknown): string | null => (typeof x === "string" && /^[A-Za-z0-9_-][A-Za-z0-9._-]*$/.test(x) ? x : null);

function parseTier(v: unknown): ReelTier | null {
  const o = record(v);
  if (o === null) return null;
  const height = num(o["height"]);
  const bps = num(o["bps"]);
  const list = o["files"];
  if (height === null || height <= 0 || bps === null || bps <= 0 || !Array.isArray(list) || list.length === 0) return null;
  const files: ReelSource[] = [];
  for (const f of list) {
    const src = fileName(record(f)?.["src"]);
    const type = record(f)?.["type"];
    if (src === null || typeof type !== "string" || type === "") return null;
    files.push({ src, type });
  }
  return { height, bps, files };
}

/** Read wall-reel.json; null for anything that is not that shape (no video then). */
export function parseReelMeta(v: unknown): ReelMeta | null {
  const o = record(v);
  if (o === null) return null;
  const kind = o["kind"];
  const at = num(o["recorded_at"]);
  const dur = num(o["duration_s"]);
  const poster = fileName(o["poster"]);
  if ((kind !== "recorded" && kind !== "rendered") || at === null || dur === null || poster === null) return null;
  if (!Array.isArray(o["tiers"]) || o["tiers"].length === 0) return null;
  const tiers: ReelTier[] = [];
  for (const t of o["tiers"]) {
    const tier = parseTier(t);
    if (tier === null) return null;
    tiers.push(tier);
  }
  if (o["measured"] === undefined) return null;
  const m = record(o["measured"]);
  let measured: ReelMeta["measured"] = null;
  if (m !== null) {
    const g = num(m["gpus"]);
    const f = num(m["fcvm_ms"]);
    const e = num(m["ec2_ms"]);
    // A recording of a wall with no EC2 half has no EC2 time.
    if (g !== null && f !== null) measured = { gpus: g, fcvm_ms: f, ec2_ms: e };
  }
  return { kind, recorded_at: at, duration_s: dur, measured, poster, tiers };
}

/** What a viewer's browser says about the box the video fills and its connection. */
export interface TierInput {
  /** As high as the video gets, CSS pixels: on a phone, turned on its side. */
  cssHeight: number;
  dpr: number;
  saveData: boolean;
  /** navigator.connection.downlink in Mbit/s, or null where the browser gives none. */
  downlinkMbps: number | null;
}

/** The height a browser asking to save data is held to. */
const SAVE_DATA_HEIGHT = 720;
/** Finer than this many device pixels to a CSS pixel (phones have 3) nobody sees the difference. */
const MAX_DPR = 2;
/** Chrome reports no downlink above this, so a reading here says nothing about the limit. */
const DOWNLINK_CAP_MBPS = 10;

/**
 * The smallest tier that covers the box in device pixels (two to a CSS pixel at most), else the tallest; held to 720 when
 * saving data, then stepped down while the downlink is under what the tier needs.
 */
export function pickTier(tiers: readonly ReelTier[], i: TierInput): ReelTier {
  const up = [...tiers].sort((a, b) => a.height - b.height);
  // Half a pixel of slack: a laid-out box is rarely a whole number.
  const need = i.cssHeight * Math.min(i.dpr, MAX_DPR) - 0.5;
  let at = up.findIndex((t) => t.height >= need);
  if (at < 0) at = up.length - 1;
  if (i.saveData) while (at > 0 && up[at]!.height > SAVE_DATA_HEIGHT) at--;
  if (i.downlinkMbps !== null && i.downlinkMbps < DOWNLINK_CAP_MBPS) while (at > 0 && up[at]!.bps > i.downlinkMbps * 1e6) at--;
  return up[at]!;
}

const under = (base: string, name: string): string => `${base.replace(/\/$/, "")}/${name}`;

/** The video's first frame. */
export function reelStill(base: string, meta: ReelMeta): string {
  return under(base, meta.poster);
}

const captions = (base: string) => under(base, "wall-reel.vtt");

/** Every file under /media the page can ask for, given this metadata (scripts/media-check.ts). */
export function reelFiles(base: string, meta: ReelMeta): ReelSource[] {
  return [
    ...meta.tiers.flatMap((t) => t.files.map((f) => ({ src: under(base, f.src), type: f.type }))),
    { src: reelStill(base, meta), type: "image/jpeg" },
    { src: captions(base), type: "text/vtt" },
  ];
}

export interface ReelView {
  /** On screen: the fleet is asleep or waking, or the crossfade to the live image is not done. */
  show: boolean;
  /** The live image is whole: fade the video out. */
  leaving: boolean;
  /** Start playing at once; otherwise show the poster and a button. */
  autoplay: boolean;
  /** The files of the tier for this box; empty until the metadata is read. */
  sources: ReelSource[];
  /** The metadata could not be read: there is no video. */
  missing: boolean;
  track: { src: string; label: string; lang: string };
  /**
   * "◉ RECORDING · 22 Oct 2026, 23:14 UTC" or "◉ PRE-RENDERED · ...", "● LIVE" once the live
   * image is whole, "" without the metadata.
   */
  badge: string;
  /** What a recording shows, from its measured numbers, or "". */
  caption: string;
  play: string;
  /** Why it does not play by itself, next to the button. */
  manualNote: string;
}

export interface ReelInput {
  /** Where /media is served from: "/media" on the page's origin, or a full URL. */
  base: string;
  /** undefined while it is being read, null when it could not be. */
  meta: ReelMeta | null | undefined;
  /** asleep, waking, or awake. */
  power: string;
  reelOn: boolean;
  allLive: boolean;
  reducedMotion: boolean;
  saveData: boolean;
  /** As high as the video's box gets, CSS pixels (TierInput), and the screen's device pixel ratio. */
  boxHeight: number;
  dpr: number;
  downlinkMbps: number | null;
}

const AV1 = /codecs="?av01/;

export function reelView(i: ReelInput): ReelView {
  const sleeping = i.power !== "awake";
  const m = i.meta;
  const rendered = m?.kind === "rendered";
  const tier = m ? pickTier(m.tiers, { cssHeight: i.boxHeight, dpr: i.dpr, saveData: i.saveData, downlinkMbps: i.downlinkMbps }) : null;
  // The browser takes the first source it can play (orderForDecoder put them in order).
  const files = tier?.files ?? [];
  return {
    show: sleeping || i.reelOn,
    leaving: !sleeping && i.allLive,
    autoplay: !i.reducedMotion && !i.saveData,
    sources: files.map((f) => ({ src: under(i.base, f.src), type: f.type })),
    missing: m === null,
    track: { src: captions(i.base), label: "English", lang: "en" },
    badge: !sleeping && i.allLive ? "● LIVE" : !m ? "" : `◉ ${rendered ? "PRE-RENDERED" : "RECORDING"} · ${fmt.utcDate(m.recorded_at)}`,
    caption:
      rendered || !m?.measured
        ? ""
        : `In this recording ${fmt.count(m.measured.gpus, "GPU", "GPUs")} restart: fcvm is back in ${fmt.seconds(m.measured.fcvm_ms)}${m.measured.ec2_ms === null ? "" : `, EC2 in ${fmt.seconds(m.measured.ec2_ms)}`}.`,
    play: rendered ? "Play the video" : "Play the recording",
    manualNote: i.reducedMotion ? "Not started by itself, as your device asks for less motion." : "Not started by itself, as your browser asks to save data.",
  };
}

/** What a browser says about playing one file (navigator.mediaCapabilities.decodingInfo). */
export type DecoderCheck = (video: { contentType: string; width: number; height: number; bitrate: number; framerate: number }) => Promise<{ supported: boolean; powerEfficient: boolean }>;

/**
 * Each tier's files in the order to offer them: AV1 first where the browser says it decodes that
 * size power-efficiently, else H.264 first. A browser takes the first file it can play at all,
 * and Chrome plays AV1 in software where the machine has no decoder for it, which at 2160 lines
 * drains a laptop. A check still open when `late` resolves counts as a no.
 */
export async function orderForDecoder(meta: ReelMeta, check: DecoderCheck | undefined, late: Promise<unknown>): Promise<ReelMeta> {
  const efficient = async (t: ReelTier, f: ReelSource): Promise<boolean> => {
    if (check === undefined) return false;
    try {
      const width = Math.round((t.height * 16) / 9);
      const info = await Promise.race([check({ contentType: f.type, width, height: t.height, bitrate: t.bps, framerate: 30 }), late.then(() => null)]);
      return info !== null && info.supported && info.powerEfficient;
    } catch {
      return false;
    }
  };
  const tiers = await Promise.all(
    meta.tiers.map(async (t) => {
      const av1 = t.files.filter((f) => AV1.test(f.type));
      const rest = t.files.filter((f) => !AV1.test(f.type));
      const first = av1.length > 0 && (await efficient(t, av1[0]!));
      return { ...t, files: first ? [...av1, ...rest] : [...rest, ...av1] };
    }),
  );
  return { ...meta, tiers };
}
