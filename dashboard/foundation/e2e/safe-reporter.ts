import { rmSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import type { FullConfig, FullResult, Reporter, TestCase, TestResult } from "@playwright/test/reporter";

interface Recorded { project: string; title: string; status: TestResult["status"]; expectedStatus: TestCase["expectedStatus"] }

/**
 * Playwright errors and call logs can contain credential field values or page content, so
 * this reporter prints only statuses and known source locations. It also records the
 * identifier and actual status of every test in `acceptance-results.json` next to the
 * configuration. The coverage checker credits a browser test on a runner only from that
 * file, written by the acceptance step on the same runner.
 */
export default class SafeReporter implements Reporter {
  private incomplete = false;
  private results = new Map<string, Recorded>();
  private file?: string;

  printsToStdio() { return true; }

  onBegin(config: FullConfig) {
    this.file = join(dirname(config.configFile ?? join(config.rootDir, "playwright.config.ts")), "acceptance-results.json");
    // A file left by an earlier run must never stand in for this one.
    rmSync(this.file, { force: true });
  }

  onTestEnd(test: TestCase, result: TestResult) {
    const project = test.parent.project()?.name ?? "";
    if (result.status === "skipped") this.incomplete = true;
    // Title path: root, project, file, describe blocks, test. A retry replaces the earlier result.
    this.results.set(test.id, {
      project, title: test.titlePath().slice(3).join(" "), status: result.status, expectedStatus: test.expectedStatus,
    });
    if (project !== "sdk" && !/^(desktop|mobile)-(light|dark)$/.test(project)) return;
    const output = process.env.CANAVERAL_SHOTS_DIR;
    if (result.status === "passed" && output) rmSync(join(output, project), { recursive: true, force: true });
    const location = result.error?.location;
    const file = location && basename(location.file);
    const source = location && (file === "foundation.spec.ts" || file === "sdk.spec.ts" || file === "daemon.ts" || file === "evidence.ts")
      ? ` (${file}:${location.line})` : "";
    console.log(`${project}: ${result.status} (${result.duration} ms)${source}`);
  }

  onError() { console.error("Playwright reported a runner error."); }

  async onEnd(result: FullResult) {
    const status = this.incomplete ? "failed" : result.status;
    if (this.file) writeFileSync(this.file, JSON.stringify({ version: 1, status, tests: [...this.results.values()] }));
    if (this.incomplete) {
      console.error("Required browser or SDK tests were skipped.");
      return { status: "failed" as const };
    }
  }
}
