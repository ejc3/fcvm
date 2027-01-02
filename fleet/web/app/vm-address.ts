import type { MovesUrls } from "../core/moves.ts";

const LATE_MS = 500;
/** It changes only when the demo's router gets another address. */
const KEEP_MS = 5 * 60_000;

const known = new Map<string, { address: string; until: number }>();

/**
 * The public IPv4 address of the moves demo's VM, or its name when nobody says the address in time. The page's server
 * asks, with its own resolver (node:dns): a page can't, and it may ask no other host (core/test/same-origin.test.ts).
 */
export async function vmAddress(urls: MovesUrls, resolve: (name: string) => Promise<string[]>, now = Date.now()): Promise<string> {
  const name = new URL(urls.vm).hostname;
  if (/^[\d.]+$/.test(name)) return name;
  const kept = known.get(name);
  if (kept && now < kept.until) return kept.address;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const late = new Promise<string[]>((done) => (timer = setTimeout(done, LATE_MS, [])));
  const address = (await Promise.race([resolve(name).catch(() => []), late]))[0];
  clearTimeout(timer);
  if (address === undefined) return name;
  known.set(name, { address, until: now + KEEP_MS });
  return address;
}
