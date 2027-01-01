// The page's words for Pages mode are the owner's (render council TEXT.md, with the amendments in
// force at its end). Each string below is copied from that file, so a change to the module that
// is not a change to TEXT.md fails here.
import { describe, expect, it } from "vitest";
import * as T from "../pages-text.ts";

describe("Pages mode's words are TEXT.md's", () => {
  it("title, switch and the landing line", () => {
    expect(T.TITLE).toBe("One VM per page");
    expect(T.SWITCH).toBe("Pages");
    expect(T.LANDING).toBe("Left: every render restores a new VM running Chromium, then discards it. Right: Cloudflare's Kitesurf engine renders the same pages on the same host.");
    expect(T.LANDING_PHONE).toBe("A new VM per render on the left; Cloudflare's Kitesurf engine on the right.");
  });

  it("the half headers", () => {
    expect(T.fcvmHeader("4")).toBe("Our Chromium build in a new 4-vCPU microVM per render.");
    expect(T.KITESURF_HEADER).toBe("Release build on workerd, kept warm.");
    expect(T.SETUP).toBe("Setup");
    expect(T.notApplied("Invert")).toBe("Invert: not applied here.");
  });

  it("a tile and its states", () => {
    expect(T.tileName("example.com")).toBe("example.com ↗");
    expect(T.tileAria("example.com")).toBe("example.com: open the live site");
    expect(T.vmCount("4,240")).toBe("VM 4,240");
    expect(T.renderCount("6,000")).toBe("render 6,000");
    expect(T.msText("283")).toBe("283 ms");
    expect(T.failedCount("1")).toBe("1 failed");
    expect(T.KEY_FCVM).toBe("One mark, one VM. Length is render time; the tall start is the restore.");
    expect(T.KEY_KITESURF).toBe("One mark, one render. No restore.");
    expect(T.WAITING).toBe("Waiting for the first render");
    expect(T.stoppedFor("12")).toBe("No screenshot for 12 s. Trying again.");
    expect(T.UNREACHABLE).toBe("Cannot reach this tile. Trying again.");
    expect(T.unsupported("WebGL")).toBe("Kitesurf doesn't support WebGL (Cloudflare's post)");
  });

  it("a tile zoomed in on", () => {
    expect([T.zoomIn("example.com", "fcvm"), T.zoomOther("Kitesurf")]).toEqual(["example.com on fcvm: zoom in", "Same page on Kitesurf"]);
    expect([T.ZOOM_VM, T.ZOOM_RENDER, T.ZOOM_RESTORED, T.ZOOM_DRAWN, T.ZOOM_TOTAL, T.ZOOM_CLOSE]).toEqual(["VMs so far", "Renders so far", "Restored in", "Page drawn in", "Total", "Close"]);
    expect(T.ZOOM_FCVM).toBe("Each picture comes from a new VM, which is discarded once the page is drawn.");
    expect(T.ZOOM_KITESURF).toBe("Each picture is a new render in an engine that is kept running.");
    for (const s of [T.zoomIn("example.com", "fcvm"), T.zoomOther("Kitesurf"), T.ZOOM_FCVM, T.ZOOM_KITESURF]) expect(T.isPageText(s), s).toBe(true);
  });

  it("the centre, with the amended lines", () => {
    expect(T.live("40")).toBe("Live. 40 CPUs a side. Each side adds renders in flight until its CPUs are full or render time spikes.");
    expect([T.SOONER_ON, T.ofPages("14")]).toEqual(["Sooner on", "of 14 pages"]);
    expect([T.IN_FLIGHT, T.limitFound("16")]).toEqual(["In flight", "limit found at 16"]);
    expect([T.ADDING, T.holdingAt("16"), T.backedOffTime("18", "30"), T.backedOffCpus("38"), T.holdLine("16", "17", "4")]).toEqual([
      "adding",
      "holding at 16",
      "backed off from 18: render time rose 30%",
      "backed off from 38: its CPUs were full",
      "holding at 16; tries 17 in 4 min",
    ]);
    expect(T.CPU_PER_RENDER).toBe("CPU per render, mean");
    expect(T.RENDERS_A_SECOND).toBe("Renders a second");
    expect(T.microVms("35,131")).toBe("35,131 microVMs restored and discarded");
    expect(T.engines("38")).toBe("38 engines, one per render in flight");
    expect(T.failedLine("0", "35,131", "0", "34,749")).toBe("Failed: 0 of 35,131 · 0 of 34,749");
    expect(T.CURVE_CAPTION).toBe("Renders a second and render time against renders in flight.");
    expect(T.LEGEND_TIME).toBe("The time on a tile: how long its last render took.");
    expect(T.legendFilled("10")).toBe("Filled time: faster on that page by more than 10%.");
    expect(T.LEGEND_STRIP).toBe("Strip: one mark per render.");
  });

  it("the overlay and the two groups of transforms", () => {
    expect([T.PLACEHOLDER, T.ADD, T.CLEAR, T.GROUP_BOTH, T.GROUP_CHROMIUM]).toEqual(["Write on every page", "Add", "Clear", "Both", "Chromium only"]);
    expect(Object.values(T.TRANSFORM_LABELS)).toEqual(["Mirror", "Flip", "Rotate", "Scale", "Zoom", "Skew", "Invert", "Tilt", "Blur"]);
    expect(T.band("hello", "Mirror", "95")).toBe('On every page: "hello" · Mirror · 95 s left');
    expect(T.band("hello", null, "5")).toBe('On every page: "hello" · 5 s left');
    expect(T.band(null, "Blur", "5")).toBe("On every page: Blur · 5 s left");
    expect(T.notShown("one change every 30 s")).toBe("Not shown: one change every 30 s.");
    expect(T.oneChangeEvery("30")).toBe("One change per visitor every 30 s.");
    expect(T.lockedNote("30", "18")).toBe("One change per visitor every 30 s. You can change the pages again in 18 s.");
    expect(T.JUST_CHANGED).toBe("Another visitor just changed the pages. Try again in a few seconds.");
  });

  it("the Setup lists: items, no sentences", () => {
    expect([T.setupVcpu("4"), T.setupMem("1024"), T.setupPageSize("2 MiB"), T.setupOneSnapshot("14"), T.setupKernel("k"), T.setupFcvm("abc")]).toEqual([
      "4 vCPU",
      "1024 MiB",
      "2 MiB pages",
      "one snapshot for all 14 pages",
      "kernel k",
      "fcvm abc",
    ]);
    expect([T.setupCommit("c"), T.SETUP_RELEASE, T.setupWorkerd("v"), T.setupEngines(48), T.setupEngines(1), T.setupReplay("HTTP/2"), T.setupWarmed("20")]).toEqual([
      "commit c",
      "release build",
      "workerd v",
      "48 engines",
      "1 engine",
      "replay over HTTP/2",
      "warmed 20 renders",
    ]);
    expect([T.setupRecycled("4"), T.setupInFlight("38"), T.setupPinned("40")]).toEqual(["engines recycled at 4 GiB", "38 renders in flight", "40 pinned CPUs a side"]);
  });

  it("What is this? (ruling of 2026-11-25: TEXT.md's lines 1 to 3, line 4 amended, the overlay line)", () => {
    expect(T.WHAT_IS).toBe("What is this?");
    expect(T.whatIs1("14")).toBe("The 14 pages are the ones Cloudflare published Kitesurf figures for, captured once and replayed from this host. Each name links to the live site.");
    expect(T.whatIs4("40", "5")).toBe("Each side has the same 40 pinned CPUs and raises its renders in flight until they are full or render time spikes, then backs off. After a back-off a side holds for 5 minutes, then tries one more.");
    expect(T.WHAT_IS_OVERLAY).toBe("Text or a transform you add is put into the pages before they are rendered. Tilt is applied on the left only: Kitesurf doesn't render it.");
    expect([T.RECORDED_RUNS, T.NO_RECORDED_RUN]).toEqual(["Recorded runs", "No recorded run of this setup yet."]);
  });

  it("under the wall: one table and one line", () => {
    expect(T.linkedText(T.NOT_LIVE)).toBe("Not live. From the benchmark report.");
    expect(T.NOT_LIVE.link).toBe("benchmark report");
    expect(T.TABLE_CAPTION).toBe("This setup, on the replay");
    expect(T.tableSub("c", "2026-11-25", "i", "k")).toBe("c, 2026-11-25, i, kernel k; both sides running at their limit.");
    expect(T.linkedText(T.HOSTED_LINE)).toBe("Cloudflare's hosted Browser Run on the live sites: see the benchmark report.");
    expect(T.HOSTED_LINE.link).toBe("benchmark report");
    expect(T.linkedText(T.BUILD_LINE)).toBe("fcvm runs our Chromium build.");
    expect(T.BUILD_LINE.link).toBe("our Chromium build");
    expect(T.BUILD_URL).toBe("https://github.com/ejc3/fcvm/tree/main/bench/chromium-min");
    for (const s of [T.linkedText(T.BUILD_LINE), T.BUILD_LINE.link]) expect(T.isPageText(s), s).toBe(true);
  });

  it("lists the few strings TEXT.md does not give, and no more", () => {
    expect(Object.keys(T.NOT_IN_TEXT)).toEqual(["ago", "justNow", "noHost", "connecting", "cannotReachFleet", "oneOfEachPage", "failedRow", "curveWaiting", "noPages", "renderingFor"]);
    expect(T.NOT_IN_TEXT.renderingFor("4")).toBe("rendering 4 s");
    expect([T.isPageText("rendering 4 s"), T.isPageText("rendering a while")]).toEqual([true, false]);
    expect([T.ROW_ONE_OF_EACH, T.ROW_FAILED]).toEqual(["One of each page", "Failed"]);
  });
});

describe("isPageText", () => {
  it("takes the mode's strings filled in, and bare values", () => {
    for (const s of ["One VM per page", "VM 4,240", "283 ms", "example.com on fcvm: zoom in", "holding at 16; tries 17 in 4 min", "0:04", "1,440 ms", "23.6", 'On every page: "hi there" · Skew · 12 s left', "48 engines", "12 s ago"]) {
      expect(T.isPageText(s), s).toBe(true);
    }
  });
  it("refuses anything else", () => {
    for (const s of ["3.5/s", "every 2.8 s", "Loading...", "Connecting", "faster than Kitesurf", "added by a visitor", "Configuration", "202 requests a side"]) {
      expect(T.isPageText(s), s).toBe(false);
    }
  });
});

describe("review fix: a numeric template's arguments are numbers", () => {
  it("refuses a template filled with words where it gives a number", () => {
    for (const s of ["VM many", "holding at lots; tries more in some min", "No screenshot for a while. Trying again.", "Failed: none of all · none of all", "Live. Many CPUs a side. Each side adds renders in flight until its CPUs are full or render time spikes.", "On every page: Spin · 3 s left", "a while ago"]) {
      expect(T.isPageText(s), s).toBe(false);
    }
    for (const s of ["VM 1,204", "holding at 15; tries 16 in 4 min", "Failed: 0 of 1,622 · 0 of 1,760", "On every page: Spin · 3 s left".replace("Spin", "Skew")]) {
      expect(T.isPageText(s), s).toBe(true);
    }
  });
});
