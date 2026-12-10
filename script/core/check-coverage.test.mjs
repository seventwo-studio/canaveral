import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { assertFixtureRequiresSetup, checkRegistry, checkSkippedTests, configLimits, parseLeaseInventory, replicationCapabilities, repositoryWorkflows, rustInventory, rustMembers, selectRustTests, swiftTestNames, triggerIssues, workloadCapabilities } from './check-coverage.mjs';
import { concurrencyGroup, condition, coreJobsInput, coreResultsOutput, gateEnv, gateName } from './ci-plan.mjs';
import { derive as deriveContainer, rustRuns as containerRuns } from './container.coverage.mjs';
import { rustRuns as linuxMeshRuns } from './linux-mesh.coverage.mjs';
import { rustRuns as vmRuns } from './vm.coverage.mjs';

test('workload driver methods, reconciliation states and limits are derived from Rust', () => {
  const { trait, state, limit } = workloadCapabilities();
  assert.deepEqual(trait, ['observe', 'probe_service', 'create', 'seal_create', 'start', 'stop', 'destroy'].map(method => `WorkloadDriver.${method}`));
  assert.ok(state.includes('OperationStatus.Indeterminate'));
  assert.ok(state.includes('ReconcileStep.Held'));
  assert.ok(state.includes('VolumeOperation.ResolveDetach'));
  assert.ok(state.includes('VolumeExposure.Path'));
  assert.ok(state.includes('VolumeEvent.DetachUnknown'));
  assert.ok(state.includes('VolumeEngineState.OwnershipMismatch'));
  assert.ok(state.includes('PermanentRunUpdate.MarkDispatched'));
  assert.ok(state.includes('PermanentConditionType.ScalingDown'));
  assert.ok(limit.includes('MAX_RECONCILE_STEPS_PER_WAKE'));
  assert.ok(limit.includes('MAX_SERVICE_REPLICAS'));
  assert.ok(limit.includes('MAX_SERVICE_CONTAINERS'));
  assert.ok(limit.includes('SERVICE_OBSERVATION_STALE_SECONDS'));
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

test('pinned hosted evidence rejects omitted capabilities and unrelated tests', () => {
  const setup = fixture();
  const job = 'core/foundation';
  setup.requiredEvidence = { 'feature:stop-proof': { job, test: 'http::positive_stop' } };
  setup.inventories[job].tests.add('http::positive_stop');
  assert.throws(() => checkRegistry(setup), /feature:stop-proof requires http::positive_stop/);
  setup.map.coverage[0].capabilities.push('feature:stop-proof');
  assert.throws(() => checkRegistry(setup), /feature:stop-proof requires http::positive_stop/);
  setup.map.coverage[0].checks[0].tests.push('http::positive_stop');
  checkRegistry(setup);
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

test('snapshot, compaction and enrolment settings are derived from Rust', () => {
  const limits = configLimits();
  assert.ok(limits.includes('snapshot_total_bytes'));
  assert.ok(limits.includes('snapshot_frame_bytes'));
  assert.ok(limits.includes('compaction.entries'));
  assert.ok(limits.includes('compaction.bytes'));
  assert.ok(limits.includes('compaction.retained_entries'));
  assert.ok(limits.includes('enrolment_advertise'));
  assert.ok(limits.includes('api_advertise'));
});

test('replication traits, limits, membership and gate changes are derived from Rust', () => {
  const names = replicationCapabilities();
  assert.ok(names.trait.includes('ConsensusGate.authorize'));
  assert.ok(names.trait.includes('ConsensusGate.requires_leader_proof'));
  assert.ok(names.trait.includes('ConsensusGate.requires_single_voter'));
  assert.ok(names.trait.includes('ConsensusGate.allow_node_relay'));
  assert.ok(names.trait.includes('ConsensusGate.apply_leader_command'));
  assert.ok(names['renewal-op'].includes('sign_renewal'));
  assert.ok(names['renewal-op'].includes('lookup_renewal_confirmation'));
  assert.deepEqual(names['loss-history-op'], [
    'assigned_configuration',
    'historical_loss_pins',
    'oldest_historical_loss_pin',
    'loss_commit_evidence',
    'lookup_loss_outcome',
    'oldest_retained_loss_slot',
  ]);
  assert.ok(names.trait.includes('ConsensusGate.authorize_timed_loss'));
  assert.ok(names.trait.includes('ConsensusGate.validate_loss_target'));
  assert.ok(names.trait.includes('ConsensusGate.lookup_loss_outcome'));
  assert.ok(names['renewal-error'].includes('RenewalMembershipChanged'));
  assert.ok(names.trait.includes('ConsensusGate.renewal_clock'));
  assert.ok(names.trait.includes('ConsensusGate.renewal_execution_key'));
  assert.ok(names.trait.includes('ConsensusGate.retired_renewal_execution_key'));
  assert.ok(names['leader-command-op'].includes('propose_leader_command'));
  assert.ok(names['leader-command-op'].includes('propose_leader_command_with_guard'));
  assert.deepEqual(names['leader-command-error'], ['QueueFull', 'Unavailable']);
  assert.ok(names.trait.includes('MembershipPolicy.allow'));
  assert.ok(names.trait.includes('MembershipDomainEffect.remove_control_authority'));
  assert.ok(names.trait.includes('MembershipDomainEffect.eligible_learner'));
  assert.ok(names.trait.includes('Transport.apply_trust'));
  assert.ok(names.trait.includes('Transport.active_leaf_pin'));
  assert.ok(names['membership-op'].includes('archive_trust_checkpoint'));
  assert.ok(names['membership-error'].includes('CheckpointRequired'));
  assert.ok(names.trait.includes('ReceiveFrames.receive_frame'));
  assert.ok(names['membership-op'].includes('transition'));
  assert.ok(names['membership-op'].includes('committed_trust_evidence'));
  assert.ok(names['membership-op'].includes('apply_membership'));
  assert.ok(names['membership-op'].includes('withdraw_membership'));
  assert.ok(names['membership-op'].includes('leader_barrier'));
  assert.ok(names['membership-error'].includes('LearnerBehind'));
  assert.ok(names['membership-error'].includes('StaleLearner'));
  assert.ok(names['gate-change'].includes('Purge'));
  assert.ok(names['replication-limit'].includes('MAX_IN_FLIGHT'));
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
  'lease-model::full/PinInduction/none/pass',
  'lease-model::mutations/PinInduction/volatile-pin/Retention',
  'lease-model::witnesses/TargetPin/none/NoUnrelatedCarry/NoUnrelatedCarry',
];

function leaseFixture() {
  const data = fixture();
  const target = 'core/lease-protocol-model';
  const commands = ['full', 'mutations', 'witnesses'].map(mode => `models/lease/check.sh ${mode}`);
  data.inventories[target] = { commands, tests: parseLeaseInventory(leaseChecks.join('\n')) };
  data.core.jobs['lease-protocol-model'] = { if: condition(target), steps: commands.map(run => ({ run })) };
  data.scopes.jobs[target] = ['core'];
  data.map.coverage.push({
    capabilities: ['feature:lease-fixture'],
    checks: [{ job: target, tests: leaseChecks }],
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

test('removing a mapped lease mutation fails coverage', () => {
  const data = leaseFixture();
  data.inventories['core/lease-protocol-model'].tests.delete(leaseChecks[1]);
  assert.throws(() => checkRegistry(data), /Unknown or ignored test .*volatile-pin/);
});

test('a hosted lease check without a capability mapping fails coverage', () => {
  const data = leaseFixture();
  assert.doesNotThrow(() => checkRegistry(data));
  data.map.coverage.at(-1).checks[0].tests = leaseChecks.slice(0, 2);
  assert.throws(() => checkRegistry(data), /Missing coverage mapping .*NoUnrelatedCarry/);
});

test('an uncovered capability requires a reason and cannot also be covered', () => {
  const data = fixture();
  const covered = data.map.coverage.pop();
  data.map.uncovered = [{ capability: 'api:list', package: 'lease', reason: 'Requires a native host' }];
  assert.doesNotThrow(() => checkRegistry(data));
  data.map.uncovered[0].reason = ' ';
  assert.throws(() => checkRegistry(data), /needs a package and reason/);
  data.map.uncovered[0].reason = 'Requires a native host';
  data.map.coverage.push(covered);
  assert.throws(() => checkRegistry(data), /Duplicate capability api:list/);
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


test('platform test inventory honors the selected Swift target and filter', () => {
  const output = 'Canaveral.DriverTests/boots\nCanaveral.DriverTests/ignores\nOther.DriverTests/boots';
  assert.deepEqual(swiftTestNames(output, 'Canaveral', 'boots$'), ['Canaveral::DriverTests.boots']);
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

test('container registration derives its contract and requires a real native fixture', () => {
  const sources = {};
  deriveContainer((kind, names) => {
    sources[kind] = names.map(name => kind + ':' + name);
  }, rustMembers);
  assert.ok(sources['container-operation'].includes('container-operation:seal_operations_through'));
  assert.ok(sources['container-operation'].includes('container-operation:AttachedNetwork.open'));
  assert.ok(sources['container-operation'].includes('container-operation:Runtime.create_with_registry_images_and_network'));
  assert.ok(sources['container-lifecycle'].includes('container-lifecycle:Unknown'));
  assert.ok(sources['container-limit'].includes('container-limit:processes'));
  assert.ok(sources['registry-operation'].includes('registry-operation:RegistryClient.resolve'));
  assert.ok(sources['registry-operation'].includes('registry-operation:Runtime.create_with_registry_images'));
  assert.ok(sources['registry-operation'].includes('registry-operation:PulledImage.process'));
  assert.ok(sources['registry-error'].includes('registry-error:DigestMismatch'));
  assert.ok(sources['registry-error'].includes('registry-error:UnpackBudget'));
  assert.ok(sources['registry-limit'].includes('registry-limit:total_bytes'));
  const native = containerRuns.find(run => run.job === 'core/container-native');
  assert.deepEqual(native.requiredSetup, { containerd_native: ['CNV_CONTAINER_FIXTURE'] });
  const data = fixture();
  data.sources = { ...data.sources, ...sources };
  assert.throws(() => checkRegistry(data), /Missing capability container-lifecycle:Unknown/);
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

test('privileged inventory selects only its explicitly launched ignored cases', () => {
  const all = ['portable', 'preflight', 'wire', 'unrelated'];
  const ignored = ['preflight', 'wire', 'unrelated'];
  assert.deepEqual(selectRustTests(all, ignored, ['preflight', 'wire']), {
    names: ['preflight', 'wire'], skipped: [],
  });
  assert.throws(() => selectRustTests(all, ignored, ['missing']), /Missing explicit ignored test/);
  assert.throws(() => selectRustTests(all, ignored, ['portable']), /Missing explicit ignored test/);
});

test('Linux mesh inventory builds the feature and counts only the wire script cases', () => {
  const [spec] = linuxMeshRuns;
  const cases = spec.explicitIgnored.map(name => name + ': test').join('\n');
  const inventory = rustInventory(spec, new Set(), {
    invokeTest(file, args) {
      if (file === 'cargo') {
        assert.deepEqual(args, ['test', '-p', 'canaveral-mesh', '--lib', '--features',
          'linux-wire-tests', '--locked', '--no-run', '--message-format=json']);
        return JSON.stringify({
          reason: 'compiler-artifact', executable: 'fixture', profile: { test: true },
          target: { name: 'canaveral_mesh', kind: ['lib'] },
        });
      }
      assert.equal(file, 'fixture');
      return args.includes('--ignored') ? cases : cases + '\nportable: test';
    },
  });
  assert.deepEqual([...inventory.names], spec.explicitIgnored.map(name => 'canaveral_mesh::' + name));
  assert.equal(inventory.skipped.size, 0);
});

test('client and daemon status commands have separate coverage IDs', () => {
  const ids = new Set();
  const targets = ['canaveral-bin', 'canaverald-bin'];
  rustInventory({ targets, command: 'cargo test --locked' }, ids, {
    invokeTest(file, args) {
      if (file === 'cargo') {
        return ['canaveral', 'canaverald'].map(name => JSON.stringify({
          reason: 'compiler-artifact', executable: name, profile: { test: true },
          target: { name, kind: ['bin'] },
        })).join('\n');
      }
      if (args.includes('--list')) return '';
      const module = file === 'canaverald' ? 'local_cli' : 'cli';
      assert.equal(args[1], `${module}::tests::subcommand_inventory`);
      return 'CORE_CLI_SUBCOMMANDS=["status"]';
    },
  });
  assert.deepEqual([...ids], ['cli:status', 'daemon:status']);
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
