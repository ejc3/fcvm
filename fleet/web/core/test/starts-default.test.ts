import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { buildHudSnapshot, createStartsState } from "../starts.ts";
import * as scenes from "../starts-scenes.ts";

describe("the Starts board's default", () => {
  it("is what the page shows before its first keyframe: Show, the Christmas scene", () => {
    const hud = buildHudSnapshot(createStartsState());
    expect([hud.mode, hud.sceneId, hud.sceneLabel]).toEqual(["show", 1, "Christmas"]);
  });

  it("is the board the host starts with (src/fleet/starts.rs)", () => {
    const rust = readFileSync(new URL("../../../../src/fleet/starts.rs", import.meta.url), "utf8");
    const pinned = /^const DEFAULT_BOARD: \(StartsMode, u16\) = \(StartsMode::(\w+), (\d+)\);$/m.exec(rust);
    expect(pinned, "src/fleet/starts.rs declares DEFAULT_BOARD").not.toBeNull();
    const mine = (scenes as { DEFAULT_BOARD?: { mode: string; sceneId: number } }).DEFAULT_BOARD;
    expect(mine).toEqual({ mode: pinned![1]!.toLowerCase(), sceneId: Number(pinned![2]) });
  });
});
