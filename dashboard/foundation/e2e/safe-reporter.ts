import { rmSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";
import type { FullConfig, FullResult, Reporter, TestCase, TestResult } from "@playwright/test/reporter";

interface Attempt { status: TestResult["status"]; retry: number }
interface Recorded { project: string; title: string; expectedStatus: TestCase["expectedStatus"]; attempts: Attempt[] }

/**
 * Playwright errors and call logs can contain credential field values or page content, so
 * this reporter prints only statuses and known source locations. When the job's evidence
 * step passed CANAVERAL_EVIDENCE_DIR and CANAVERAL_EVIDENCE_NONCE, it also records every
 * attempt of every test, the configured retries and the nonce in `browser.json` there. The
 * coverage checker credits a browser test on a runner only from that file, and only for a
 * single passing first attempt of a test expected to pass (script/core/web-evidence.mjs).
 */
export default class SafeReporter implements Reporter {
  private incomplete = false;
  private results = new Map<string, Recorded>();
  private projects: { name: string; retries: number }[] = [];
  private file?: string;

  printsToStdio() { return true; }

  onBegin(config: FullConfig) {
    this.projects = config.projects.map(project => ({ name: project.name, retries: project.retries }));
    const dir = process.env.CANAVERAL_EVIDENCE_DIR;
    if (dir && process.env.CANAVERAL_EVIDENCE_NONCE) {
      this.file = join(dir, "browser.json");
      // A file left by an earlier run must never stand in for this one.
      rmSync(this.file, { force: true });
    }
  }

  onTestEnd(test: TestCase, result: TestResult) {
    const project = test.parent.project()?.name ?? "";
    if (result.status === "skipped") this.incomplete = true;
    // Title path: root, project, file, describe blocks, test. Every attempt is kept.
    const recorded = this.results.get(test.id) ?? {
      project, title: test.titlePath().slice(3).join(" "), expectedStatus: test.expectedStatus, attempts: [],
    };
    recorded.attempts.push({ status: result.status, retry: result.retry });
    this.results.set(test.id, recorded);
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
    if (this.file) {
      writeFileSync(this.file, JSON.stringify({
        version: 2, format: "playwright", nonce: process.env.CANAVERAL_EVIDENCE_NONCE,
        status, projects: this.projects, tests: [...this.results.values()],
      }));
    }
    if (this.incomplete) {
      console.error("Required browser or SDK tests were skipped.");
      return { status: "failed" as const };
    }
  }
}
