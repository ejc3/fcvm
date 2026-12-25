import { defineConfig, devices } from "@playwright/test";
import base, { mockServer, PORTS } from "./playwright.config.ts";
import minecraft from "./playwright.minecraft.config.ts";
import pages from "./playwright.pages.config.ts";
import phones from "./playwright.phones.config.ts";
import potato from "./playwright.potato.config.ts";
import windows from "./playwright.windows.config.ts";

// The machine line and panel, against a mock that runs every mode. As in hosts-starts, the mock
// coordinator is named by 127.0.0.2, so Starts is on the fleet path, where it hears of machines.
const viewport = base.use!.viewport!;
const env = (c: typeof base): Record<string, string> => (Array.isArray(c.webServer) ? c.webServer[0]! : c.webServer!).env as Record<string, string>;

export default defineConfig({
  ...base,
  testMatch: "machine.spec.ts",
  testIgnore: undefined,
  projects: [{ name: "machine", use: { ...devices["Desktop Chrome"], viewport, deviceScaleFactor: 1 } }],
  webServer: {
    ...mockServer,
    timeout: 120_000,
    url: `http://localhost:${PORTS.web}/`,
    env: { ...mockServer.env, ...env(phones), ...env(windows), ...env(minecraft), ...env(potato), ...env(pages), FLEET_MOCK_HOST: "127.0.0.2", FLEET_MOCK_MACHINE_MS: "500" },
  },
});
