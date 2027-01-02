import type { MovesUrls } from "../core/moves.ts";

const LATE_MS = 1000;

/**
 * The public IPv4 address of the moves demo's VM, or its name when nobody says the address in time. The page's server
 * asks, with its own resolver (node:dns): a page can't, and it may ask no other host (core/test/same-origin.test.ts).
 */
export async function vmAddress(urls: MovesUrls, resolve: (name: string) => Promise<string[]>): Promise<string> {
  const name = new URL(urls.vm).hostname;
  if (/^[\d.]+$/.test(name)) return name;
  const late = new Promise<string[]>((done) => setTimeout(done, LATE_MS, []));
  return (await Promise.race([resolve(name).catch(() => []), late]))[0] ?? name;
}
