// Records public/media/wall-reel.{mp4,webm,vtt,json}: the live staging wall's image alone, 1280x720,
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
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { chromium } from "@playwright/test";
import { HIDE_CSS } from "./reel-overlays.ts";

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
const t0 = Date.now(); // Playwright starts the video inside newPage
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
if ((await page.locator('[data-testid="broadcast-latency"]').count()) > 0) throw new Error("the wall is in broadcast mode; the reel is the canvas");
const gpus = Number(/(\d+) × Tesla/.exec((await page.locator('[data-testid="spec"]').textContent()) ?? "")?.[1]);
await page.addStyleTag({ content: HIDE_CSS });
// Nothing but the scene is under any point of the image: what is there is the canvas or the page's
// own empty containers (also catches an overlay that is not in the list).
const stray = await page.evaluate(() => {
  const found = new Set<string>();
  for (let y = 10; y < 720; y += 40) {
    for (let x = 10; x < 1280; x += 40) {
      for (const e of document.elementsFromPoint(x, y)) {
        const bare = ["HTML", "BODY", "CANVAS"].includes(e.tagName);
        const container = (e.tagName === "MAIN" || e.className === "stage") && (e as HTMLElement).innerText.trim() === "";
        if (!bare && !container) found.add(`${e.tagName}.${e.className}`);
      }
    }
  }
  return [...found].slice(0, 10);
});
if (stray.length > 0) throw new Error(`something other than the scene is over the image: ${stray.join(", ")}`);
// Tiles still fading in, or drawn dimmed while their frames catch up, are not in the DOM: hold, then cut.
await page.waitForTimeout(SETTLE_S * 1000);
const startS = (Date.now() - t0) / 1000;
const recordedAt = Date.now();
await page.waitForTimeout(DURATION_S * 1000 + PAD_S * 1000);
await ctx.close();
const raw = await page.video()!.path();
await browser.close();

function ffmpeg(args: string[]): void {
  const r = spawnSync("ffmpeg", ["-y", "-loglevel", "error", "-ss", String(startS), "-i", raw, "-t", String(DURATION_S), "-an", "-vf", "scale=1280:720,fps=30", ...args], { stdio: "inherit" });
  if (r.status !== 0) throw new Error("ffmpeg failed");
}
const mp4 = `${outDir}wall-reel.mp4`;
const webm = `${outDir}wall-reel.webm`;
const KBPS = process.env.REEL_KBPS ?? "560";
ffmpeg(["-c:v", "libx264", "-preset", "slow", "-profile:v", "high", "-pix_fmt", "yuv420p", "-b:v", `${KBPS}k`, "-maxrate", `${Number(KBPS) * 2}k`, "-bufsize", `${Number(KBPS) * 4}k`, "-movflags", "+faststart", mp4]);
ffmpeg(["-c:v", "libvpx-vp9", "-b:v", `${KBPS}k`, "-crf", "34", "-row-mt", "1", "-pix_fmt", "yuv420p", webm]);
writeFileSync(`${outDir}wall-reel.json`, JSON.stringify({ recorded_at: recordedAt, duration_s: DURATION_S, measured: null }) + "\n");
const mmss = `00:${String(DURATION_S).padStart(2, "0")}.000`;
writeFileSync(
  `${outDir}wall-reel.vtt`,
  `WEBVTT\n\n00:00.000 --> ${mmss}\nThe live wall: ${gpus} Tesla T4 GPUs path-tracing the same scene, fcvm restored from a snapshot on the left, EC2 launched from an AMI on the right.\n`,
);
rmSync(work, { recursive: true, force: true });
for (const f of [mp4, webm]) {
  const d = Number(spawnSync("ffprobe", ["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", f]).stdout.toString());
  if (Math.abs(d - DURATION_S) > 0.2) throw new Error(`${f} is ${d} s, want ${DURATION_S}`);
}
for (const f of [mp4, webm]) console.log(f, statSync(f).size, "bytes");
console.log(readFileSync(`${outDir}wall-reel.json`, "utf8").trim());
