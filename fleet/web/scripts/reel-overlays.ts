// What scripts/record-reel.ts hides while it records the wall, and the page components that
// decide the list. The reel is the scene alone (the canvas the tiles are drawn on), because the
// page draws its own title, mode switch, labels, lines, clock and race line over it: a recording
// that has them in it shows each twice.
//
// core/test/reel-overlays.test.ts pins this file against app/_wall: a component the wall starts
// importing has to be put in COMPONENTS below, as an overlay with the selectors that hide it
// (listed in HIDDEN_SELECTORS) or as part of the scene, so a new overlay cannot reach the reel
// unnoticed.

/** Hidden with `display: none` for the whole recording. Every one is a root the wall draws over the canvas. */
export const HIDDEN_SELECTORS: readonly string[] = [
  ".hud-top", // brand, title, mode switch, landing line, viewers, pause, own-GPU, menu
  ".hud-bottom", // restart button, race line, spec line
  ".layer", // half line, side tags, seams, dark tiles, race clocks, wake card, end card, per-tile stats
  ".key-grid", // the keyboard grid of tile buttons
  ".phone", // the phone layout's whole column
  ".toast",
  ".hint",
  ".verify-pop",
  ".drawer",
  ".zoom", // the opened tile's panel
  ".own",
  ".refusal",
  ".reel", // the recording this one replaces, while the fleet still sleeps
  ".sr-only",
  ".broadcast-note",
  ".broadcast-dim",
];

/** The wall's components and what each is to the reel: `scene` stays, `overlay` is covered by `hides`. */
export const COMPONENTS: Readonly<Record<string, { role: "scene" | "overlay"; hides: readonly string[] }>> = {
  "Broadcast.tsx": { role: "overlay", hides: [".broadcast-note", ".broadcast-dim"] }, // the recorder refuses a wall in broadcast mode
  "Landing.tsx": { role: "overlay", hides: [".hud-top"] },
  "ModeSwitch.tsx": { role: "overlay", hides: [".hud-top"] },
  "FocusPanel.tsx": { role: "overlay", hides: [".zoom"] },
  "OwnGpu.tsx": { role: "overlay", hides: [".own"] },
  "Overlays.tsx": { role: "overlay", hides: [".layer"] },
  "PlayDrawer.tsx": { role: "overlay", hides: [".drawer", ".verify-pop"] },
  "Reel.tsx": { role: "overlay", hides: [".reel"] },
};

/** The style the recorder injects. */
export const HIDE_CSS = `${HIDDEN_SELECTORS.join(",\n")} { display: none !important; }\n`;
