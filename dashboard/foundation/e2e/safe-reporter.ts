import { rmSync } from "node:fs";
import { basename, join } from "node:path";
import type { Reporter, TestCase, TestResult } from "@playwright/test/reporter";

// Playwright errors and call logs can contain credential field values or page content.
export default class SafeReporter implements Reporter {
  private incomplete = false;

  printsToStdio() { return true; }

  onTestEnd(test: TestCase, result: TestResult) {
    const project = test.parent.project()?.name ?? "";
    if (result.status === "skipped") this.incomplete = true;
    if (project !== "sdk" && !/^(desktop|mobile)-(light|dark)$/.test(project)) return;
    const output = process.env.CANAVERAL_SHOTS_DIR;
    const suite = basename(test.location.file) === "cluster.spec.ts" ? "cluster" : "foundation";
    if (result.status === "passed" && output) rmSync(join(output, project, suite + "-last-checkpoint.png"), { force: true });
    const location = result.error?.location;
    const file = location && basename(location.file);
    const source = location && (file === "foundation.spec.ts" || file === "cluster.spec.ts" || file === "sdk.spec.ts" || file === "daemon.ts" || file === "evidence.ts")
      ? ` (${file}:${location.line})` : "";
    console.log(`${project}${suite === "cluster" ? " cluster" : ""}: ${result.status} (${result.duration} ms)${source}`);
  }

  onError() { console.error("Playwright reported a runner error."); }

  async onEnd() {
    if (this.incomplete) {
      console.error("Required browser or SDK tests were skipped.");
      return { status: "failed" as const };
    }
  }
}
