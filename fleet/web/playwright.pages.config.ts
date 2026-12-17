import { defineConfig, devices } from "@playwright/test";
import base, { mockServer, PORTS } from "./playwright.config.ts";

// Pages mode (`?mode=pages`) against a mock renders host (mock/renders.ts), on a desktop screen
// and on a phone. The host's frame socket and images listen on the port after the Minecraft
// suite's. The wall's suite runs against a mock with none, so its snapshots are unchanged. One
// change every 2 s from a viewer and none from everyone, so the suite can change the overlay
// several times; a searching side adds a render in flight every half second.
process.env.FLEET_E2E_RENDERS_PORT = String(PORTS.renders);

export default defineConfig({
  ...base,
  testMatch: "pages.spec.ts",
  testIgnore: undefined,
  projects: [
    { name: "desktop", use: { ...devices["Desktop Chrome"], viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1 } },
    { name: "phone", use: { ...devices["Pixel 7"] } },
  ],
  webServer: {
    ...mockServer,
    url: `http://localhost:${PORTS.web}/`,
    env: {
      ...mockServer.env,
      FLEET_MOCK_RENDERS: "1",
      FLEET_MOCK_RENDERS_PORT: String(PORTS.renders),
      FLEET_MOCK_RENDERS_CHANGE_S: "2",
      FLEET_MOCK_RENDERS_GLOBAL_S: "0",
      FLEET_MOCK_RENDERS_STEP_MS: "500",
    },
  },
});
