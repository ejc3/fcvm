import { defineConfig, devices } from "@playwright/test";
import base, { mockServer, PORTS } from "./playwright.config.ts";

// Starts mode on the fleet path: the page learns the hosts that serve the board from the
// coordinator's state and moves between them. The mock coordinator is named by 127.0.0.2, which
// is not the loopback name the page treats as "serve Starts from the coordinator itself", so
// the page takes its Starts hosts from the state, as it does against a real fleet.
const viewport = base.use!.viewport!;

export default defineConfig({
  ...base,
  testMatch: "hosts-starts.spec.ts",
  testIgnore: undefined,
  projects: [{ name: "hosts-starts", use: { ...devices["Desktop Chrome"], viewport, deviceScaleFactor: 1 } }],
  webServer: {
    ...mockServer,
    // The page runs under `next dev`, which mounts it in React's strict mode (setup, cleanup,
    // setup), as development does; the first compile of the page takes a while.
    command: "node scripts/dev-mock.ts",
    timeout: 180_000,
    url: `http://localhost:${PORTS.web}/`,
    env: { ...mockServer.env, FLEET_MOCK_HOST: "127.0.0.2" },
  },
});
