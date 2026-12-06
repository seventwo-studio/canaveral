import { rmSync } from "node:fs";
import { basename, join } from "node:path";
import type { Reporter, TestCase, TestResult } from "@playwright/test/reporter";

// Playwright errors and call logs can contain credential field values or page content.
export default class SafeReporter implements Reporter {
  printsToStdio() { return true; }

  onTestEnd(test: TestCase, result: TestResult) {
    const project = test.parent.project()?.name ?? "";
    if (!/^(desktop|mobile)-(light|dark)$/.test(project)) return;
    const output = process.env.CANAVERAL_SHOTS_DIR;
    if (result.status === "passed" && output) rmSync(join(output, project), { recursive: true, force: true });
    const location = result.error?.location;
    const file = location && basename(location.file);
    const source = location && (file === "foundation.spec.ts" || file === "daemon.ts" || file === "evidence.ts")
      ? ` (${file}:${location.line})` : "";
    console.log(`${project}: ${result.status} (${result.duration} ms)${source}`);
  }

  onError() { console.error("Playwright reported a runner error."); }
}
