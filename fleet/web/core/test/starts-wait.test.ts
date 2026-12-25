import { describe, expect, it } from "vitest";
import { noVideo } from "../novideo.ts";
import { startsWaitText, type StartsWaitInput } from "../starts.ts";
import type { ClientState } from "../store.ts";

const awake: StartsWaitInput = { connected: true, hasState: true, noVideo: null, verifyNeeded: false };

/** What the page asks with for an `admission`, as Starts.tsx does. */
function told(admission: Record<string, unknown>): StartsWaitInput {
  const a = { seat: null, locked: true, reason: null, direct: null, broadcast: null, seat_free: false, movable: false, capacity: 500, verify: false, ...admission };
  return { ...awake, noVideo: noVideo({ admission: a } as unknown as ClientState), verifyNeeded: a.verify && a.direct === null };
}

describe("the Starts board's overlay while the page has no stream", () => {
  // The overlay is shown only while no host has published Starts and the fleet is not asleep or
  // waking (those draw the wake card). A host on an image without the Starts service never
  // publishes one, so "starting" is a promise nothing keeps.
  it("says no host runs the board, not that one is starting, once the fleet is awake", () => {
    const t = startsWaitText(awake);
    expect(t.title).toBe("No host runs the Starts board now.");
    expect(t.title).not.toMatch(/starting/i);
    expect(t.sub).toBe("The board appears here when a fleet host starts serving it.");
    expect(t.button).toBe(null);
  });

  it("says it is connecting until the socket is open and the first state has arrived", () => {
    expect(startsWaitText({ ...awake, connected: false }).title).toBe("Connecting to fleet coordinator…");
    expect(startsWaitText({ ...awake, hasState: false }).title).toBe("Connecting to fleet coordinator…");
  });

  // The coordinator locks every page that has not passed the check, with every place free.
  it("asks for the check, and says nothing of room, before the check is passed", () => {
    const t = startsWaitText(told({ verify: true, reason: "One check first, then the live video." }));
    expect(t.title).toBe("One check first");
    expect(`${t.title} ${t.sub}`).not.toMatch(/full|seat|taken/i);
    expect(t.button).toBe(null);
  });

  it("gives the coordinator's own reason for having no place", () => {
    const full = startsWaitText(told({ reason: "All 500 places for live video are taken." }));
    expect(full.sub).toBe("All 500 places for live video are taken. It starts here by itself as soon as there is room.");
    expect(full.button).toBe(null);
    const network = "50 pages on your network are showing live video, the most one network may have.";
    expect(startsWaitText(told({ reason: network })).sub).toContain(network);
  });

  it("offers to move the board here from another tab of this browser", () => {
    const t = startsWaitText(told({ reason: "You moved the live video to another tab.", movable: true }));
    expect(t).toMatchObject({ sub: "You moved the live video to another tab.", button: "Watch here instead" });
  });
});
