import { beginInvocation, recordResult } from './web-evidence.mjs';

// Records what the required Vitest invocation itself ran, for the per-job coverage check
// (see web-evidence.mjs). It writes nothing unless the job's evidence step passed a
// directory and nonce. Names match Vitest's JSON reporter: describe titles and the test
// title joined by spaces.
export default class EvidenceReporter {
  constructor({ target } = {}) {
    if (!target) throw new Error('The evidence reporter needs a target name');
    this.target = target;
  }

  // Runs before any test. A second invocation with the same nonce throws here, which stops
  // the run, and leaves an attempt record that makes the check reject the suite.
  onInit(vitest) {
    this.vitest = vitest;
    this.started = beginInvocation({ file: `${this.target}.json`, format: 'vitest' });
  }

  onTestRunEnd(testModules, unhandledErrors, reason) {
    if (!this.started) return;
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
    recordResult(this.started, {
      target: this.target,
      status: reason === 'passed' && !unhandledErrors.length ? 'passed' : 'failed',
      retry: typeof retry === 'object' && retry !== null ? retry.count ?? 0 : retry ?? 0,
      tests,
    });
  }
}
