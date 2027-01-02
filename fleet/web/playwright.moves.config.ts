import { defineConfig, devices } from "@playwright/test";
import base, { mockServer, PORTS } from "./playwright.config.ts";

// Moves mode (`?mode=moves`) against the mock's director and VM (mock/moves.ts), which share the
// mock coordinator's port. Nothing there moves by itself: each test starts the steps it looks at.
export default defineConfig({
  ...base,
  testMatch: "moves.spec.ts",
  testIgnore: undefined,
  projects: [{ name: "moves", use: { ...devices["Desktop Chrome"], viewport: { width: 1280, height: 900 }, deviceScaleFactor: 1 } }],
  webServer: {
    ...mockServer,
    url: `http://localhost:${PORTS.web}/`,
    env: { ...mockServer.env, FLEET_MOCK_MOVES: "1", FLEET_MOCK_MOVES_AUTO_MS: "0" },
  },
});
