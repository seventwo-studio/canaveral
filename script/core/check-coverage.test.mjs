import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { assertFixtureRequiresSetup, checkRegistry, checkSkippedTests, repositoryWorkflows, rustInventory, rustMembers, swiftTestNames, triggerIssues } from './check-coverage.mjs';
import { concurrencyGroup, condition, coreJobsInput, coreResultsOutput, gateEnv, gateName } from './ci-plan.mjs';
import { rustRuns as vmRuns } from './vm.coverage.mjs';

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

test('native inventory rejects fixtures that silently skip missing setup', () => {
  const setup = 'CNV_FC_STORE';
  const message = `fixture requires ${setup}`;
  assert.throws(() => assertFixtureRequiresSetup('fixture', setup, () => ({ status: 0, stderr: '' })),
    /must refuse to run/);
  assert.throws(() => assertFixtureRequiresSetup('fixture', setup, () => ({ status: 1, stderr: message })),
    /must refuse to run/);
  assert.throws(() => assertFixtureRequiresSetup('fixture', setup, () => ({ status: 2, stdout: message, stderr: '' })),
    /must refuse to run/);
});

test('Firecracker inventory runs both setup refusals with the other variable set', () => {
  const spec = vmRuns.find(run => run.job === 'core/vm-firecracker');
  const variables = ['CNV_FC_STORE', 'CNV_FC_FIXTURE_NS'];
  const previous = variables.map(variable => process.env[variable]);
  for (const variable of variables) process.env[variable] = 'set';
  const withheld = [];
  try {
    const result = rustInventory(spec, new Set(), {
      invokeTest(file, args) {
        if (file === 'cargo') return JSON.stringify({
          reason: 'compiler-artifact', executable: 'fixture', profile: { test: true },
          target: { name: 'firecracker_native', kind: ['test'] },
        });
        assert.equal(file, 'fixture');
        assert.deepEqual(args, ['--list', '--format', 'terse']);
        assert.deepEqual(withheld, variables);
        return 'boot: test';
      },
      execute(file, args, { env }) {
        assert.equal(file, 'fixture');
        assert.deepEqual(args, []);
        const missing = variables.filter(variable => !Object.hasOwn(env, variable));
        assert.equal(missing.length, 1);
        withheld.push(missing[0]);
        return { status: 2, stderr: `fixture requires ${missing[0]}` };
      },
    });
    assert.deepEqual([...result.names], ['firecracker_native::boot']);
  } finally {
    for (const [index, variable] of variables.entries()) {
      if (previous[index] === undefined) delete process.env[variable];
      else process.env[variable] = previous[index];
    }
  }
});

test('Firecracker setup records its commit and dirty state', {
  skip: process.platform === 'win32' && 'the setup runs on Linux',
}, () => {
  const root = mkdtempSync(join(tmpdir(), 'firecracker-setup-'));
  const script = fileURLToPath(new URL('./build-firecracker-fixture.sh', import.meta.url));
  const head = 'a'.repeat(40);
  try {
    writeFileSync(join(root, 'sudo'), '#!/bin/sh\nexit 1\n', { mode: 0o700 });
    writeFileSync(join(root, 'git'), `#!/bin/sh\ncase "$2" in\n  rev-parse) echo ${head};;\n  status) [ "$FIXTURE_DIRTY" = false ] || echo ' M changed';;\n  *) exit 2;;\nesac\n`, { mode: 0o700 });
    for (const dirty of ['false', 'true']) {
      const { stdout, status, stderr } = spawnSync('/bin/bash', [script], {
        env: { PATH: `${root}:/usr/bin:/bin`, FIXTURE_DIRTY: dirty }, encoding: 'utf8',
      });
      assert.equal(status, 1);
      assert.match(stderr, /Required hosted \/dev\/kvm is absent/);
      assert.equal(stdout.trim(), `Firecracker fixture source ${head} dirty=${dirty}`);
    }
  } finally {
    rmSync(root, { recursive: true });
  }
});

test('storage registration requires proofs for its operations and recovery states', async () => {
  const { derive } = await import('./storage.coverage.mjs');
  const sources = {};
  derive((kind, names) => {
    sources[kind] = names.map(name => `${kind}:${name}`);
  }, rustMembers);
  assert.ok(sources['volume-state'].includes('volume-state:AttachedUncertain'));
  assert.ok(sources['volume-operation'].includes('volume-operation:resolve_detach'));
  assert.ok(sources['volume-refusal'].includes('volume-refusal:Ownership'));
  assert.ok(sources['volume-exposure'].includes('volume-exposure:Path'));
  assert.ok(sources['volume-exposure'].includes('volume-exposure:Descriptor'));
  assert.ok(sources['volume-confinement'].includes('volume-confinement:OtherUser'));
  assert.deepEqual(sources['volume-floor'], ['volume-floor:unplaced', 'volume-floor:committed']);
  const data = fixture();
  data.sources = { ...data.sources, ...sources };
  assert.throws(() => checkRegistry(data), /Missing capability volume-state:Ready/);
});

test('image cache derives its public surface and inventories the platform job', async () => {
  const { derive, rustRuns } = await import('./image-cache.coverage.mjs');
  const capabilities = new Map();
  derive((kind, names) => capabilities.set(kind, names), rustMembers);
  assert.deepEqual(capabilities.get('image-operation'), [
    'create', 'open', 'retire', 'forget_project', 'inspect', 'fetch', 'pin', 'unpin', 'scrub', 'collect',
  ]);
  assert.ok(capabilities.get('image-state').includes('Quarantined'));
  assert.ok(capabilities.get('image-error').includes('JournalBehind'));
  assert.ok(capabilities.get('image-limit').includes('fetch_time'));
  assert.deepEqual(capabilities.get('trait'), ['Origin.open']);
  assert.deepEqual(rustRuns, [{
    job: 'core/storage-image',
    command: 'cargo test -p canaveral-image-cache --all-features --locked',
    targets: ['canaveral_image_cache'],
    platformJob: true,
  }]);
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
