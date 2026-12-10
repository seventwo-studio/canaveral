import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

// Records what the required Vitest invocation itself ran, for the per-job coverage check
// (see web-evidence.mjs). It writes nothing unless the job's evidence step passed a
// directory and nonce. Names match Vitest's JSON reporter: describe titles and the test
// title joined by spaces.
export default class EvidenceReporter {
  constructor({ target } = {}) {
    if (!target) throw new Error('The evidence reporter needs a target name');
    this.target = target;
  }

  onInit(vitest) {
    this.vitest = vitest;
  }

  onTestRunEnd(testModules, unhandledErrors, reason) {
    const dir = process.env.CANAVERAL_EVIDENCE_DIR;
    const nonce = process.env.CANAVERAL_EVIDENCE_NONCE;
    if (!dir || !nonce) return;
    const tests = [];
    for (const module of testModules) {
      for (const test of module.children.allTests()) {
        const titles = [test.name];
        for (let parent = test.parent; parent?.type === 'suite'; parent = parent.parent) titles.unshift(parent.name);
        const diagnostic = test.diagnostic();
        tests.push({
          name: titles.join(' '),
          state: test.result().state,
          mode: test.options.mode,
          fails: test.options.fails === true,
          retryCount: diagnostic?.retryCount ?? 0,
          repeatCount: diagnostic?.repeatCount ?? 0,
        });
      }
    }
    const retry = this.vitest?.config?.retry;
    writeFileSync(join(dir, `${this.target}.json`), JSON.stringify({
      version: 2,
      format: 'vitest',
      nonce,
      target: this.target,
      status: reason === 'passed' && !unhandledErrors.length ? 'passed' : 'failed',
      retry: typeof retry === 'object' && retry !== null ? retry.count ?? 0 : retry ?? 0,
      tests,
    }));
  }
}
