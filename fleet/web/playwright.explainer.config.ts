import { defineConfig, devices } from "@playwright/test";
import base, { mockServer, PORTS } from "./playwright.config.ts";

// Each mode's explainer card as a first-time visitor gets it (app/_wall/Explainer.tsx), against a
// mock fleet that runs every mode's content, on a desktop screen and an iPhone's. The other
// suites keep the cards closed (FLEET_EXPLAINERS=closed in mockServer); this one does not.
process.env.FLEET_E2E_RENDERS_PORT = String(PORTS.renders);

export default defineConfig({
  ...base,
  testMatch: "explainer.spec.ts",
  testIgnore: undefined,
  projects: [
    { name: "desktop", use: { ...devices["Desktop Chrome"], viewport: { width: 1280, height: 800 }, deviceScaleFactor: 1 } },
    { name: "iphone", use: { ...devices["iPhone 13"], defaultBrowserType: "chromium" } },
    // WebKit (Playwright's Linux build, not Apple's Safari) runs the tests tagged @webkit: the ones
    // whose result depends on how the engine treats [inert] and focus.
    // The frame canvas in memory, as the base config's WebKit project has it: on a GPU canvas drawn
    // in a worker this WebKit build aborts in Skia's GPU flush (#1523). No cookies, so the card shows.
    {
      name: "webkit",
      grep: /@webkit/,
      use: {
        ...devices["Desktop Safari"],
        viewport: { width: 1280, height: 800 },
        deviceScaleFactor: 1,
        storageState: { cookies: [], origins: [{ origin: `http://localhost:${PORTS.web}`, localStorage: [{ name: "fleet-wall.canvas", value: "cpu" }] }] },
      },
    },
  ],
  webServer: {
    ...mockServer,
    url: `http://localhost:${PORTS.web}/`,
    env: {
      ...mockServer.env,
      FLEET_EXPLAINERS: "",
      FLEET_MOCK_MOVES: "1",
      FLEET_MOCK_PHONES: "4",
      FLEET_MOCK_WINDOWS: "4",
      FLEET_MOCK_POTATO_PLAYERS: "8",
      FLEET_MOCK_MINECRAFT: "4",
      FLEET_MOCK_MINECRAFT_PORT: String(PORTS.minecraft),
      FLEET_MOCK_MINECRAFT_JOIN_ZONE: "mc.example.test",
      FLEET_MOCK_RENDERS: "1",
      FLEET_MOCK_RENDERS_PORT: String(PORTS.renders),
    },
  },
});
