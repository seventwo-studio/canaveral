import { fileURLToPath } from "node:url";
import { defineConfig } from "vitest/config";

// The per-job coverage check credits these tests only from what this run records itself
// (script/core/web-evidence.mjs), and never from a retried attempt.
const evidence = fileURLToPath(new URL("../../script/core/vitest-evidence-reporter.mjs", import.meta.url));

export default defineConfig({
  test: {
    retry: 0,
    reporters: process.env.CANAVERAL_EVIDENCE_DIR ? ["default", [evidence, { target: "sdk-unit" }]] : ["default"],
  },
});
