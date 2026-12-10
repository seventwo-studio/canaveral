import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { parse } from 'yaml';
import { repositoryWorkflows, triggerIssues, checkRegistry, checkSkippedTests, configLimits, jobRunners, leaseInventories, parseLeaseInventory, rustMembers, selectRustTests, simpleCommand, swiftTestNames, webInventory } from './check-coverage.mjs';
import { sdkCapabilities, webRuns, webTestSources } from './foundation-web.coverage.mjs';
import { beginInvocation, createEvidence, evidenceCommand, evidenceLocation, readEvidence, recordResult } from './web-evidence.mjs';
import EvidenceReporter from './vitest-evidence-reporter.mjs';
import { concurrencyGroup, condition, coreJobsInput, coreResultsOutput, gateEnv, gateName } from './ci-plan.mjs';

test('Swift inventory selects the workflow filter within the registered target', () => {
  const inventory = [
    'CanaveralVMHelperTests.ProtocolTests/testWire',
    'CanaveralVMHelperTests.WatchdogProcessTests/testProcess',
    'CanaveralVMHelperTests.UnselectedTests/testAbsent',
    'OtherTarget.ProtocolTests/testOtherTarget',
    'warning: SwiftPM diagnostic',
  ].join('\n');
  assert.deepEqual(swiftTestNames(inventory, 'CanaveralVMHelperTests', 'ProtocolTests|WatchdogProcessTests'), [
    'CanaveralVMHelperTests::ProtocolTests.testWire',
    'CanaveralVMHelperTests::WatchdogProcessTests.testProcess',
  ]);
});

test('privileged inventory selects only its explicitly launched ignored cases', () => {
  const all = ['portable', 'preflight', 'wire', 'unrelated'];
  const ignored = ['preflight', 'wire', 'unrelated'];
  assert.deepEqual(selectRustTests(all, ignored, ['preflight', 'wire']), {
    names: ['preflight', 'wire'], skipped: [],
  });
  assert.throws(() => selectRustTests(all, ignored, ['missing']), /Missing explicit ignored test/);
  assert.throws(() => selectRustTests(all, ignored, ['portable']), /Missing explicit ignored test/);
});

function fixture() {
  const command = 'cargo test --locked';
  return {
    map: { coverage: [{ capabilities: ['api:list'], checks: [{ job: 'core/foundation', tests: ['http::verified'] }] }] },
    sources: { api: ['api:list'] },
    inventories: { 'core/foundation': { commands: [command], tests: new Set(['http::verified']) } },
    validate: {
      on: { pull_request: { types: ['opened', 'synchronize', 'reopened', 'labeled', 'ready_for_review', 'converted_to_draft', 'edited'] } },
      concurrency: { group: concurrencyGroup, 'cancel-in-progress': "${{ github.event_name == 'pull_request' }}" },
      jobs: {
        detect: {},
        core: { uses: './.github/workflows/core.yaml', needs: 'detect', if: condition('core'), with: { jobs: coreJobsInput } },
        'ci-required': { name: gateName, needs: ['detect', 'core'], if: '${{ always() }}', permissions: { contents: 'read', 'pull-requests': 'read' }, steps: [
          { run: 'node script/core/ci-gate.mjs', env: { ...gateEnv } },
          { if: 'cancelled()', run: 'exit 1' },
        ] },
      },
    },
    core: { on: { workflow_call: { outputs: { results: { value: coreResultsOutput } } } },
      jobs: { foundation: { if: condition('core/foundation'), steps: [{ run: command }] } } },
    // The fixture area covers the whole Cargo workspace, as its commands read it.
    scopes: { paths: { core: [] }, cargo: { core: { workspaceExcept: [] } }, jobs: { 'core/foundation': ['core'] } },
  };
}

// A core job registered with an area, as every workflow job must be.
function addCoreJob(data, id, job) {
  data.core.jobs[id] = { if: condition('core/' + id), ...job };
  data.scopes.jobs['core/' + id] = ['core'];
}

test('complete registry passes', () => {
  assert.doesNotThrow(() => checkRegistry(fixture()));
});

test('default pull request events omit required review and retarget runs', () => {
  const data = fixture();
  data.validate.on.pull_request = null;
  assert.throws(() => checkRegistry(data), /The unfiltered pull_request workflow must call core.yaml/);
});

test('missing derived capability fails', () => {
  const data = fixture();
  data.map.coverage.pop();
  assert.throws(() => checkRegistry(data), /Missing capability api:list/);
});

test('snapshot receiver and compaction limits are derived from Rust', () => {
  const limits = configLimits();
  assert.ok(limits.includes('snapshot_total_bytes'));
  assert.ok(limits.includes('snapshot_frame_bytes'));
  assert.ok(limits.includes('compaction.entries'));
  assert.ok(limits.includes('compaction.bytes'));
  assert.ok(limits.includes('compaction.retained_entries'));
});

test('unserved API route can be declared uncovered with an owner and reason', () => {
  const data = fixture();
  data.sources.api.push('api:future');
  data.map.uncovered = [{ capability: 'api:future', package: 'Node enrolment', reason: 'Route not served' }];
  assert.doesNotThrow(() => checkRegistry(data));

  data.map.uncovered[0].reason = '';
  assert.throws(() => checkRegistry(data), /needs a package and reason/);

  data.map.uncovered = [{ capability: 'api:list', package: 'Node enrolment', reason: 'Route not served' }];
  assert.throws(() => checkRegistry(data), /Duplicate capability api:list/);

  data.sources.error = ['error:missing'];
  data.map.uncovered[0].capability = 'error:missing';
  assert.throws(() => checkRegistry(data), /Unknown or non-API uncovered capability error:missing/);
});

test('missing or ignored test fails', () => {
  const data = fixture();
  data.map.coverage[0].checks[0].tests = ['http::unlisted'];
  assert.throws(() => checkRegistry(data), /Unknown or ignored test http::unlisted/);
});

test('nonexistent hosted job fails', () => {
  const data = fixture();
  data.map.coverage[0].checks[0].job = 'core/unknown';
  assert.throws(() => checkRegistry(data), /Unknown hosted job core\/unknown/);
});

test('job missing from ci-required fails', () => {
  const data = fixture();
  data.validate.jobs['ci-required'].needs.pop();
  assert.throws(() => checkRegistry(data), /core\/foundation is missing from the mandatory ci-required set/);
});

test('job skipped on pull requests fails', () => {
  const data = fixture();
  data.core.jobs.foundation.if = "github.event_name == 'workflow_dispatch'";
  assert.throws(() => checkRegistry(data), /core\/foundation is missing from the mandatory ci-required set/);
});

test('a registered area flag is a sanctioned hosted job condition', () => {
  const data = fixture();
  assert.doesNotThrow(() => checkRegistry(data));
  delete data.core.jobs.foundation.if;
  assert.throws(() => checkRegistry(data), /Unsanctioned condition for job core\/foundation/);
});

test('a workflow job missing from the area map fails the check', () => {
  const data = fixture();
  delete data.scopes.jobs['core/foundation'];
  assert.throws(() => checkRegistry(data), /Job core\/foundation has no inputs in script\/core\/ci-areas.json/);
  const top = fixture();
  top.validate.jobs.sibling = { needs: 'detect', if: condition('sibling') };
  top.validate.jobs['ci-required'].needs.push('sibling');
  assert.throws(() => checkRegistry(top), /Job sibling has no inputs in script\/core\/ci-areas.json/);
  top.scopes.jobs.sibling = ['core'];
  assert.doesNotThrow(() => checkRegistry(top));
});

test('scoped jobs must have at least one known area', () => {
  const data = fixture();
  data.scopes.jobs['core/foundation'] = [];
  assert.throws(() => checkRegistry(data), /nonempty list of known areas/);
});

test('optional core jobs must use their scope when present', () => {
  const data = fixture();
  data.scopes.optionalJobs = { 'core/lab': ['core'] };
  assert.doesNotThrow(() => checkRegistry(data));
  data.core.jobs.lab = {};
  assert.throws(() => checkRegistry(data), /Unsanctioned condition for job core\/lab/);
  data.core.jobs.lab.if = condition('core/lab');
  assert.doesNotThrow(() => checkRegistry(data));
});

test('a sibling job outside coverage must still be accounted for', () => {
  const data = fixture();
  data.validate.jobs.sibling = {};
  assert.throws(() => checkRegistry(data), /Job sibling is missing from ci-required accounting/);
});

test('test command removed from the workflow fails', () => {
  const data = fixture();
  data.core.jobs.foundation.steps.pop();
  assert.throws(() => checkRegistry(data), /A test command is absent or conditional/);
});

const leaseChecks = [
  'lease-model::proofs/PinInduction/none/pass',
  'lease-model::projection/RaftProjectionPairSix/none/pass',
  'lease-model::mutations/PinInduction/volatile-pin/Retention',
  'lease-model::witnesses/TargetPin/none/NoUnrelatedCarry/NoUnrelatedCarry',
];

function leaseFixture() {
  const data = fixture();
  const suites = leaseInventories(leaseChecks.join('\n'));
  Object.assign(data.inventories, suites);
  for (const [job, suite] of Object.entries(suites)) {
    addCoreJob(data, job.slice(5), { steps: suite.commands.map(run => ({ run })) });
  }
  data.map.coverage.push({
    capabilities: ['feature:lease-fixture'],
    checks: Object.entries(suites).map(([job, suite]) => ({ job, tests: [...suite.tests] })),
  });
  return data;
}

test('lease inventory rejects a missing suite or duplicate check', () => {
  assert.throws(() => parseLeaseInventory(leaseChecks.slice(0, 2).join('\n')), /incomplete lease inventory/);
  assert.throws(() => parseLeaseInventory([...leaseChecks, leaseChecks[0]].join('\n')), /Duplicate/);
});

test('lease inventory rejects a missing configuration before starting TLC', () => {
  const directory = mkdtempSync(join(tmpdir(), 'lease-inventory-'));
  try {
    const runner = join(directory, 'check.sh');
    copyFileSync(new URL('../../models/lease/check.sh', import.meta.url), runner);
    const result = spawnSync('sh', [runner, 'inventory'], { encoding: 'utf8' });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /^Missing TLC configuration or module: \w+\.cfg \/ \w+\.tla\n$/);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test('lease inventory rejects a configuration that drops a pinned property', () => {
  const directory = mkdtempSync(join(tmpdir(), 'lease-declarations-'));
  try {
    const source = new URL('../../models/lease/', import.meta.url);
    for (const file of readdirSync(source)) {
      if (/\.(cfg|tla|sh)$/.test(file)) copyFileSync(new URL(file, source), join(directory, file));
    }
    const config = join(directory, 'RaftProjectionPairSix.cfg');
    const original = readFileSync(config, 'utf8');
    assert.match(original, /^PROPERTY ProjectionStep$/m);
    assert.equal(spawnSync('sh', [join(directory, 'check.sh'), 'inventory'], { encoding: 'utf8' }).status, 0);
    writeFileSync(config, original.replace(/^PROPERTY ProjectionStep\n/m, ''));
    const result = spawnSync('sh', [join(directory, 'check.sh'), 'inventory'], { encoding: 'utf8' });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /^Configuration RaftProjectionPairSix\.cfg declares ".*", pinned ".*prop:ProjectionStep.*"\n$/);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test('removing a mapped lease mutation fails coverage', () => {
  const data = leaseFixture();
  data.inventories['core/lease-mutations'].tests.delete(leaseChecks[2]);
  assert.throws(() => checkRegistry(data), /Unknown or ignored test .*volatile-pin/);
});

test('a hosted lease check without a capability mapping fails coverage', () => {
  const data = leaseFixture();
  assert.doesNotThrow(() => checkRegistry(data));
  data.map.coverage.at(-1).checks.pop();
  assert.throws(() => checkRegistry(data), /Missing coverage mapping .*NoUnrelatedCarry/);
});

test('a selected lease job checks only its own suite mappings', () => {
  const data = leaseFixture();
  const selectedJob = 'core/lease-proofs';
  // The --job run keeps only the selected job's checks, as main() does.
  data.sources = {};
  data.map.coverage = data.map.coverage.flatMap(group => {
    const checks = group.checks.filter(check => check.job === selectedJob);
    return checks.length ? [{ ...group, checks }] : [];
  });
  assert.doesNotThrow(() => checkRegistry({ ...data, selectedJob }));
  data.map.coverage.at(-1).checks[0].tests = [];
  assert.throws(() => checkRegistry({ ...data, selectedJob }), /Missing coverage mapping .*proofs\/PinInduction/);
  assert.doesNotThrow(() => checkRegistry({ ...data, selectedJob: 'core/foundation', map: fixture().map }));
});

test('an uncovered capability requires a reason and cannot also be covered', () => {
  const data = fixture();
  data.map.uncovered = [{ capability: 'feature:hardware-trial', reason: 'Requires a native host' }];
  assert.doesNotThrow(() => checkRegistry(data));
  data.map.uncovered[0].reason = ' ';
  assert.throws(() => checkRegistry(data), /require a feature capability and a reason/);
  data.map.uncovered[0].reason = 'Requires a native host';
  data.map.coverage[0].capabilities.push('feature:hardware-trial');
  assert.throws(() => checkRegistry(data), /Duplicate capability feature:hardware-trial/);
});

test('new OpenAPI operations also require independent SDK method coverage', () => {
  const data = fixture();
  data.sources.sdk = sdkCapabilities({ paths: {
    '/things': { parameters: [], get: { operationId: 'list' }, put: { operationId: 'create' } },
    '/watch': { get: { operationId: 'watchResources' } },
  } });
  assert.deepEqual(data.sources.sdk, ['sdk-method:list', 'sdk-method:create', 'sdk-method:watchResources']);
  assert.throws(() => checkRegistry(data), /Missing capability sdk-method:watchResources/);
});

// Evidence a reporter wrote in this job run. `tests` lists the recorded entries.
const vitestReport = (tests, extra = {}) => ({ version: 2, format: 'vitest', nonce: 'n', status: 'passed', retry: 0, tests, ...extra });
const vitestTest = (name, extra = {}) => ({ name, state: 'passed', mode: 'run', fails: false, retryCount: 0, repeatCount: 0, ...extra });
const browserReport = (tests, extra = {}) => ({
  version: 2, format: 'playwright', nonce: 'n', status: 'passed', projects: [{ name: 'desktop-light', retries: 0 }], tests, ...extra,
});
const browserTest = (project, attempts, expectedStatus = 'passed') => ({ project, title: 'installation acceptance', expectedStatus, attempts });

test('vitest evidence credits only an ordinary first-attempt pass', () => {
  const vitest = webInventory(vitestReport([
    vitestTest('contract methods list'),
    vitestTest('contract methods disabled', { state: 'skipped', mode: 'skip' }),
    vitestTest('contract methods todo', { state: 'skipped', mode: 'todo' }),
    // it.fails passes when its body fails: an expected failure earns nothing.
    vitestTest('contract methods expected failure', { fails: true }),
    // Passed only on a retry, or only as one of several repeats.
    vitestTest('contract methods flaky', { retryCount: 1 }),
    vitestTest('contract methods repeated', { repeatCount: 2 }),
  ]), 'vitest', 'sdk-unit');
  assert.deepEqual([...vitest.names], ['sdk-unit::contract methods list']);
  assert.deepEqual([...vitest.skipped], [
    'sdk-unit::contract methods disabled', 'sdk-unit::contract methods todo', 'sdk-unit::contract methods expected failure',
    'sdk-unit::contract methods flaky', 'sdk-unit::contract methods repeated',
  ]);
  // Anything not credited is an undeclared skip, which fails the check.
  assert.throws(() => checkSkippedTests({ quarantine: [], extended: [] }, vitest.skipped, '2026-12-10'), /Undeclared skipped test/);
  assert.throws(() => webInventory(vitestReport([vitestTest('a')], { status: 'failed' }), 'vitest', 'sdk-unit'), /did not record a passing result/);
  assert.throws(() => webInventory(vitestReport([vitestTest('a')], { retry: 2 }), 'vitest', 'sdk-unit'), /retries are configured/);
  assert.throws(() => webInventory({ success: true, testResults: [] }, 'vitest', 'sdk-unit'), /did not record a passing result/);
});

test('browser evidence credits only a single passing first attempt of a test expected to pass', () => {
  const playwright = webInventory(browserReport([
    browserTest('desktop-light', [{ status: 'passed', retry: 0 }]),
    browserTest('mobile-dark', [{ status: 'skipped', retry: 0 }], 'skipped'),
    // test.fail(): ran, failed as expected.
    browserTest('mobile-light', [{ status: 'failed', retry: 0 }], 'failed'),
    // test.fixme(): never ran.
    browserTest('desktop-dark', [{ status: 'skipped', retry: 0 }], 'skipped'),
    // Failed, then passed on a retry: Playwright calls it flaky and the run still passes.
    browserTest('sdk', [{ status: 'failed', retry: 0 }, { status: 'passed', retry: 1 }]),
    // A lone passing attempt that is itself a retry.
    { ...browserTest('sdk', [{ status: 'passed', retry: 1 }]), title: 'retried alone' },
    { ...browserTest('sdk', []), title: 'no attempt' },
  ]), 'playwright');
  assert.deepEqual([...playwright.names], ['browser-desktop-light::installation acceptance']);
  assert.deepEqual([...playwright.skipped].sort(), [
    'browser-desktop-dark::installation acceptance', 'browser-mobile-dark::installation acceptance',
    'browser-mobile-light::installation acceptance', 'browser-sdk::installation acceptance',
    'browser-sdk::no attempt', 'browser-sdk::retried alone',
  ]);
  assert.throws(() => webInventory(browserReport([], { status: 'failed' }), 'playwright'), /did not record a passing result/);
  assert.throws(() => webInventory({ suites: [] }, 'playwright'), /did not record a passing result/);
  const retrying = browserReport([browserTest('desktop-light', [{ status: 'passed', retry: 0 }])], {
    projects: [{ name: 'desktop-light', retries: 0 }, { name: 'mobile-dark', retries: 1 }],
  });
  assert.throws(() => webInventory(retrying, 'playwright'), /retries are configured/);
  assert.throws(() => webInventory(browserReport([browserTest('desktop-light', [{ status: 'passed', retry: 0 }])], { projects: undefined }), 'playwright'),
    /retries are configured/);
});

test('evidence is read only from this job run\'s fresh directory with its nonce', () => {
  const temp = mkdtempSync(join(tmpdir(), 'canaveral-runner-'));
  const checkout = mkdtempSync(join(tmpdir(), 'canaveral-checkout-'));
  try {
    const { dir, nonce } = createEvidence({ RUNNER_TEMP: temp });
    const env = { CANAVERAL_EVIDENCE_DIR: dir, CANAVERAL_EVIDENCE_NONCE: nonce, GITHUB_ACTIONS: 'true', RUNNER_TEMP: temp };
    assert.match(nonce, /^[0-9a-f]{64}$/);
    assert.notEqual(createEvidence({ RUNNER_TEMP: temp }).dir, dir);
    // As the reporters write it: an attempt and a start record, then the result, all from
    // one invocation.
    const write = (file, report) => {
      const started = beginInvocation({ file, format: report.format ?? 'vitest', env });
      writeFileSync(join(dir, file), JSON.stringify({ ...report, invocation: started.invocation }));
    };
    write('sdk-unit.json', vitestReport([vitestTest('a')], { nonce }));
    assert.equal(readEvidence({ file: 'sdk-unit.json', format: 'vitest', env, checkout }).tests.length, 1);
    // A report from another run, or one without a nonce, is rejected.
    write('stale.json', vitestReport([vitestTest('a')], { nonce: 'f'.repeat(64) }));
    assert.throws(() => readEvidence({ file: 'stale.json', format: 'vitest', env, checkout }), /not written by this job run/);
    write('bare.json', { ...vitestReport([vitestTest('a')]), nonce: undefined });
    assert.throws(() => readEvidence({ file: 'bare.json', format: 'vitest', env, checkout }), /not written by this job run/);
    write('old.json', { version: 1, format: 'playwright', status: 'passed', tests: [] });
    assert.throws(() => readEvidence({ file: 'old.json', format: 'playwright', env, checkout }), /not written by this job run/);
    assert.throws(() => readEvidence({ file: 'sdk-unit.json', format: 'playwright', env, checkout }), /not written by this job run/);
    assert.throws(() => readEvidence({ file: 'missing.json', format: 'vitest', env, checkout }), /No vitest results/);
    // The directory and nonce must come from the job's evidence step.
    assert.throws(() => evidenceLocation({ env: { ...env, CANAVERAL_EVIDENCE_NONCE: undefined }, checkout }), /evidence step/);
    assert.throws(() => evidenceLocation({ env: { ...env, CANAVERAL_EVIDENCE_NONCE: 'short' }, checkout }), /evidence step/);
    // Never a checked-out (or cached) path, nor a directory the evidence step did not create.
    const inCheckout = createEvidence({ RUNNER_TEMP: checkout }).dir;
    assert.throws(() => evidenceLocation({ env: { ...env, CANAVERAL_EVIDENCE_DIR: inCheckout, RUNNER_TEMP: checkout }, checkout }), /not a fresh per-job directory/);
    assert.throws(() => evidenceLocation({ env: { ...env, CANAVERAL_EVIDENCE_DIR: temp }, checkout }), /not a fresh per-job directory/);
    assert.throws(() => evidenceLocation({ env: { ...env, CANAVERAL_EVIDENCE_DIR: 'canaveral-evidence-x' }, checkout }), /not a fresh per-job directory/);
    const elsewhere = createEvidence({ RUNNER_TEMP: tmpdir() }).dir;
    try {
      assert.throws(() => evidenceLocation({ env: { ...env, CANAVERAL_EVIDENCE_DIR: elsewhere }, checkout }), /not a fresh per-job directory/);
      assert.doesNotThrow(() => evidenceLocation({ env: { ...env, CANAVERAL_EVIDENCE_DIR: elsewhere, GITHUB_ACTIONS: undefined }, checkout }));
    } finally {
      rmSync(elsewhere, { recursive: true, force: true });
    }
  } finally {
    rmSync(temp, { recursive: true, force: true });
    rmSync(checkout, { recursive: true, force: true });
  }
});

test('the evidence step hands a fresh directory and nonce to later steps', () => {
  const temp = mkdtempSync(join(tmpdir(), 'canaveral-runner-'));
  try {
    const output = join(temp, 'output');
    writeFileSync(output, '');
    const script = fileURLToPath(new URL('./web-evidence.mjs', import.meta.url));
    for (let run = 0; run < 2; run++) {
      const result = spawnSync(process.execPath, [script], { env: { ...process.env, RUNNER_TEMP: temp, GITHUB_OUTPUT: output }, encoding: 'utf8' });
      assert.equal(result.status, 0, result.stderr);
    }
    const lines = readFileSync(output, 'utf8').trim().split('\n');
    const values = key => lines.filter(line => line.startsWith(`${key}=`)).map(line => line.slice(key.length + 1));
    assert.equal(values('dir').length, 2);
    assert.notEqual(values('dir')[0], values('dir')[1]);
    assert.notEqual(values('nonce')[0], values('nonce')[1]);
    for (const dir of values('dir')) {
      assert.ok(statSync(dir).isDirectory());
      assert.equal(readdirSync(dir).length, 0);
      assert.ok(dir.startsWith(temp));
    }
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test('the vitest reporter records each test with its expected-failure and retry state', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'canaveral-evidence-'));
  const saved = { dir: process.env.CANAVERAL_EVIDENCE_DIR, nonce: process.env.CANAVERAL_EVIDENCE_NONCE };
  try {
    process.env.CANAVERAL_EVIDENCE_DIR = dir;
    process.env.CANAVERAL_EVIDENCE_NONCE = 'a'.repeat(64);
    const module = { type: 'module' };
    const suite = { type: 'suite', name: 'contract methods', parent: module };
    const testCase = (name, parent, options, state, diagnostic) => ({
      name, parent, options: { mode: 'run', ...options }, result: () => ({ state }), diagnostic: () => diagnostic,
    });
    module.children = { allTests: function* () {
      yield testCase('list', suite, {}, 'passed', { retryCount: 0, repeatCount: 0 });
      yield testCase('expected', suite, { fails: true }, 'passed', { retryCount: 0, repeatCount: 0 });
      yield testCase('flaky', module, {}, 'passed', { retryCount: 2, repeatCount: 0 });
    } };
    const reporter = new EvidenceReporter({ target: 'sdk-unit' });
    reporter.onInit({ config: { retry: 0 } });
    reporter.onTestRunEnd([module], [], 'passed');
    const report = JSON.parse(readFileSync(join(dir, 'sdk-unit.json'), 'utf8'));
    assert.equal(report.nonce, 'a'.repeat(64));
    const inventory = webInventory(report, 'vitest', 'sdk-unit');
    assert.deepEqual([...inventory.names], ['sdk-unit::contract methods list']);
    assert.deepEqual([...inventory.skipped], ['sdk-unit::contract methods expected', 'sdk-unit::flaky']);
    const other = new EvidenceReporter({ target: 'dashboard-unit' });
    other.onInit({ config: { retry: 3 } });
    other.onTestRunEnd([module], [{ message: 'unhandled' }], 'passed');
    const failed = JSON.parse(readFileSync(join(dir, 'dashboard-unit.json'), 'utf8'));
    assert.equal(failed.status, 'failed');
    assert.equal(failed.retry, 3);
  } finally {
    for (const [key, value] of [['CANAVERAL_EVIDENCE_DIR', saved.dir], ['CANAVERAL_EVIDENCE_NONCE', saved.nonce]]) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
    rmSync(dir, { recursive: true, force: true });
  }
});

// Evidence lives outside the checkout.
const repoRoot = fileURLToPath(new URL('../../', import.meta.url));

// Run the Vitest evidence reporter as one suite invocation in its own process, recording
// `reason` as the run's outcome and exiting non-zero unless it passed.
const reporterRun = `
  const { default: Reporter } = await import(process.env.REPORTER);
  const reason = process.argv.at(-1);
  const module = { type: 'module' };
  module.children = { allTests: function* () {
    yield { name: 'list', parent: module, options: { mode: 'run' }, result: () => ({ state: reason }), diagnostic: () => ({ retryCount: 0, repeatCount: 0 }) };
  } };
  const reporter = new Reporter({ target: 'sdk-unit' });
  reporter.onInit({ config: { retry: 0 } });
  reporter.onTestRunEnd([module], [], reason);
  process.exit(reason === 'passed' ? 0 : 1);
`;

test('a suite rerun under the same nonce cannot replace failed evidence or earn credit', () => {
  const temp = mkdtempSync(join(tmpdir(), 'canaveral-runner-'));
  try {
    const { dir, nonce } = createEvidence({ RUNNER_TEMP: temp });
    const env = { CANAVERAL_EVIDENCE_DIR: dir, CANAVERAL_EVIDENCE_NONCE: nonce };
    const run = reason => `"${process.execPath}" --input-type=module -e "$RUN" ${reason}`;
    // `a || a` inside a package script: the workflow command is unchanged.
    const result = spawnSync('sh', ['-c', `${run('failed')} || ${run('passed')}`], {
      env: { ...process.env, ...env, RUN: reporterRun, REPORTER: new URL('./vitest-evidence-reporter.mjs', import.meta.url).href },
      encoding: 'utf8',
    });
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /already ran with this job's evidence nonce/);
    const report = JSON.parse(readFileSync(join(dir, 'sdk-unit.json'), 'utf8'));
    assert.equal(report.status, 'failed');
    assert.equal(readdirSync(dir).filter(name => name.startsWith('sdk-unit.attempt-')).length, 2);
    assert.throws(() => readEvidence({ file: 'sdk-unit.json', format: 'vitest', env, checkout: repoRoot }), /invoked 2 times/);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test('evidence is credited only from the single invocation that started the suite', () => {
  const temp = mkdtempSync(join(tmpdir(), 'canaveral-runner-'));
  try {
    const fresh = () => {
      const { dir, nonce } = createEvidence({ RUNNER_TEMP: temp });
      return { dir, env: { CANAVERAL_EVIDENCE_DIR: dir, CANAVERAL_EVIDENCE_NONCE: nonce } };
    };
    const read = env => readEvidence({ file: 'sdk-unit.json', format: 'vitest', env, checkout: repoRoot });
    const passing = { status: 'passed', retry: 0, tests: [vitestTest('a')] };
    const begin = env => beginInvocation({ file: 'sdk-unit.json', format: 'vitest', env });

    // One invocation: credited.
    const once = fresh();
    recordResult(begin(once.env), passing);
    assert.equal(read(once.env).tests.length, 1);
    // A result is never replaced, and neither is the start record.
    const twice = fresh();
    const first = begin(twice.env);
    recordResult(first, { ...passing, status: 'failed' });
    assert.throws(() => recordResult(first, passing), /EEXIST/);
    assert.throws(() => begin(twice.env), /already ran with this job's evidence nonce/);
    assert.equal(JSON.parse(readFileSync(join(twice.dir, 'sdk-unit.start.json'), 'utf8')).invocation, first.invocation);
    assert.equal(JSON.parse(readFileSync(join(twice.dir, 'sdk-unit.json'), 'utf8')).status, 'failed');
    assert.throws(() => read(twice.env), /invoked 2 times/);

    // A result from a different invocation than the one that started the suite.
    const swapped = fresh();
    recordResult({ ...begin(swapped.env), invocation: 'c'.repeat(32) }, passing);
    assert.throws(() => read(swapped.env), /do not come from the invocation that started the suite/);
    // A result without a start record, or with a start record from another nonce.
    const unstarted = fresh();
    writeFileSync(join(unstarted.dir, 'sdk-unit.json'), JSON.stringify({ ...vitestReport([vitestTest('a')]), nonce: unstarted.env.CANAVERAL_EVIDENCE_NONCE }));
    assert.throws(() => read(unstarted.env), /do not come from the invocation that started the suite/);
    const foreign = fresh();
    const started = begin(foreign.env);
    recordResult(started, passing);
    const start = JSON.parse(readFileSync(join(foreign.dir, 'sdk-unit.start.json'), 'utf8'));
    rmSync(join(foreign.dir, 'sdk-unit.start.json'));
    writeFileSync(join(foreign.dir, 'sdk-unit.start.json'), JSON.stringify({ ...start, nonce: 'f'.repeat(64) }));
    assert.throws(() => read(foreign.env), /do not come from the invocation that started the suite/);
    // An attempt that never reached the start record still counts as an invocation.
    const attempted = fresh();
    recordResult(begin(attempted.env), passing);
    writeFileSync(join(attempted.dir, `sdk-unit.attempt-${'d'.repeat(32)}.json`), '{}');
    assert.throws(() => read(attempted.env), /invoked 2 times/);
    // Without the job's evidence directory nothing is recorded.
    assert.equal(beginInvocation({ file: 'sdk-unit.json', format: 'vitest', env: {} }), undefined);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test('the browser reporter records every attempt, the configured retries and the nonce', async () => {
  const { default: SafeReporter } = await import('../../dashboard/foundation/e2e/safe-reporter.ts');
  const dir = mkdtempSync(join(tmpdir(), 'canaveral-evidence-'));
  const saved = { dir: process.env.CANAVERAL_EVIDENCE_DIR, nonce: process.env.CANAVERAL_EVIDENCE_NONCE };
  const log = console.log;
  try {
    process.env.CANAVERAL_EVIDENCE_DIR = dir;
    process.env.CANAVERAL_EVIDENCE_NONCE = 'b'.repeat(64);
    console.log = () => {};
    const reporter = new SafeReporter();
    reporter.onBegin({ projects: [{ name: 'sdk', retries: 1 }] });
    const testCase = { id: 'one', expectedStatus: 'passed', parent: { project: () => ({ name: 'sdk' }) }, titlePath: () => ['', 'sdk', 'sdk.spec.ts', 'methods'] };
    reporter.onTestEnd(testCase, { status: 'failed', retry: 0, duration: 1 });
    reporter.onTestEnd(testCase, { status: 'passed', retry: 1, duration: 1 });
    await reporter.onEnd({ status: 'passed' });
    const report = JSON.parse(readFileSync(join(dir, 'browser.json'), 'utf8'));
    assert.equal(report.nonce, 'b'.repeat(64));
    assert.deepEqual(report.tests, [{ project: 'sdk', title: 'methods', expectedStatus: 'passed', attempts: [
      { status: 'failed', retry: 0 }, { status: 'passed', retry: 1 },
    ] }]);
    assert.throws(() => webInventory(report, 'playwright'), /retries are configured/);
    // The test passed only on its retry, so nothing is credited.
    assert.throws(() => webInventory({ ...report, projects: [{ name: 'sdk', retries: 0 }] }, 'playwright'), /Empty playwright inventory/);
    // A second invocation with the same nonce fails, keeps the first result and is never
    // credited, whatever it runs.
    const error = console.error;
    console.error = () => {};
    try {
      const again = new SafeReporter();
      again.onBegin({ projects: [{ name: 'sdk', retries: 0 }] });
      again.onTestEnd(testCase, { status: 'passed', retry: 0, duration: 1 });
      assert.deepEqual(await again.onEnd({ status: 'passed' }), { status: 'failed' });
    } finally {
      console.error = error;
    }
    assert.deepEqual(JSON.parse(readFileSync(join(dir, 'browser.json'), 'utf8')), report);
    const env = { CANAVERAL_EVIDENCE_DIR: dir, CANAVERAL_EVIDENCE_NONCE: 'b'.repeat(64) };
    assert.throws(() => readEvidence({ file: 'browser.json', format: 'playwright', env, checkout: repoRoot }), /invoked 2 times/);
  } finally {
    console.log = log;
    for (const [key, value] of [['CANAVERAL_EVIDENCE_DIR', saved.dir], ['CANAVERAL_EVIDENCE_NONCE', saved.nonce]]) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
    rmSync(dir, { recursive: true, force: true });
  }
});

test('mapped web tests carry no expected-failure markers or retries', () => {
  const root = fileURLToPath(new URL('../../', import.meta.url));
  const files = [];
  const walk = path => {
    if (statSync(path).isDirectory()) {
      for (const name of readdirSync(path)) if (name !== 'node_modules') walk(join(path, name));
    } else if (/\.(?:[cm]?[jt]sx?)$/.test(path)) {
      files.push(path);
    }
  };
  for (const source of webTestSources) {
    assert.ok(existsSync(join(root, source)), source);
    walk(join(root, source));
  }
  assert.ok(files.some(file => file.endsWith('outcome.test.ts')) && files.some(file => file.endsWith('foundation.spec.ts')));
  const markers = [
    // it.fails, test.fails, test.fail, test.fixme and their .each, .only, .skip, .describe forms.
    /\b(?:it|test|describe|bench)(?:\.\w+)*\.(?:fails|fail|fixme)\b/,
    // test.info().fail() or an annotation that marks the running test as expected to fail.
    /\binfo\(\)\.(?:fail|fixme)\b/,
    // A configured or per-test retry or repeat with a count above zero, also in a conditional.
    /\b(?:retry|retries|repeats)\s*:[^,}\n]*?(?<![\w.])[1-9]/,
    /--(?:retry|retries)\b/,
  ];
  const found = [];
  for (const file of files) {
    readFileSync(file, 'utf8').split('\n').forEach((line, index) => {
      if (markers.some(marker => marker.test(line))) found.push(`${file.slice(root.length)}:${index + 1}: ${line.trim()}`);
    });
  }
  assert.deepEqual(found, []);
  for (const marker of ['it.fails("x", () => {})', 'test.fail(true)', 'test.fixme("x", async () => {})', 'test.describe.fixme("x")',
    'it.fails.each([1])("x")', 'test.info().fail()', '  retries: 2,', '{ retry: 3 }', 'repeats: 1', 'retries: process.env.CI ? 2 : 0,']) {
    assert.ok(markers.some(pattern => pattern.test(marker)), marker);
  }
  for (const allowed of ['retry: 0,', 'retries: 0,', 'retries: project.retries', 'retry: number', 'expect.fail', 'assert.fail()', 'failed(conn, error)']) {
    assert.ok(!markers.some(pattern => pattern.test(allowed)), allowed);
  }
});

test('static proof commands must run in a mandatory job', () => {
  const data = fixture();
  data.map.coverage[0].checks = [{ job: 'core/foundation', commands: ['npm run check:generated'] }];
  assert.throws(() => checkRegistry(data), /Proof command npm run check:generated is absent/);
  data.core.jobs.foundation.steps.push({ run: 'npm run check:generated' });
  assert.doesNotThrow(() => checkRegistry(data));
  data.core.jobs.foundation.steps.at(-1).if = 'failure()';
  assert.throws(() => checkRegistry(data), /Proof command npm run check:generated is absent/);
});

test('undeclared skipped test fails', () => {
  const declared = { quarantine: [], extended: [] };
  assert.throws(() => checkSkippedTests(declared, new Set(['http::hidden_skip']), '2026-12-01'),
    /Undeclared skipped test http::hidden_skip/);
});

test('expired quarantine fails', () => {
  const declared = {
    quarantine: [{ test: 'http::quarantined', owner: 'core', expires: '2026-12-01', issue: '#1' }],
    extended: [],
  };
  assert.throws(() => checkSkippedTests(declared, new Set(['http::quarantined']), '2026-12-01'),
    /Invalid or expired quarantine for http::quarantined/);
});

test('test commands match their effective checkout-relative working directory', () => {
  const data = fixture();
  const runner = data.core.jobs.foundation;
  runner.defaults = { run: { 'working-directory': 'crates/package' } };
  data.inventories['core/foundation'].commands = [{ command: runner.steps[0].run, cwd: './crates/package' }];
  assert.doesNotThrow(() => checkRegistry(data));
  runner.steps[0]['working-directory'] = '.';
  assert.throws(() => checkRegistry(data), /A test command is absent or conditional/);
});

test('platform inventory must run in its job and rejects missing tests there', () => {
  const data = fixture();
  const suite = data.inventories['core/foundation'];
  const runner = data.core.jobs.foundation;
  suite.deferred = true;
  suite.tests = new Set(['http::other']);
  assert.throws(() => checkRegistry(data), /A test command is absent or conditional/);
  runner.steps.push({ run: 'node script/core/check-coverage.mjs --job core/foundation' });
  assert.doesNotThrow(() => checkRegistry(data));
  assert.throws(() => checkRegistry({ ...data, selectedJob: 'core/foundation' }), /Unknown or ignored test http::verified/);
  suite.tests.add('http::verified');
  assert.doesNotThrow(() => checkRegistry({ ...data, selectedJob: 'core/foundation' }));
});

// Each shape keeps the command text in the step while hiding its failure or skipping it.
const maskedSteps = command => [
  { run: `if false; then\n  ${command}\nfi` },
  { run: `${command} || true` },
  { run: `false && ${command}` },
  { run: `test -f missing && ${command}` },
  { run: `(${command}) || :` },
  { run: `echo start\n${command}` },
  { run: `${command} # proof` },
  { run: `x=$(false) ${command}` },
  { run: command, if: "github.event_name == 'push'" },
  { run: command, if: true },
  { run: command, 'continue-on-error': true },
  { run: command, shell: 'bash {0} || true' },
  { run: command, shell: 'pwsh' },
];

test('a registered test command counts only as a whole unconditional step', () => {
  for (const step of maskedSteps('cargo test --locked')) {
    const data = fixture();
    data.core.jobs.foundation.steps = [step];
    assert.throws(() => checkRegistry(data), /A test command is absent or conditional/, JSON.stringify(step));
  }
  const data = fixture();
  data.core.jobs.foundation.defaults = { run: { shell: 'bash {0} || true' } };
  assert.throws(() => checkRegistry(data), /A test command is absent or conditional/);
});

test('a proof command counts only as a whole unconditional step in the root directory', () => {
  const command = 'npm --prefix sdk/typescript run check:generated';
  const proof = () => {
    const data = fixture();
    data.map.coverage[0].checks.push({ job: 'core/foundation', commands: [command] });
    return data;
  };
  for (const step of maskedSteps(command)) {
    const data = proof();
    data.core.jobs.foundation.steps.push(step);
    assert.throws(() => checkRegistry(data), /Proof command .* is absent or conditional/, JSON.stringify(step));
  }
  const data = proof();
  data.core.jobs.foundation.steps.push({ run: `  ${command}\n` });
  assert.doesNotThrow(() => checkRegistry(data));
  data.core.jobs.foundation.steps.at(-1)['working-directory'] = 'sdk/typescript';
  assert.throws(() => checkRegistry(data), /Proof command .* is absent or conditional/);
});

test('simple commands may quote shell characters as data', () => {
  assert.ok(simpleCommand("swift test --filter 'SupervisorTests|ProtocolTests'"));
  assert.ok(simpleCommand('npm --prefix dashboard/foundation run test:browser'));
  for (const command of ["swift test --filter 'unterminated", 'npm test; true', 'npm test | tee log', 'npm test > log', 'echo "$(npm test)"', '! npm test', '']) {
    assert.equal(simpleCommand(command), false, command);
  }
});

test('web suites are inventoried by each job on its own runners', () => {
  assert.ok(webRuns.length > 0);
  for (const run of webRuns) assert.equal(run.platformJob, true, run.command);
  // A Linux inventory is never credited to another runner: centrally the
  // portable job is deferred, and on each runner its own results decide.
  const job = 'core/foundation-web-portable';
  const command = 'npm --prefix sdk/typescript test';
  const data = fixture();
  addCoreJob(data, 'foundation-web-portable', { steps: [{ run: command }, { run: `node script/core/check-coverage.mjs --job ${job}` }] });
  data.inventories[job] = { commands: [command], tests: new Set(), deferred: true };
  data.map.coverage.push({ capabilities: ['feature:sdk.portable'], checks: [{ job, tests: ['sdk-unit::skipped on windows'] }] });
  assert.doesNotThrow(() => checkRegistry(data));
  data.core.jobs['foundation-web-portable'].steps.pop();
  assert.throws(() => checkRegistry(data), new RegExp(`A test command is absent or conditional in hosted job ${job}`));
  data.core.jobs['foundation-web-portable'].steps.push({ run: `node script/core/check-coverage.mjs --job ${job}` });
  const windows = webInventory(vitestReport([
    vitestTest('skipped on windows', { state: 'skipped', mode: 'skip' }),
    vitestTest('portable'),
  ]), 'vitest', 'sdk-unit');
  data.inventories[job].tests = windows.names;
  assert.throws(() => checkRegistry({ ...data, selectedJob: job }), /Unknown or ignored test sdk-unit::skipped on windows/);
  assert.throws(() => checkSkippedTests({ quarantine: [], extended: [] }, windows.skipped, '2026-12-10'),
    /Undeclared skipped test sdk-unit::skipped on windows/);
});

test('no workflow runs on pull_request_target or workflow_run', () => {
  assert.deepEqual(triggerIssues(repositoryWorkflows()), []);
  assert.deepEqual(triggerIssues({
    'a.yaml': { on: { pull_request_target: { types: ['opened'] } } },
    'b.yaml': { on: ['push', 'workflow_run'] },
    'c.yaml': { on: 'pull_request_target' },
    'd.yaml': { on: { pull_request: null, push: null } },
  }), [
    'Workflow a.yaml must not run on pull_request_target',
    'Workflow b.yaml must not run on workflow_run',
    'Workflow c.yaml must not run on pull_request_target',
  ]);
});

test('supervisor registration derives the Rust surface and requires mapped proofs', async () => {
  const { derive } = await import('./supervisor.coverage.mjs');
  const sources = {};
  derive((kind, names) => {
    sources[kind] = names.map(name => `${kind}:${name}`);
  }, rustMembers);
  assert.ok(sources['supervisor-command'].includes('supervisor-command:Arm'));
  assert.ok(sources['supervisor-outcome'].includes('supervisor-outcome:DriverTimedOut'));
  assert.ok(sources['supervisor-record-error'].includes('supervisor-record-error:UnsupportedVersion'));
  assert.ok(sources.trait.includes('trait:SupervisorStore.load'));
  const data = fixture();
  data.sources = { ...data.sources, ...sources };
  assert.throws(() => checkRegistry(data), /Missing capability supervisor-command:Arm/);
});

// A job's matrix as GitHub expands it, with the registered runners of the web suites.
function webFixture(matrix) {
  const job = 'core/foundation-web-portable';
  const command = 'npm --prefix sdk/typescript test';
  const data = fixture();
  addCoreJob(data, 'foundation-web-portable', {
    'runs-on': '${{ matrix.os }}', strategy: { matrix },
    steps: [{ run: command }, { run: `node script/core/check-coverage.mjs --job ${job}` }],
  });
  data.inventories[job] = { commands: [command], tests: new Set(), deferred: true, runners: ['macos-15', 'windows-2025'] };
  return data;
}

test('web suites must run on every registered runner of the effective matrix', () => {
  assert.doesNotThrow(() => checkRegistry(webFixture({ os: ['macos-15', 'windows-2025'] })));
  const excluded = webFixture({ os: ['macos-15', 'windows-2025'], exclude: [{ os: 'windows-2025' }] });
  assert.throws(() => checkRegistry(excluded), /runs on macos-15, not the registered macos-15, windows-2025/);
  assert.throws(() => checkRegistry(webFixture({ os: ['macos-15'] })), /not the registered/);
  assert.doesNotThrow(() => checkRegistry(webFixture({ os: ['macos-15'], include: [{ os: 'windows-2025' }] })));
  assert.throws(() => checkRegistry(webFixture({ os: '${{ fromJSON(inputs.runners) }}' })), /unresolved runners/);
});

// A web job whose suite writes evidence, wired as core.yaml wires it.
function evidenceFixture(mutate = steps => steps) {
  const job = 'core/foundation-web-portable';
  const command = 'npm --prefix sdk/typescript test';
  const check = `node script/core/check-coverage.mjs --job ${job}`;
  const env = { CANAVERAL_EVIDENCE_DIR: '${{ steps.evidence.outputs.dir }}', CANAVERAL_EVIDENCE_NONCE: '${{ steps.evidence.outputs.nonce }}' };
  const data = webFixture({ os: ['macos-15', 'windows-2025'] });
  data.core.jobs['foundation-web-portable'].steps = mutate([
    { id: 'evidence', run: evidenceCommand },
    { run: command, env: { ...env } },
    { run: 'npm --prefix script/core ci' },
    { run: check, env: { ...env } },
  ]);
  data.inventories[job].evidence = [{ command, cwd: '.' }];
  data.inventories[job].tests = new Set(['sdk-unit::list']);
  return { ...data, selectedJob: job };
}

test('the per-job check runs after the test steps whose results it inventories', () => {
  const job = 'core/foundation-web-portable';
  const reversed = webFixture({ os: ['macos-15', 'windows-2025'] });
  reversed.core.jobs['foundation-web-portable'].steps.reverse();
  assert.throws(() => checkRegistry(reversed), /The check step of hosted job core\/foundation-web-portable must run after npm --prefix sdk\/typescript test/);
  // A second run of the command after the check would not be inventoried either.
  const later = webFixture({ os: ['macos-15', 'windows-2025'] });
  later.core.jobs['foundation-web-portable'].steps.push({ run: 'npm --prefix sdk/typescript test' });
  assert.throws(() => checkRegistry(later), new RegExp(`The check step of hosted job ${job} must run after`));
});

test('the job wires one evidence step to its test steps and its check', () => {
  assert.doesNotThrow(() => checkRegistry(evidenceFixture()));
  const cases = [
    ['no evidence step', steps => steps.slice(1), /needs one unconditional node script\/core\/web-evidence.mjs step/],
    ['a conditional evidence step', steps => [{ ...steps[0], if: 'always()' }, ...steps.slice(1)], /needs one unconditional/],
    ['an evidence step without an id', steps => [{ run: evidenceCommand }, ...steps.slice(1)], /needs one unconditional/],
    ['two evidence steps', steps => [steps[0], { id: 'again', run: evidenceCommand }, ...steps.slice(1)], /needs one unconditional/],
    ['the evidence step after the tests', steps => [steps[1], steps[0], ...steps.slice(2)], /does not run after the evidence step/],
    ['a test step without the nonce', steps => [steps[0], { ...steps[1], env: { CANAVERAL_EVIDENCE_DIR: steps[1].env.CANAVERAL_EVIDENCE_DIR } }, ...steps.slice(2)],
      /does not run after the evidence step with its directory and nonce/],
    ['a test step with a fixed directory', steps => [steps[0], { ...steps[1], env: { ...steps[1].env, CANAVERAL_EVIDENCE_DIR: 'dashboard/foundation' } }, ...steps.slice(2)],
      /does not run after the evidence step/],
    ['a check without the evidence', steps => [...steps.slice(0, 3), { run: steps[3].run }], /check step of core\/foundation-web-portable does not receive/],
    ['a check wired to another step', steps => [...steps.slice(0, 3), { ...steps[3], env: { ...steps[3].env, CANAVERAL_EVIDENCE_NONCE: '${{ steps.other.outputs.nonce }}' } }],
      /does not receive the job's evidence directory and nonce/],
  ];
  for (const [label, mutate, issue] of cases) {
    assert.throws(() => checkRegistry(evidenceFixture(mutate)), issue, label);
  }
});

test('matrix expansion follows exclude and include', () => {
  const runners = matrix => jobRunners({ 'runs-on': '${{ matrix.os }}', strategy: { matrix } });
  assert.deepEqual(jobRunners({ 'runs-on': 'ubuntu-24.04' }), ['ubuntu-24.04']);
  assert.deepEqual(runners({ os: ['a', 'b'], node: [1, 2], exclude: [{ os: 'b', node: 2 }] }), ['a', 'a', 'b']);
  assert.deepEqual(runners({ os: ['a', 'b'], exclude: [{ os: 'b' }] }), ['a']);
  // An include that matches an original combination extends it; one that matches none adds one.
  assert.deepEqual(runners({ os: ['a'], include: [{ os: 'a', extra: 1 }, { os: 'c' }] }), ['a', 'c']);
  assert.deepEqual(runners({ include: [{ os: 'a' }, { os: 'b' }] }), ['a', 'b']);
  assert.equal(jobRunners({ 'runs-on': '${{ matrix.missing }}', strategy: { matrix: { os: ['a'] } } }), undefined);
});

test('the hosted web jobs run on their registered runners', () => {
  const core = parse(readFileSync(new URL('../../.github/workflows/core.yaml', import.meta.url), 'utf8'));
  for (const { jobs, runners } of webRuns) {
    for (const job of jobs) {
      assert.deepEqual([...new Set(jobRunners(core.jobs[job.slice('core/'.length)]))].sort(), [...runners[job]].sort(), job);
    }
  }
});

test('a step inherits the shell and working directory of the job and the workflow', () => {
  const command = 'cargo test --locked';
  const masked = (workflow, job, step = {}) => {
    const data = fixture();
    data.core.defaults = workflow;
    data.core.jobs.foundation = { ...data.core.jobs.foundation, defaults: job, steps: [{ run: command, ...step }] };
    return data;
  };
  const noop = { run: { shell: 'bash -n {0}' } };
  assert.throws(() => checkRegistry(masked(noop)), /A test command is absent or conditional/);
  assert.throws(() => checkRegistry(masked(undefined, noop)), /A test command is absent or conditional/);
  assert.doesNotThrow(() => checkRegistry(masked(noop, { run: { shell: 'bash' } })));
  assert.doesNotThrow(() => checkRegistry(masked(noop, noop, { shell: 'bash' })));
  assert.throws(() => checkRegistry(masked(undefined, undefined, { shell: 'bash -n {0}' })), /absent or conditional/);
  // A workflow-level working directory moves the command away from the registered one.
  assert.throws(() => checkRegistry(masked({ run: { 'working-directory': 'sdk' } })), /absent or conditional/);
  assert.doesNotThrow(() => checkRegistry(masked({ run: { 'working-directory': 'sdk' } }, { run: { 'working-directory': '.' } })));
  const validate = fixture();
  validate.validate.defaults = noop;
  validate.validate.jobs.lint = { steps: [{ run: command }] };
  validate.inventories.lint = { commands: [command], tests: new Set(['lint::test']) };
  validate.validate.jobs['ci-required'].needs.push('lint');
  assert.throws(() => checkRegistry(validate), /absent or conditional in hosted job lint/);
});

test('only the per-job check credits a capability whose evidence is in a deferred suite', () => {
  const job = 'core/foundation-web-portable';
  const data = webFixture({ os: ['macos-15', 'windows-2025'] });
  data.sources.sdk = ['sdk-method:list'];
  data.map.coverage.push({ capabilities: ['sdk-method:list'], checks: [{ job, tests: ['sdk-unit::list'] }] });
  // Centrally the suite is not inventoried: a skipped or absent job run earns nothing.
  assert.deepEqual([...checkRegistry(data).pending], ['sdk-method:list']);
  data.inventories[job].tests = new Set(['sdk-unit::list']);
  assert.deepEqual([...checkRegistry({ ...data, selectedJob: job }).pending], []);
  data.inventories[job].tests = new Set(['sdk-unit::other']);
  assert.throws(() => checkRegistry({ ...data, selectedJob: job }), /Unknown or ignored test sdk-unit::list/);
});
