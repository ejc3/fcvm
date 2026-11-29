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
import { HIDE_CSS, HIDDEN_SELECTORS } from "./reel-overlays.ts";

const DURATION_S = 26;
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
const page = await ctx.newPage();
const t0 = Date.now();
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
const gpus = Number(/(\d+) × Tesla/.exec((await page.locator('[data-testid="spec"]').textContent()) ?? "")?.[1]);
await page.addStyleTag({ content: HIDE_CSS });
// Nothing the page draws is left in view: every hidden selector matches nothing visible.
const visible = await page.evaluate(
  (sel) => sel.filter((s) => [...document.querySelectorAll(s)].some((e) => getComputedStyle(e).display !== "none")),
  [...HIDDEN_SELECTORS],
);
if (visible.length > 0) throw new Error(`still visible after hiding: ${visible.join(", ")}`);
const startS = (Date.now() - t0) / 1000 + 0.5;
const recordedAt = Date.now();
await page.waitForTimeout(DURATION_S * 1000 + 1000);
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
for (const f of [mp4, webm]) console.log(f, statSync(f).size, "bytes");
console.log(readFileSync(`${outDir}wall-reel.json`, "utf8").trim());
