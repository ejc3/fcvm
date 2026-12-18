import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { Starts } from "../_wall/Starts.tsx";

// A fleet page whose coordinator has published no Starts stream draws the board's overlay
// ("Connecting", "No host runs the Starts board now."). Nothing behind the board answers, so
// the board offers none of its controls: no Pause, no tap-to-inspect hint, no key hints.
function fleetPageWithNoStream(): string {
  return renderToStaticMarkup(createElement(Starts, { coordUrl: "wss://coordinator.example/live", directUrl: null }));
}

function pageWithAStream(): string {
  return renderToStaticMarkup(
    createElement(Starts, { coordUrl: "", directUrl: null, startsUrl: "wss://host.example/starts/v1" }),
  );
}

describe("Starts board controls", () => {
  it("offers no Pause, inspect hint or key hints while no stream is published", () => {
    const html = fleetPageWithNoStream();
    expect(html).toContain('data-testid="starts-fleet-overlay"');
    expect(html).not.toContain('data-testid="starts-pause"');
    expect(html).not.toContain("Tap any flap");
    expect(html).not.toContain("Space pause");
  });

  it("offers no sub-mode switch or sound button while no stream is published", () => {
    const html = fleetPageWithNoStream();
    expect(html).toContain('data-testid="starts-fleet-overlay"');
    expect(html).not.toContain('data-testid="starts-submodes"');
    expect(html).not.toContain('data-testid="starts-sound"');
  });

  it("offers them on a page with a stream", () => {
    const html = pageWithAStream();
    expect(html).not.toContain('data-testid="starts-fleet-overlay"');
    expect(html).toContain('data-testid="starts-pause"');
    expect(html).toContain("Tap any flap to inspect its VM receipt");
    expect(html).toContain("Space pause");
    expect(html).toContain('data-testid="starts-submodes"');
    expect(html).toContain('data-testid="starts-sound"');
  });
});
