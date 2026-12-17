import { defineConfig, devices } from "@playwright/test";
import base, { mockServer, PORTS } from "./playwright.config.ts";

// Starts mode (`?mode=starts`): 1,000 starts/s Solari split-flap board against the mock
// coordinator's `/starts/v1` binary stream and `/starts/audit` NDJSON endpoint.
const viewport = base.use!.viewport!;

export default defineConfig({
  ...base,
  testMatch: "starts*.spec.ts",
  testIgnore: undefined,
  projects: [
    { name: "starts", use: { ...devices["Desktop Chrome"], viewport, deviceScaleFactor: 1 } },
  ],
  webServer: {
    ...mockServer,
    url: `http://localhost:${PORTS.web}/`,
    env: {
      ...mockServer.env,
      FLEET_MOCK_STARTS_RATE: "1000",
    },
  },
});
