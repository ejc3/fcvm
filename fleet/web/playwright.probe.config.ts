import { defineConfig } from "@playwright/test";
import mc from "./playwright.minecraft.config.ts";
export default defineConfig({ ...mc, testMatch: "zz-probe.spec.ts" });
