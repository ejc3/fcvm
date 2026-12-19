// POST /explained, with a mode's name as the body: Close calls it, and the answer sets the
// dismissal cookie with Set-Cookie. The card also writes the cookie from script at once, but
// Safari keeps a cookie written by script for 7 days at most, and one a server sets for its
// Max-Age, a year. The modes already dismissed come from the request's own cookie, read through
// the same parser as page.tsx, so a value this site did not write is dropped, not kept.

import { EXPLAINER_COOKIE, explainedCookie, explainedFromCookieHeader, isExplainerMode, parseExplained } from "../../core/explainer.ts";

export const dynamic = "force-dynamic";

const NO_STORE = { "cache-control": "no-store" };

export async function POST(request: Request): Promise<Response> {
  const mode = await request.text();
  if (!isExplainerMode(mode)) return new Response(`unknown mode for ${EXPLAINER_COOKIE}`, { status: 400, headers: NO_STORE });
  const dismissed = parseExplained(explainedFromCookieHeader(request.headers.get("cookie") ?? ""));
  dismissed.add(mode);
  const secure = new URL(request.url).protocol === "https:";
  return new Response(null, { status: 204, headers: { ...NO_STORE, "set-cookie": explainedCookie(dismissed, { secure }) } });
}
