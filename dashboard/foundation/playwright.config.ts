import { defineConfig } from "@playwright/test";

const displays = [
  { name: "desktop", viewport: { width: 1280, height: 800 } },
  { name: "mobile", viewport: { width: 360, height: 740 } },
] as const;

export default defineConfig({
  testDir: "./e2e",
  timeout: 120_000,
  workers: 1,
  projects: displays.flatMap(({ name, viewport }) =>
    (["light", "dark"] as const).map(colorScheme => ({ name: `${name}-${colorScheme}`, use: { viewport, colorScheme } })),
  ),
  use: {
    browserName: "chromium",
    trace: "off",
    screenshot: "off",
    video: "off",
  },
});
