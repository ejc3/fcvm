import { describe, expect, it } from "vitest";
import { buildHudSnapshot, createStartsState } from "../starts.ts";

describe("the Starts board's default", () => {
  it("is what the page shows before its first keyframe: Show, the Christmas scene", () => {
    const hud = buildHudSnapshot(createStartsState());
    expect([hud.mode, hud.sceneId, hud.sceneLabel]).toEqual(["show", 1, "Christmas"]);
  });
});
