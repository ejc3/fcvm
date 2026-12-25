// scripts/media-check.ts against a small server: every file the metadata names is asked for,
// and a file at Cloudflare's static asset limit is refused.
import { spawn } from "node:child_process";
import http from "node:http";
import { describe, expect, it } from "vitest";
import { MAX_MEDIA_BYTES } from "../../core/reel.ts";

const META = {
  kind: "rendered",
  recorded_at: 0,
  duration_s: 1,
  measured: null,
  poster: "wall-reel-poster.jpg",
  tiers: [
    { height: 720, bps: 1, files: [{ src: "a.mp4", type: 'video/mp4; codecs="avc1.640033"' }] },
    { height: 2160, bps: 2, files: [{ src: "b.mp4", type: 'video/mp4; codecs="av01.0.12M.08"' }] },
  ],
};
const TYPES: Record<string, string> = { mp4: "video/mp4", vtt: "text/vtt", json: "application/json", jpg: "image/jpeg", webm: "video/webm" };

async function check(bigBytes: number): Promise<{ code: number; out: string; asked: string[] }> {
  const asked: string[] = [];
  const server = http.createServer((req, res) => {
    asked.push(req.url!);
    const body = req.url!.endsWith(".json") ? Buffer.from(JSON.stringify(META)) : Buffer.alloc(req.url!.endsWith("/b.mp4") ? bigBytes : 10, 1);
    res.writeHead(200, { "content-type": TYPES[req.url!.split(".").pop()!]!, "content-length": body.length }).end(body);
  });
  await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
  const { port } = server.address() as { port: number };
  const child = spawn(process.execPath, ["scripts/media-check.ts", `http://127.0.0.1:${port}`], { stdio: ["ignore", "pipe", "pipe"] });
  let out = "";
  child.stdout.on("data", (d) => (out += d));
  child.stderr.on("data", (d) => (out += d));
  const code = await new Promise<number>((r) => child.on("close", (c) => r(c ?? -1)));
  server.close();
  return { code, out, asked: asked.sort() };
}

describe("media-check", () => {
  it("asks for every file the metadata names, in every tier", async () => {
    const r = await check(10);
    expect(r.out).toContain("all 5 files served");
    expect(r.code).toBe(0);
    expect(r.asked).toEqual(["/media/a.mp4", "/media/b.mp4", "/media/wall-reel-poster.jpg", "/media/wall-reel.json", "/media/wall-reel.vtt"]);
  });

  it("refuses a file at the 25 MiB limit", async () => {
    const r = await check(MAX_MEDIA_BYTES);
    expect(r.out).toContain("over Cloudflare's 25 MiB asset limit");
    expect(r.code).toBe(1);
  });
});
