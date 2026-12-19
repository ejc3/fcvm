// POST /explained, with a mode's name as the body: Close calls it, and the answer sets that mode's
// dismissal cookie with Set-Cookie. The card also writes the cookie from script at once, but
// Safari keeps a cookie written by script for 7 days at most, and one a server sets for its
// Max-Age, a year. Each mode has a cookie of its own, so the answer touches no other mode's and
// needs nothing from the request but the mode.

import { explainedCookie, isExplainerMode } from "../../core/explainer.ts";

export const dynamic = "force-dynamic";

const NO_STORE = { "cache-control": "no-store" };

export async function POST(request: Request): Promise<Response> {
  const mode = await request.text();
  if (!isExplainerMode(mode)) return new Response("unknown mode", { status: 400, headers: NO_STORE });
  // Secure unless the request says it came over plain HTTP, as page.tsx decides ws or wss: behind
  // Cloudflare the Worker's own URL does not say what scheme the visitor used.
  const secure = request.headers.get("x-forwarded-proto") !== "http";
  return new Response(null, { status: 204, headers: { ...NO_STORE, "set-cookie": explainedCookie(mode, { secure }) } });
}
