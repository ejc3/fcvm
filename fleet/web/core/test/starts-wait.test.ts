import { describe, expect, it } from "vitest";
import { startsWaitText, type StartsWaitInput } from "../starts.ts";

const awake: StartsWaitInput = { connected: true, hasState: true, locked: false, seatFree: false, verifyNeeded: false };

describe("the Starts board's overlay while the page has no stream", () => {
  // The overlay is shown only while no host has published Starts and the fleet is not asleep or
  // waking (those draw the wake card). A host on an image without the Starts service never
  // publishes one, so "starting" is a promise nothing keeps.
  it("says no host runs the board, not that one is starting, once the fleet is awake", () => {
    const t = startsWaitText(awake);
    expect(t.title).toBe("No host runs the Starts board now.");
    expect(t.title).not.toMatch(/starting/i);
    expect(t.sub).toBe("The board appears here when a fleet host starts serving it.");
    expect(t.reload).toBe(false);
  });

  it("says it is connecting until the socket is open and the first state has arrived", () => {
    expect(startsWaitText({ ...awake, connected: false }).title).toBe("Connecting to fleet coordinator…");
    expect(startsWaitText({ ...awake, hasState: false }).title).toBe("Connecting to fleet coordinator…");
  });

  it("keeps the seat and verification wording ahead of the host's", () => {
    expect(startsWaitText({ ...awake, locked: true, seatFree: true })).toMatchObject({ title: "A live seat is now open", reload: true });
    expect(startsWaitText({ ...awake, locked: true })).toMatchObject({ title: "All live seats are full", reload: false });
    expect(startsWaitText({ ...awake, verifyNeeded: true }).title).toBe("Verification required for live stream");
  });
});
