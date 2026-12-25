// Every file the wall page asks for under /media, served by a deployed origin or a local Worker.
// The list comes from the served wall-reel.json through core/reel.ts (the page's own list: every
// tier's files, the poster and the captions), so a file the page starts asking for is checked
// without an edit here.
//
//   node scripts/media-check.ts <origin> [-4|-6]
//
// -4 or -6 makes every request use that address family only (the viewer-path rule: check an
// IPv4-only and an IPv6 viewer separately), so a host with no record or no route for it fails.
//
// With CF_ACCESS_CLIENT_ID and CF_ACCESS_CLIENT_SECRET set, the Access service-token headers go
// to <origin> only, and redirects are not followed, so the headers never reach another host.
// Exit 1 when any file is not a 200 with the expected content type and a body under Cloudflare's
// static asset limit, or when the metadata is not the shape the page reads.

import { isIP } from "node:net";
import http from "node:http";
import https from "node:https";
import { MAX_MEDIA_BYTES, parseReelMeta, reelFiles } from "../core/reel.ts";

const origin = process.argv[2];
if (!origin || !/^https?:\/\//.test(origin)) {
  console.error("usage: node scripts/media-check.ts <origin>");
  process.exit(2);
}
const base = origin.replace(/\/$/, "");
const flag = process.argv[3];
if (flag !== undefined && flag !== "-4" && flag !== "-6") {
  console.error("usage: node scripts/media-check.ts <origin> [-4|-6]");
  process.exit(2);
}
const family = flag === "-4" ? 4 : flag === "-6" ? 6 : 0;

/** One GET with no redirect following, over the requested address family. */
function get(url: string, headers: Record<string, string>): Promise<{ status: number; type: string; body: Buffer }> {
  const u = new URL(url);
  // net skips name resolution for an address literal, so a literal of the other family is refused here.
  const literal = isIP(u.hostname.replace(/^\[|\]$/g, ""));
  if (family !== 0 && literal !== 0 && literal !== family) return Promise.reject(new Error(`${u.hostname} is not an IPv${family} address`));
  const lib = u.protocol === "https:" ? https : http;
  return new Promise((resolve, reject) => {
    const req = lib.get(u, { headers, family, timeout: 60_000 }, (res) => {
      const chunks: Buffer[] = [];
      res.on("data", (c: Buffer) => chunks.push(c));
      res.on("end", () =>
        resolve({ status: res.statusCode ?? 0, type: String(res.headers["content-type"] ?? "").split(";")[0]!.trim().toLowerCase(), body: Buffer.concat(chunks) }),
      );
      res.on("error", reject);
    });
    req.on("timeout", () => req.destroy(new Error("timed out after 60 s")));
    req.on("error", reject);
  });
}

const id = process.env["CF_ACCESS_CLIENT_ID"];
const secret = process.env["CF_ACCESS_CLIENT_SECRET"];
const headers: Record<string, string> = id && secret ? { "CF-Access-Client-Id": id, "CF-Access-Client-Secret": secret } : {};

let failed = 0;
let total = 0;

/** Fetch one file and say what is wrong with it; the body when it came back. */
async function check(path: string, type: string, extra: (body: Buffer) => string[] = () => []): Promise<Buffer | undefined> {
  total++;
  try {
    const r = await get(path.startsWith("http") ? path : `${base}${path}`, headers);
    const problems: string[] = [];
    if (r.status !== 200) problems.push(`status ${r.status}`);
    if (r.type !== type) problems.push(`content-type ${r.type || "none"}, want ${type}`);
    if (r.body.length === 0) problems.push("empty body");
    if (r.body.length >= MAX_MEDIA_BYTES) problems.push("over Cloudflare's 25 MiB asset limit");
    if (r.status === 200) problems.push(...extra(r.body));
    console.log(`${path}: ${r.status} ${r.type} ${r.body.length} bytes${problems.length ? ` FAIL (${problems.join("; ")})` : ""}`);
    if (problems.length) failed++;
    return r.body;
  } catch (e) {
    console.log(`${path}: FAIL (${String(e)})`);
    failed++;
    return undefined;
  }
}

const body = await check("/media/wall-reel.json", "application/json", (b) => (parseReelMeta(safeJson(b)) === null ? ["not the metadata shape the page reads"] : []));
const meta = body ? parseReelMeta(safeJson(body)) : null;
// The type a server sends carries no codecs.
for (const f of meta ? reelFiles("/media", meta) : []) await check(f.src, f.type.split(";")[0]!.trim().toLowerCase());
if (failed) {
  console.error(`media-check: ${failed} of ${total} files the page asks for are not served by ${base}`);
  process.exit(1);
}
console.log(`media-check: all ${total} files served by ${base}`);

function safeJson(b: Buffer): unknown {
  try {
    return JSON.parse(b.toString("utf8"));
  } catch {
    return undefined;
  }
}
