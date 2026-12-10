import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { parse } from 'yaml';
import { checkRegistry, checkSkippedTests, configLimits, jobRunners, leaseInventories, parseLeaseInventory, rustMembers, selectRustTests, simpleCommand, swiftTestNames, webInventory } from './check-coverage.mjs';
import { browserResults, sdkCapabilities, webRuns } from './foundation-web.coverage.mjs';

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
      on: { pull_request: null },
      jobs: { core: { uses: './.github/workflows/core.yaml' }, 'ci-required': { needs: ['core'] } },
    },
    core: { on: { workflow_call: null }, jobs: { foundation: { steps: [{ run: command }] } } },
  };
}

test('complete registry passes', () => {
  assert.doesNotThrow(() => checkRegistry(fixture()));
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
    data.core.jobs[job.slice(5)] = { steps: suite.commands.map(run => ({ run })) };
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

test('web inventories qualify tests and separate skipped or expected failures', () => {
  const vitest = webInventory({ success: true, testResults: [{ assertionResults: [
    { fullName: 'contract methods list', status: 'passed' },
    { fullName: 'contract methods disabled', status: 'pending' },
  ] }] }, 'vitest', 'sdk-unit');
  assert.deepEqual([...vitest.names], ['sdk-unit::contract methods list']);
  assert.deepEqual([...vitest.skipped], ['sdk-unit::contract methods disabled']);
  assert.throws(() => webInventory({ success: false, testResults: [] }, 'vitest', 'sdk-unit'), /Vitest failed/);
  // Browser credit comes from the acceptance run's recorded results, never from a listing.
  const run = tests => ({ version: 1, status: 'passed', tests });
  const playwright = webInventory(run([
    { project: 'desktop-light', title: 'installation acceptance', status: 'passed', expectedStatus: 'passed' },
    { project: 'mobile-dark', title: 'installation acceptance', status: 'skipped', expectedStatus: 'skipped' },
    // Marked as an expected failure at runtime on this runner: it ran, but it did not pass.
    { project: 'mobile-light', title: 'installation acceptance', status: 'failed', expectedStatus: 'failed' },
  ]), 'playwright');
  assert.deepEqual([...playwright.names], ['browser-desktop-light::installation acceptance']);
  assert.deepEqual([...playwright.skipped], ['browser-mobile-dark::installation acceptance', 'browser-mobile-light::installation acceptance']);
  assert.throws(() => webInventory({ ...run([]), status: 'failed' }, 'playwright'), /did not record a passing result/);
  assert.throws(() => webInventory({ suites: [] }, 'playwright'), /did not record a passing result/);
  assert.equal(webRuns.find(entry => entry.format === 'playwright').results, browserResults);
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
  data.core.jobs['foundation-web-portable'] = { steps: [{ run: command }, { run: `node script/core/check-coverage.mjs --job ${job}` }] };
  data.inventories[job] = { commands: [command], tests: new Set(), deferred: true };
  data.map.coverage.push({ capabilities: ['feature:sdk.portable'], checks: [{ job, tests: ['sdk-unit::skipped on windows'] }] });
  assert.doesNotThrow(() => checkRegistry(data));
  data.core.jobs['foundation-web-portable'].steps.pop();
  assert.throws(() => checkRegistry(data), new RegExp(`A test command is absent or conditional in hosted job ${job}`));
  data.core.jobs['foundation-web-portable'].steps.push({ run: `node script/core/check-coverage.mjs --job ${job}` });
  const windows = webInventory({ success: true, testResults: [{ assertionResults: [
    { fullName: 'skipped on windows', status: 'skipped' },
    { fullName: 'portable', status: 'passed' },
  ] }] }, 'vitest', 'sdk-unit');
  data.inventories[job].tests = windows.names;
  assert.throws(() => checkRegistry({ ...data, selectedJob: job }), /Unknown or ignored test sdk-unit::skipped on windows/);
  assert.throws(() => checkSkippedTests({ quarantine: [], extended: [] }, windows.skipped, '2026-12-10'),
    /Undeclared skipped test sdk-unit::skipped on windows/);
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
  data.core.jobs['foundation-web-portable'] = {
    'runs-on': '${{ matrix.os }}', strategy: { matrix },
    steps: [{ run: command }, { run: `node script/core/check-coverage.mjs --job ${job}` }],
  };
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
    data.core.jobs.foundation = { defaults: job, steps: [{ run: command, ...step }] };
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
