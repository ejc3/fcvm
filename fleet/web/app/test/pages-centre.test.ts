import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { Centre } from "../_wall/Pages.tsx";
import { initialState, verifyView, type PagesView } from "../../core/index.ts";

function minimalView(overrides: Partial<PagesView["centre"]>): PagesView {
  return {
    title: "One VM per page",
    landing: "",
    landingPhone: "",
    switchLabel: "Pages",
    online: true,
    empty: null,
    noVideo: null,
    halves: [
      { side: "fcvm", name: "fcvm", header: null, notApplied: null, setupLabel: "Setup", setup: [], fast: null, key: "", tiles: [] },
      { side: "kitesurf", name: "Kitesurf", header: null, notApplied: null, setupLabel: "Setup", setup: [], fast: null, key: "", tiles: [] },
    ],
    centre: {
      live: "Live. 40 CPUs each.",
      status: null,
      age: null,
      withheld: null,
      inFlight: null,
      states: [null, null],
      backoffs: [null, null],
      sooner: null,
      rate: null,
      cpu: null,
      around: [null, null],
      failed: null,
      curve: null,
      legend: [],
      ...overrides,
    },
    overlay: null,
    controls: null,
    reference: {
      heading: "",
      notLive: { before: "", link: "", after: "" },
      href: "",
      caption: "",
      sub: "",
      columns: ["fcvm", "Kitesurf"],
      rows: [],
      none: null,
      line: { before: "", link: "", after: "" },
      build: { before: "", link: "", after: "" },
      buildHref: "",
    },
    whatIs: { label: "What is this?", lines: [] },
    sleep: null,
    verify: verifyView(initialState()),
    want: 500,
    imageCapMs: 1000,
  };
}

describe("Centre fallback report age rendering", () => {
  it("renders fallback report age even when connection status is null", () => {
    const html = renderToStaticMarkup(createElement(Centre, { v: minimalView({ status: null, age: "12 s ago" }) }));
    expect(html).toContain('data-testid="pg-centre-status"');
    expect(html).toContain("12 s ago");
  });

  it("renders both connection status and report age when both are present, and omits the element when both are null", () => {
    const both = renderToStaticMarkup(createElement(Centre, { v: minimalView({ status: "Host unreachable.", age: "12 s ago" }) }));
    expect(both).toContain("Host unreachable.");
    expect(both).toContain("12 s ago");

    const neither = renderToStaticMarkup(createElement(Centre, { v: minimalView({ status: null, age: null }) }));
    expect(neither).not.toContain('data-testid="pg-centre-status"');
  });
});
