import { describe, expect, it } from "vitest";
import { startsNotice, type StartsHost, type StartsNoticeInput } from "../index.ts";

const gpu = (rate: number | null): StartsHost => ({ host: "a", kind: "gpu", url: "wss://a", v4_url: null, rate });
const own: StartsHost = { host: "b", kind: "starts", url: "wss://b", v4_url: null, rate: 1050 };

const input = (over: Partial<StartsNoticeInput>): StartsNoticeInput => ({
  startsClass: true,
  shortage: null,
  boot: { since: 100_000, step: "booted" },
  machineRate: 1050,
  hosts: [gpu(150)],
  serving: "a",
  now: 140_000,
  ...over,
});

describe("startsNotice", () => {
  it("says the shared host, its rate, the step, the time so far and what comes", () => {
    expect(startsNotice(input({}))).toEqual({
      line: "On the shared GPU host for now, up to 150 starts a second. Its own machine is starting: booting, 40 s so far. That one does about 1,050 a second.",
      short: "shared host, up to 150/s",
    });
  });

  it("says EC2 has no spot machine and that it keeps trying", () => {
    expect(startsNotice(input({ boot: null, shortage: { since: 1 } }))?.line).toBe(
      "On the shared GPU host for now, up to 150 starts a second. EC2 has no spot machine for Starts right now; still trying.",
    );
  });

  it("says nothing once the page streams from the Starts machine", () => {
    expect(startsNotice(input({ hosts: [own, gpu(150)], serving: "b" }))).toBeNull();
  });

  it("says the page is moving while the machine is listed and not yet serving it", () => {
    expect(startsNotice(input({ hosts: [own, gpu(150)] }))?.line).toContain("The Starts machine is up; this page is moving to it.");
  });

  it("says the board stays while the listed machine comes after the serving host", () => {
    expect(startsNotice(input({ hosts: [gpu(150), own] }))?.line).toBe(
      "On the shared GPU host for now, up to 150 starts a second. The Starts machine is up but not fully reachable yet, so the board stays here.",
    );
  });

  it("leaves out each number that was not reported", () => {
    expect(startsNotice(input({ hosts: [gpu(null)], machineRate: null, boot: null }))).toEqual({
      line: "On the shared GPU host for now. Its own machine is not up yet.",
      short: "shared host",
    });
  });

  it("says nothing with no Starts machine to launch, or before a host serves", () => {
    expect(startsNotice(input({ startsClass: false }))).toBeNull();
    expect(startsNotice(input({ serving: null }))).toBeNull();
  });
});
