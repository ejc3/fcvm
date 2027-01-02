// The wall, the phones (`?mode=phones`), Starts (`?mode=starts`), the potato game
// (`?mode=potato`), the Windows sandboxes (`?mode=windows`), the Minecraft servers
// (`?mode=minecraft`), the pages (`?mode=pages`) and, where a deployment has it, the moving VM
// (`?mode=moves`) are views of one page, linked in that order. Every page's top row
// starts with this: the site's name and a plain link to each view, in the same place on every
// view, so moving between them moves nothing. Each page puts its own controls at the row's other
// end. After the links, the control that opens the mode's explainer card again (ExplainerButton.tsx),
// unless the page puts it elsewhere (`about={false}`: the wall's full row and its phone row have no room for it).

import { useContext, useSyncExternalStore } from "react";
import { SITE } from "../../core/index.ts";
import { ExplainerButton } from "./ExplainerButton.tsx";
import { MovesOffered } from "./moves-nav.tsx";

export type Mode = "wall" | "phones" | "potato" | "windows" | "minecraft" | "pages" | "starts" | "moves";

/** The address of `mode` with the rest of the current query kept (`?broadcast=1` and the like). */
export function modeHref(mode: Mode, search: string): string {
  const q = new URLSearchParams(search);
  if (mode === "wall") q.delete("mode");
  else q.set("mode", mode);
  const s = q.toString();
  return s ? `/?${s}` : "/";
}

const noSubscribe = () => () => {};

export function ModeSwitch({ current, showStarts = true, about = true }: { current: Mode; showStarts?: boolean; about?: boolean }) {
  // The server renders the plain addresses; the client then adds the rest of its query.
  const search = useSyncExternalStore(noSubscribe, () => window.location.search, () => "");
  const showMoves = useContext(MovesOffered);
  const item = (mode: Mode, label: string) => (
    <a className="mode-link" href={modeHref(mode, search)} aria-current={mode === current ? "page" : undefined} data-testid={`mode-${mode}`}>
      {label}
    </a>
  );
  return (
    <div className="views" data-hud-box="" data-shared="" data-moves={showMoves ? "" : undefined}>
      <span className="site">{SITE}</span>
      <nav className="mode-switch" aria-label="View">
        {item("wall", "Wall")}
        {item("phones", "Phones")}
        {showStarts && item("starts", "Starts")}
        {item("potato", "Potato")}
        {item("windows", "Windows")}
        {item("minecraft", "Minecraft")}
        {item("pages", "Pages")}
        {showMoves && item("moves", "Migrate")}
      </nav>
      {about ? <ExplainerButton /> : null}
    </div>
  );
}
