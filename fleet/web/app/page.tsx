import { resolve4 } from "node:dns/promises";
import type { Metadata } from "next";
import { cookies, headers } from "next/headers";
import { NO_FLEET, pagesText } from "../core/index.ts";
import { movesUrls } from "../core/moves.ts";
import { vmAddress } from "./vm-address.ts";
import { sceneNamed } from "../core/starts-scenes.ts";
import { explainedFrom, explainerModeOf, explainerOpensItself } from "../core/explainer.ts";
import { pageDirectLiveUrl, pageDirectStartsUrl, pageLiveUrl, pageStartsUrl, startsProxy } from "../core/live-proxy.ts";
import { Phones } from "./_wall/Phones.tsx";
import { Potato } from "./_wall/Potato.tsx";
import { Windows } from "./_wall/Windows.tsx";
import { Minecraft } from "./_wall/Minecraft.tsx";
import { Pages } from "./_wall/Pages.tsx";
import { Starts } from "./_wall/Starts.tsx";
import { Moves } from "./_wall/Moves.tsx";
import { MovesNav } from "./_wall/moves-nav.tsx";
import { Wall } from "./_wall/Wall.tsx";
import { ExplainerProvider } from "./_wall/Explainer.tsx";

// The coordinator's /live URL is read per request, so one build serves any fleet. With the
// coordinator's Access service token set on the Worker, the page tries FLEET_DIRECT_COORD_URL
// first (directUrl: a hostname in the page's own Access application, the faster path) and
// then its own origin, which the Worker forwards (core/live-proxy.ts, worker.ts).
export const dynamic = "force-dynamic";

/** Each mode's tab title, in the server-rendered head: a title set only after hydration was replaced by the layout's. */
const MODE_TITLES: Readonly<Record<string, string>> = { phones: "Phones", potato: "Hot potato", windows: "Windows", minecraft: "Minecraft", pages: pagesText.TITLE, starts: "Starts", moves: "Migrate" };

export async function generateMetadata({ searchParams }: { searchParams: Promise<Record<string, string | string[] | undefined>> }): Promise<Metadata> {
  const { mode } = await searchParams;
  const title = typeof mode === "string" && Object.hasOwn(MODE_TITLES, mode) ? MODE_TITLES[mode] : undefined;
  return title === undefined ? {} : { title };
}

export default async function Page({ searchParams }: { searchParams: Promise<Record<string, string | string[] | undefined>> }) {
  const { mode, scene } = await searchParams;
  const moves = movesUrls(process.env);
  const view = await modeView(mode, scene);
  if (view === null) return <p style={{ padding: 24 }}>{NO_FLEET}</p>;
  // A mode's explainer card is in the HTML only for a visitor who has not dismissed it, so it
  // never appears after the page has drawn and never flashes for one who has (core/explainer.ts).
  const explained = explainerModeOf(mode === "moves" && moves === null ? undefined : mode);
  const jar = await cookies();
  const dismissed = explainedFrom((name) => jar.get(name)?.value);
  return (
    <MovesNav offered={moves !== null}>
      <ExplainerProvider mode={explained} startOpen={explainerOpensItself(explained, dismissed, process.env.FLEET_EXPLAINERS)}>
        {view}
      </ExplainerProvider>
    </MovesNav>
  );
}

/** The view `?mode=` asks for, or null when no fleet serves it. */
async function modeView(mode: string | string[] | undefined, scene: string | string[] | undefined) {
  const h = await headers();
  const host = h.get("host");
  const proto = h.get("x-forwarded-proto");
  const coordUrl = pageLiveUrl(process.env, host, proto);
  const directUrl = coordUrl === process.env.FLEET_COORD_URL ? null : pageDirectLiveUrl(process.env);
  const startsUrl = pageStartsUrl(process.env, host, proto);
  const startsDirectUrl = startsProxy(process.env) !== null && host ? pageDirectStartsUrl(process.env) : null;
  const showStarts = coordUrl !== "" || startsUrl !== "";
  // The moving VM talks to its own director and VM, not to the coordinator (FLEET_MOVES_URL,
  // FLEET_MOVES_VM_URL, read per request like the rest). Without both, `?mode=moves` is the wall.
  const moves = movesUrls(process.env);
  if (mode === "moves" && moves !== null) return <Moves urls={moves} address={await vmAddress(moves, resolve4)} showStarts={showStarts} />;
  if (mode === "starts") {
    if (startsUrl === "" && coordUrl === "") return null;
    return (
      <Starts
        coordUrl={coordUrl}
        directUrl={directUrl}
        startsUrl={startsUrl !== "" ? startsUrl : null}
        startsDirectUrl={startsDirectUrl}
        showStarts
        openScene={sceneNamed(scene)}
      />
    );
  }
  if (coordUrl === "") return null;
  // The recording shown while the fleet sleeps: static files beside the page, or elsewhere.
  const mediaUrl = process.env.FLEET_MEDIA_URL ?? "/media";
  // `?mode=phones` shows the phones, `?mode=potato` the potato game, `?mode=windows` the
  // Windows sandboxes, `?mode=minecraft` the Minecraft servers and `?mode=pages` the pages
  // instead of the wall; anything else is the wall.
  if (mode === "phones") return <Phones coordUrl={coordUrl} directUrl={directUrl} mediaUrl={mediaUrl} showStarts={showStarts} />;
  if (mode === "potato") return <Potato coordUrl={coordUrl} directUrl={directUrl} showStarts={showStarts} />;
  if (mode === "windows") return <Windows coordUrl={coordUrl} directUrl={directUrl} showStarts={showStarts} />;
  if (mode === "minecraft") return <Minecraft coordUrl={coordUrl} directUrl={directUrl} showStarts={showStarts} />;
  if (mode === "pages") return <Pages coordUrl={coordUrl} directUrl={directUrl} showStarts={showStarts} />;
  return <Wall coordUrl={coordUrl} directUrl={directUrl} mediaUrl={mediaUrl} showStarts={showStarts} />;
}
