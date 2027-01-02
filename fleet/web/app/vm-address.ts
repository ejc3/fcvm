import { isAddress, type MovesUrls } from "../core/moves.ts";

const LATE_MS = 500;
/** It changes only when the demo's router gets another address. */
const KEEP_MS = 5 * 60_000;

/** After no answer, or a late one, the next page does not wait for another. */
const RETRY_MS = 30_000;

const known = new Map<string, { address: string | null; until: number }>();

/**
 * The public IPv4 address of the moves demo's VM: the last one known, or its name, when nobody says in time. The page's
 * server asks, with its own resolver (node:dns): a page can't, and it may ask no other host (core/test/same-origin.test.ts).
 */
export async function vmAddress(urls: MovesUrls, resolve: (name: string) => Promise<string[]>, now = Date.now()): Promise<string> {
  const name = new URL(urls.vm).hostname;
  if (isAddress(name)) return name;
  const kept = known.get(name);
  if (kept && now < kept.until) return kept.address ?? name;
  const keep = (found: string | undefined): string => {
    const newest = known.get(name);
    // Somebody else asked later and has an answer.
    if (found === undefined && newest !== kept && newest?.address) return newest.address;
    const address = found ?? kept?.address ?? null;
    known.set(name, { address, until: now + (found === undefined ? RETRY_MS : KEEP_MS) });
    return address ?? name;
  };
  let timer: ReturnType<typeof setTimeout> | undefined;
  const late = new Promise<string>((done) => (timer = setTimeout(() => done(keep(undefined)), LATE_MS)));
  const asked = resolve(name).then(
    (all) => keep(all[0]),
    () => keep(undefined),
  );
  const said = await Promise.race([asked, late]);
  clearTimeout(timer);
  return said;
}
