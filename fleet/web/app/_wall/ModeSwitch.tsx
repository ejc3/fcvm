// The wall, the phones (`?mode=phones`), the potato game (`?mode=potato`), the Windows
// sandboxes (`?mode=windows`), the Minecraft servers (`?mode=minecraft`), the pages
// (`?mode=pages`) and Starts (`?mode=starts`) are seven views of one page. Every page's top row
// starts with this: the site's name and a plain link to each view, in the same place on every
// view, so moving between them moves nothing. Each page puts its own controls at the row's other
// end.

import { useSyncExternalStore } from "react";
import { SITE } from "../../core/index.ts";

export type Mode = "wall" | "phones" | "potato" | "windows" | "minecraft" | "pages" | "starts";

/** The address of `mode` with the rest of the current query kept (`?broadcast=1` and the like). */
export function modeHref(mode: Mode, search: string): string {
  const q = new URLSearchParams(search);
  if (mode === "wall") q.delete("mode");
  else q.set("mode", mode);
  const s = q.toString();
  return s ? `/?${s}` : "/";
}

const noSubscribe = () => () => {};

export function ModeSwitch({ current, showStarts = true }: { current: Mode; showStarts?: boolean }) {
  // The server renders the plain addresses; the client then adds the rest of its query.
  const search = useSyncExternalStore(noSubscribe, () => window.location.search, () => "");
  const item = (mode: Mode, label: string) => (
    <a className="mode-link" href={modeHref(mode, search)} aria-current={mode === current ? "page" : undefined} data-testid={`mode-${mode}`}>
      {label}
    </a>
  );
  return (
    <div className="views" data-hud-box="" data-shared="">
      <span className="site">{SITE}</span>
      <nav className="mode-switch" aria-label="View">
        {item("wall", "Wall")}
        {item("phones", "Phones")}
        {item("potato", "Potato")}
        {item("windows", "Windows")}
        {item("minecraft", "Minecraft")}
        {item("pages", "Pages")}
        {showStarts && item("starts", "Starts")}
      </nav>
    </div>
  );
}
