import { rmSync } from "node:fs";
import { basename, join } from "node:path";
import type { FullConfig, FullResult, Reporter, TestCase, TestResult } from "@playwright/test/reporter";
import { beginInvocation, recordResult, type Invocation } from "../../../script/core/web-evidence.mjs";

interface Attempt { status: TestResult["status"]; retry: number }
interface Recorded { project: string; title: string; expectedStatus: TestCase["expectedStatus"]; attempts: Attempt[] }

/**
 * Playwright errors and call logs can contain credential field values or page content, so
 * this reporter prints only statuses and known source locations. When the job's evidence
 * step passed CANAVERAL_EVIDENCE_DIR and CANAVERAL_EVIDENCE_NONCE, it also records every
 * attempt of every test, the configured retries and the nonce in `browser.json` there. The
 * coverage checker credits a browser test on a runner only from that file, and only for a
 * single passing first attempt of a test expected to pass (script/core/web-evidence.mjs).
 * The suite runs once per nonce: a second invocation fails and nothing it does is credited.
 */
export default class SafeReporter implements Reporter {
  private incomplete = false;
  private results = new Map<string, Recorded>();
  private projects: { name: string; retries: number }[] = [];
  private started?: Invocation;
  private refused = false;

  printsToStdio() { return true; }

  onBegin(config: FullConfig) {
    this.projects = config.projects.map(project => ({ name: project.name, retries: project.retries }));
    try {
      // Before any test runs. A second invocation with this nonce is refused here, and the
      // attempt it recorded makes the check reject the suite.
      this.started = beginInvocation({ file: "browser.json", format: "playwright" });
    } catch (error) {
      this.refused = true;
      console.error(error instanceof Error ? error.message : "The browser suite could not record its start.");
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
    const suite = basename(test.location.file) === "cluster.spec.ts" ? "cluster" : "foundation";
    if (result.status === "passed" && output) rmSync(join(output, project, suite + "-last-checkpoint.png"), { force: true });
    const location = result.error?.location;
    const file = location && basename(location.file);
    const source = location && (file === "foundation.spec.ts" || file === "cluster.spec.ts" || file === "sdk.spec.ts" || file === "daemon.ts" || file === "evidence.ts")
      ? ` (${file}:${location.line})` : "";
    console.log(`${project}${suite === "cluster" ? " cluster" : ""}: ${result.status} (${result.duration} ms)${source}`);
  }

  onError() { console.error("Playwright reported a runner error."); }

  async onEnd(result: FullResult) {
    if (this.refused) return { status: "failed" as const };
    const status = this.incomplete ? "failed" : result.status;
    if (this.started) recordResult(this.started, { status, projects: this.projects, tests: [...this.results.values()] });
    if (this.incomplete) {
      console.error("Required browser or SDK tests were skipped.");
      return { status: "failed" as const };
    }
  }
}
