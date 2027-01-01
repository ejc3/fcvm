import { defineConfig, devices } from "@playwright/test";
import base, { mockServer } from "./playwright.config.ts";

// The Wall as the site ships it with the EC2 comparison off: a mock fleet with no EC2 GPU.
export default defineConfig({
  ...base,
  testMatch: "fcvm-only.spec.ts",
  testIgnore: undefined,
  projects: [{ name: "fcvm-only", use: { ...devices["Desktop Chrome"], viewport: base.use!.viewport!, deviceScaleFactor: 1 } }],
  webServer: { ...mockServer, env: { ...mockServer.env, FLEET_MOCK_EC2_GPUS: "0" } },
});
