// Records public/media/wall-reel.{mp4,webm,vtt,json} and wall-reel-poster.jpg: the live staging wall's image alone, 1280x720,
// 26 s, muted. Run by hand when the reel should be redone; CI does not run it.
//
//   node scripts/record-reel.ts [origin]          (default https://stage.fcvm.dev)
//
// Needs ffmpeg on the PATH and, for an origin behind Cloudflare Access, CF_ACCESS_CLIENT_ID and
// CF_ACCESS_CLIENT_SECRET (the agents' service token). The headers go to <origin> only: each request
// to it is fetched inside a route handler with redirects off, and no trace or HAR is recorded.
// (The route handler does not cover WebSockets: the tiles arrive through whichever of the page's
// stream paths its own fallback settles on.)
//
// The page opens and wakes the fleet; the recorder waits until the wall is awake and every tile
// has a frame, hides every overlay the page draws (HIDDEN_SELECTORS in reel-overlays.ts), then
// records the canvas for DURATION_S. The recording before the overlays went is cut off.

import { spawnSync } from "node:child_process";
import { copyFileSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { chromium } from "@playwright/test";
import { HIDE_CSS } from "./reel-overlays.ts";
import { EXPLAINER_MODES, explainerCookieName } from "../core/explainer.ts";
import { MAX_MEDIA_BYTES, type ReelMeta } from "../core/reel.ts";

const DURATION_S = 26;
const SETTLE_S = 5; // after the overlays are hidden, before the clip starts
const PAD_S = 2; // recorded after the clip ends
const origin = (process.argv[2] ?? "https://stage.fcvm.dev").replace(/\/$/, "");
const outDir = new URL("../public/media/", import.meta.url).pathname;
const id = process.env.CF_ACCESS_CLIENT_ID;
const secret = process.env.CF_ACCESS_CLIENT_SECRET;
const access: Record<string, string> = id && secret ? { "CF-Access-Client-Id": id, "CF-Access-Client-Secret": secret } : {};

const work = mkdtempSync(join(tmpdir(), "reel-"));
const browser = await chromium.launch();
const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 }, recordVideo: { dir: work, size: { width: 1280, height: 720 } } });
await ctx.route(`${origin}/**`, async (route) => {
  const r = await route.fetch({ headers: { ...route.request().headers(), ...access }, maxRedirects: 0 });
  await route.fulfill({ response: r });
});
// The wall's explainer card is the page's, drawn over the scene: the reel's browser has dismissed
// every card, so the page's HTML holds none (app/_wall/Explainer.tsx).
await ctx.addCookies(EXPLAINER_MODES.map((m) => ({ name: explainerCookieName(m), value: "1", url: origin, sameSite: "Lax" as const })));
const t0 = Date.now(); // Playwright starts the video inside newPage
/** A refusal: close the browser (it would keep the process alive), remove the work files, exit 1. */
async function die(message: string): Promise<never> {
  await browser.close().catch(() => undefined);
  rmSync(work, { recursive: true, force: true });
  console.error(`record-reel: ${message}`);
  process.exit(1);
}
const page = await ctx.newPage();
await page.goto(`${origin}/`);

// Awake with every tile live: the recording over the canvas has gone, the canvas is painted, no dark tile is left.
await page.waitForFunction(
  () =>
    document.querySelector('[data-testid="reel"]') === null &&
    document.querySelector("canvas.frames.painted") !== null &&
    document.querySelector('[data-testid="frames"]') !== null &&
    document.querySelectorAll('[data-testid^="dark-"]').length === 0 &&
    /\d+ × Tesla/.test(document.querySelector('[data-testid="spec"]')?.textContent ?? ""),
  undefined,
  { timeout: 15 * 60_000 },
);
// In broadcast mode the scene is a video, not the canvas: not what this records.
if ((await page.locator('[data-testid="broadcast-latency"]').count()) > 0) await die("the wall is in broadcast mode; the reel is the canvas");
const gpus = Number(/(\d+) × Tesla/.exec((await page.locator('[data-testid="spec"]').textContent()) ?? "")?.[1]);
await page.addStyleTag({ content: HIDE_CSS });
// Nothing but the scene is drawn: no element other than the canvas (and containers with nothing in them)
// is displayed with text, an image, a video, an svg or a control and a box on screen. A walk over the DOM
// by computed style, not a hit test, so an overlay with pointer-events none (most of the page's) is seen
// too, and so is one that is not in the list.
const stray = await page.evaluate(() => {
  const found = new Set<string>();
  const drawn = ["IMG", "VIDEO", "SVG", "BUTTON", "INPUT", "A"];
  for (const e of document.body.querySelectorAll("*")) {
    if (["CANVAS", "SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE"].includes(e.tagName.toUpperCase())) continue;
    const own = [...e.childNodes].some((n) => n.nodeType === 3 && (n.textContent ?? "").trim() !== "");
    if (!own && !drawn.includes(e.tagName.toUpperCase())) continue;
    const cs = getComputedStyle(e);
    const r = e.getBoundingClientRect();
    if (cs.display === "none" || cs.visibility !== "visible" || Number(cs.opacity) === 0) continue;
    if (e.getClientRects().length === 0 || r.width < 2 || r.height < 2) continue;
    if (r.right <= 0 || r.bottom <= 0 || r.left >= 1280 || r.top >= 720) continue;
    found.add(`${e.tagName}.${typeof e.className === "string" ? e.className : ""}`);
  }
  return [...found].slice(0, 10);
});
if (stray.length > 0) await die(`something other than the scene is drawn: ${stray.join(", ")}`);
// Tiles still fading in, or drawn dimmed while their frames catch up, are not in the DOM: hold, then cut.
await page.waitForTimeout(SETTLE_S * 1000);
const startS = (Date.now() - t0) / 1000;
const recordedAt = Date.now();
await page.waitForTimeout(DURATION_S * 1000 + PAD_S * 1000);
// The wall can be switched to broadcast for every viewer meanwhile: that is not the canvas.
if ((await page.locator('[data-testid="broadcast-latency"]').count()) > 0) await die("the wall went to broadcast mode while recording");
await ctx.close();
const raw = await page.video()!.path();
await browser.close();

function ffmpeg(args: string[]): void {
  const r = spawnSync("ffmpeg", ["-y", "-loglevel", "error", "-ss", String(startS), "-i", raw, "-t", String(DURATION_S), "-an", "-vf", "scale=1280:720,fps=30", ...args], { stdio: "inherit" });
  if (r.status !== 0) throw new Error("ffmpeg failed");
}
const mp4 = join(work, "wall-reel.mp4");
const webm = join(work, "wall-reel.webm");
const KBPS = process.env.REEL_KBPS ?? "560";
ffmpeg(["-c:v", "libx264", "-preset", "slow", "-profile:v", "high", "-pix_fmt", "yuv420p", "-b:v", `${KBPS}k`, "-maxrate", `${Number(KBPS) * 2}k`, "-bufsize", `${Number(KBPS) * 4}k`, "-movflags", "+faststart", mp4]);
ffmpeg(["-c:v", "libvpx-vp9", "-b:v", `${KBPS}k`, "-crf", "34", "-row-mt", "1", "-pix_fmt", "yuv420p", webm]);
// Checked before anything in public/media is touched.
for (const f of [mp4, webm]) {
  const r = spawnSync("ffprobe", ["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", f]);
  if (r.status !== 0) throw new Error("ffprobe failed");
  const d = Number(r.stdout.toString());
  if (Math.abs(d - DURATION_S) > 0.2) throw new Error(`${f} is ${d} s, want ${DURATION_S}`);
  if (statSync(f).size >= MAX_MEDIA_BYTES) throw new Error(`${f} is over Cloudflare's 25 MiB asset limit`);
}
// The clip's first frame: the still the page shows under it.
const poster = join(work, "wall-reel-poster.jpg");
if (spawnSync("ffmpeg", ["-y", "-loglevel", "error", "-i", mp4, "-frames:v", "1", "-q:v", "3", poster], { stdio: "inherit" }).status !== 0) throw new Error("ffmpeg failed");
/** The H.264 level ffmpeg chose, for the codecs string (High profile is asked for above). */
const probed = spawnSync("ffprobe", ["-v", "error", "-select_streams", "v", "-show_entries", "stream=level", "-of", "csv=p=0", mp4]);
const level = Number(probed.stdout.toString());
if (probed.status !== 0 || !(level > 0)) throw new Error("ffprobe failed");
for (const f of [mp4, webm, poster]) copyFileSync(f, join(outDir, basename(f)));
const meta: ReelMeta = {
  kind: "recorded",
  recorded_at: recordedAt,
  duration_s: DURATION_S,
  measured: null,
  poster: basename(poster),
  tiers: [
    {
      height: 720,
      bps: Math.ceil((Math.max(statSync(mp4).size, statSync(webm).size) * 8) / DURATION_S),
      files: [
        { src: basename(mp4), type: `video/mp4; codecs="avc1.6400${level.toString(16).padStart(2, "0")}"` },
        // VP9 profile 0, level 3.1 (720p30), 8 bits.
        { src: basename(webm), type: 'video/webm; codecs="vp09.00.31.08"' },
      ],
    },
  ],
};
writeFileSync(`${outDir}wall-reel.json`, JSON.stringify(meta) + "\n");
const mmss = `00:${String(DURATION_S).padStart(2, "0")}.000`;
writeFileSync(
  `${outDir}wall-reel.vtt`,
  `WEBVTT\n\n00:00.000 --> ${mmss}\nThe live wall: ${gpus} Tesla T4 GPUs path-tracing the same scene, fcvm restored from a snapshot on the left, EC2 launched from an AMI on the right.\n`,
);
rmSync(work, { recursive: true, force: true });
for (const f of [mp4, webm, poster]) console.log(join(outDir, basename(f)), statSync(join(outDir, basename(f))).size, "bytes");
console.log(readFileSync(`${outDir}wall-reel.json`, "utf8").trim());
