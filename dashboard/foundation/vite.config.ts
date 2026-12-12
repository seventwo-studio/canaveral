import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import react from "@vitejs/plugin-react";
import tailwind from "@tailwindcss/vite";
import { defineConfig } from "vitest/config";
import { bundledLicenses } from "./scripts/licenses";

const resolve = createRequire(import.meta.url).resolve;
const evidenceReporter = fileURLToPath(new URL("../../script/core/vitest-evidence-reporter.mjs", import.meta.url));
// Radix's dependencies ship native ES2019 builds alongside their
// downlevel builds. Current browsers can use the native ones without tslib.
const nativeModules = ["aria-hidden", "react-remove-scroll", "react-remove-scroll-bar",
  "react-style-singleton", "use-callback-ref", "use-sidecar"];

export default defineConfig({
  base: "/",
  plugins: [react(), tailwind(), bundledLicenses()],
  // Two safe compression passes fold the SDK tables and React/Radix helpers
  // further than the default minifier, keeping the complete app in budget.
  build: { minify: "terser", terserOptions: { compress: { passes: 2 } } },
  resolve: {
    alias: [
      { find: "@", replacement: fileURLToPath(new URL("./src", import.meta.url)) },
      ...nativeModules.map(name => ({
        find: new RegExp(`^${name}$`),
        replacement: resolve(`${name}/dist/es2019/index.js`),
      })),
    ],
  },
  test: { environment: "jsdom", environmentOptions: { jsdom: { url: "http://127.0.0.1" } },
    include: ["src/**/*.test.{ts,tsx}", "scripts/**/*.test.ts"],
    // The per-job coverage check credits these tests only from what this run records itself
    // (script/core/web-evidence.mjs), and never from a retried attempt.
    retry: 0,
    reporters: process.env.CANAVERAL_EVIDENCE_DIR ? ["default", [evidenceReporter, { target: "dashboard-unit" }]] : ["default"] },
});
