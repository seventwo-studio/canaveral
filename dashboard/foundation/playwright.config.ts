import { defineConfig } from "@playwright/test";

const displays = [
  { name: "desktop", viewport: { width: 1280, height: 800 } },
  { name: "mobile", viewport: { width: 360, height: 740 } },
] as const;

export default defineConfig({
  testDir: "./e2e",
  timeout: 180_000,
  expect: { timeout: 15_000 },
  reporter: process.env.CI ? "./e2e/safe-reporter.ts" : "list",
  preserveOutput: process.env.CI ? "never" : "always",
  workers: 1,
  forbidOnly: true,
  // Coverage credits only a single passing first attempt (script/core/web-evidence.mjs).
  retries: 0,
  projects: [
    { name: "sdk", testMatch: "**/sdk.spec.ts" },
    ...displays.flatMap(({ name, viewport }) =>
      (["light", "dark"] as const).map(colorScheme => ({
        name: `${name}-${colorScheme}`, testIgnore: "**/sdk.spec.ts", use: { viewport, colorScheme },
      })),
    ),
  ],
  use: {
    browserName: "chromium",
    actionTimeout: 20_000,
    navigationTimeout: 30_000,
    trace: "off",
    screenshot: "off",
    video: "off",
  },
});
