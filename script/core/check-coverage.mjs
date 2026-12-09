import { execFileSync, spawnSync } from 'node:child_process';
import { readFileSync, readdirSync } from 'node:fs';
import { resolve } from 'node:path';
import { run } from 'node:test';
import { fileURLToPath } from 'node:url';
import { parse } from 'yaml';

const root = fileURLToPath(new URL('../../', import.meta.url));
const read = path => readFileSync(resolve(root, path), 'utf8');
const readYaml = path => parse(read(path));

const caller = 'core';
const foundation = 'core/foundation';
const leaseModel = 'core/lease-protocol-model';
const leaseCommands = ['full', 'mutations', 'witnesses'].map(mode => `models/lease/check.sh ${mode}`);
const domain = 'crates/canaveral-domain/src';
const daemon = 'crates/canaverald/src';
const store = 'crates/canaveral-store/src';
const replication = `${store}/replication`;
const packages = await Promise.all(readdirSync(new URL('.', import.meta.url))
  .filter(name => name.endsWith('.coverage.mjs'))
  .sort()
  .map(name => import(new URL(name, import.meta.url))));
const rustRuns = [
  {
    job: foundation,
    command: 'cargo test -p canaveral-domain -p canaveral-store --all-features --locked',
    targets: ['canaveral_domain', 'canaveral_store', 'contract_lint', 'command_roundtrip'],
  },
  {
    job: foundation,
    command: 'cargo test -p canaverald -p canaveral-cli --locked',
    targets: ['canaverald', 'canaverald-bin', 'canaveral-bin', 'client_binary', 'http', 'durable'],
  },
  ...packages.flatMap(pkg => pkg.rustRuns ?? []),
];
const nodeRuns = [
  {
    job: 'validate',
    command: 'node --test script/core/check-coverage.test.mjs',
    files: ['script/core/check-coverage.test.mjs'],
    target: 'coverage-checker',
  },
  {
    job: 'validate',
    command: 'npm run test:tools',
    files: ['script/check_boundaries.test.mjs'],
    target: 'boundaries',
  },
  ...packages.flatMap(pkg => pkg.nodeRuns ?? []),
];
const swiftRuns = packages.flatMap(pkg => pkg.swiftRuns ?? []);

export function rustMembers(path, declaration, memberPattern) {
  // These declarations use rustfmt's top-level layout. Match only member
  // lines, leaving multiline fields, attributes and method bodies alone.
  const source = read(path);
  const type = new RegExp(`^${declaration}[^\\n]*\\{\\n([\\s\\S]*?)^}`, 'm').exec(source);
  const members = [...(type?.[1] ?? '').matchAll(memberPattern)].map(match => match[1]);
  if (!members.length) throw new Error(`Cannot derive ${declaration} from ${path}`);
  return members;
}

export function configLimits() {
  return [
    ...rustMembers(`${daemon}/config.rs`, 'pub struct Settings', /^    pub ((?:max_|watch_|snapshot_|node_certificate_|node_renew_|mesh_)\w+|enrolment_advertise|api_advertise|registry_imports|ordinary_renewal):/gm),
    ...rustMembers(`${store}/lib.rs`, 'pub struct CompactionOptions', /^    pub (\w+):/gm)
      .map(name => `compaction.${name}`),
  ];
}

export function replicationCapabilities() {
  const methods = /^    (?:pub )?(?:async )?fn (\w+)\b/gm;
  const variants = /^    ([A-Z][A-Za-z0-9_]*)[ \t]*[({,=]/gm;
  return {
    trait: [
      ...['Clock', 'SendFrames', 'ReceiveFrames', 'Transport'].flatMap(name =>
        rustMembers(`${replication}/transport.rs`, `pub trait ${name}\\b`, methods)
          .map(method => `${name}.${method}`)),
      ...rustMembers(`${replication}/mod.rs`, 'pub trait ConsensusGate', methods)
        .map(method => `ConsensusGate.${method}`),
      ...['MembershipPolicy', 'MembershipDomainEffect'].flatMap(name =>
        rustMembers(`${replication}/control.rs`, `pub trait ${name}`, methods)
          .map(method => `${name}.${method}`)),
    ],
    'leader-command-op': rustMembers(`${replication}/leader_command.rs`, 'impl SqliteStore', /^    pub async fn (\w+)\b/gm),
    'leader-command-error': rustMembers(`${replication}/leader_command.rs`, 'pub enum LeaderCommandError', variants),
    'renewal-op': rustMembers(`${replication}/renewal.rs`, 'impl SqliteStore', /^    pub async fn (\w+)\b/gm),
    'loss-history-op': ['loss_history', 'loss_retention'].flatMap(file =>
      rustMembers(`${replication}/${file}.rs`, 'impl SqliteStore', /^    pub async fn (\w+)\b/gm)),
    'renewal-error': rustMembers(`${replication}/renewal.rs`, 'pub enum RenewalError', variants),
    'membership-op': ['membership', 'archive'].flatMap(file =>
      rustMembers(`${replication}/${file}.rs`, 'impl SqliteStore', /^    pub async fn (\w+)\b/gm)),
    'membership-error': rustMembers(`${replication}/membership.rs`, 'pub enum MembershipError', variants),
    'gate-change': rustMembers(`${replication}/persistence.rs`, 'pub enum DurableChange', variants),
    'replication-limit': [...read(`${replication}/mod.rs`).matchAll(/^(?:pub )?const (MAX_\w+):/gm)]
      .map(match => match[1]),
  };
}

export function workloadCapabilities() {
  const variants = /^    ([A-Z][A-Za-z0-9_]*)[ \t]*[({,=]/gm;
  const sources = [
    [`${daemon}/workload_host.rs`, ['DriverState', 'DriverStep', 'OperationStatus']],
    [`${daemon}/reconcile.rs`, ['ReconcileStep']],
    [`${domain}/storage.rs`, ['VolumeCondition', 'VolumeEvent', 'VolumeEngineState', 'VolumeOperation', 'VolumeExposure', 'VolumeRefusal', 'VolumeRecoveryAction']],
    [`${domain}/permanent.rs`, ['PermanentProtection', 'PermanentHold', 'PermanentResolution', 'PermanentRunUpdate', 'PermanentObservationState', 'PermanentConditionType']],
  ];
  return {
    limit: [
      ...[...read(`${daemon}/reconcile.rs`).matchAll(/^pub const (MAX_\w+):/gm)].map(match => match[1]),
      ...[...read(`${domain}/permanent.rs`).matchAll(/^pub const (MAX_SERVICE_\w+|SERVICE_OBSERVATION_STALE_SECONDS):/gm)].map(match => match[1]),
    ],
    state: sources.flatMap(([file, declarations]) => declarations.flatMap(name =>
      rustMembers(file, `pub enum ${name}`, variants).map(member => `${name}.${member}`))),
    trait: rustMembers(`${daemon}/workload_host.rs`, 'pub trait WorkloadDriver\\b', /^    (?:async )?fn (\w+)\b/gm)
      .map(method => `WorkloadDriver.${method}`),
  };
}

const workloadEvidence = Object.fromEntries(Object.entries({
  'local-reconcile-atomic-hold-resolution': 'rejected_absence_cannot_clear_a_retiring_hold',
  'local-reconcile-observation-freshness': 'delayed_same_counter_sample_cannot_reverse_readiness',
  'local-reconcile-replacement-after-exit': 'absent_restart_survives_kills_before_and_after_each_effect',
  'local-reconcile-driver-evidence': 'driver_fixtures_refuse_unseen_permits_and_sealed_ids',
  'local-reconcile-error-isolation': 'bad_replica_does_not_hide_healthy_siblings',
  'local-reconcile-first-dispatch': 'kill_after_dispatch_marker_holds_the_original_create',
  'local-reconcile-held-exit': 'confirmed_service_absence_honours_the_exited_containers_policy',
  'local-reconcile-operator-clear-after-crash': 'durable_reconciliation_survives_sigkill_across_commit_dispatch_and_report',
  'local-reconcile-bounded-error-scan': 'all_error_scan_waits_for_ticks_and_recovers',
  'local-reconcile-committed-stop': 'committed_stop_without_drain_refuses_dispatch',
  'local-reconcile-terminal-retirement': 'stopped_permit_cannot_dispatch_after_drain_is_cleared',
  'local-reconcile-superseded-cleanup': 'superseded_permit_remains_in_cleanup_scan',
  'local-reconcile-positive-stop-proof': 'timeouts_indeterminate_and_forgotten_execution_never_prove_stop',
  'local-reconcile-protected-refusal': 'committed_protection_is_refused_before_any_host_call',
  'local-reconcile-fair-scan': 'healthy_replicas_do_not_delay_a_full_reconcile_scan',
  'local-reconcile-operator-issue': 'rejected_engine_counters_are_operator_readable',
  'local-reconcile-durable-hold': 'local_reconciliation_holds_each_uncertain_effect_until_cleared',
  'local-reconcile-crash-recovery': 'durable_reconciliation_survives_sigkill_across_commit_dispatch_and_report',
}).map(([feature, test]) => [`feature:${feature}`, { job: foundation, test: `http::reconcile_cases::${test}` }]));

function deriveCapabilities(contract, commandIds) {
  const sources = {};
  const add = (kind, names) => {
    if (!Array.isArray(names) || !names.length || names.some(name => typeof name !== 'string' || !name)) {
      throw new Error(`Empty or invalid ${kind} capability source`);
    }
    const ids = names.map(name => `${kind}:${name}`);
    if (new Set(ids).size !== ids.length) throw new Error(`Duplicate ${kind} capabilities`);
    sources[kind] = [...(sources[kind] ?? []), ...ids];
  };

  const operations = Object.values(contract.paths).flatMap(path =>
    Object.entries(path)
      .filter(([method]) => /^(get|put|post|patch|delete|options|head|trace)$/.test(method))
      .map(([, operation]) => operation.operationId),
  );
  add('api', operations);
  const schemas = contract.components.schemas;
  add('error', schemas.ErrorCode.enum);
  add('state', Object.entries(schemas)
    .filter(([name]) => name.endsWith('State') || name === 'OwnerSetup')
    .flatMap(([name, schema]) => schema.enum?.map(value => `${name}.${value}`) ?? []));
  const variant = /^    ([A-Z][A-Za-z0-9_]*)[ \t]*[({,=]/gm;
  const workload = workloadCapabilities();
  add('state', workload.state);
  add('limit', workload.limit);
  add('command', rustMembers(`${domain}/model.rs`, 'pub enum Mutation', variant));
  add('query', rustMembers(`${domain}/store.rs`, 'pub enum QueryKind', variant));
  add('watch-refusal', rustMembers(`${domain}/wire.rs`, 'pub enum WatchRefusal', variant));
  for (const kind of ['cli', 'daemon']) {
    const prefix = `${kind}:`;
    add(kind, [...commandIds].filter(id => id.startsWith(prefix)).map(id => id.slice(prefix.length)));
  }
  add('limit', rustMembers(`${daemon}/limits.rs`, 'pub struct Limits', /^    pub (\w+):/gm));
  add('config-limit', configLimits());
  const traits = [
    [`${domain}/store.rs`, 'Store'],
    [`${domain}/apply.rs`, 'Reader'],
    [`${domain}/apply.rs`, 'Transaction'],
  ];
  const replicationSurface = replicationCapabilities();
  add('trait', traits.flatMap(([path, name]) =>
    rustMembers(path, `pub trait ${name}\\b`, /^    (?:async )?fn (\w+)\b/gm)
      .map(method => `${name}.${method}`),
  ).concat(replicationSurface.trait, workload.trait));
  for (const [kind, names] of Object.entries(replicationSurface)) {
    if (kind !== 'trait') add(kind, names);
  }
  for (const pkg of packages) pkg.derive?.(add, rustMembers, read);
  const ids = Object.values(sources).flat();
  if (new Set(ids).size !== ids.length) throw new Error('Duplicate derived capabilities');
  return sources;
}

function workflowCommands(job) {
  return (job?.steps ?? [])
    .filter(step => !step.if && !step['continue-on-error'])
    .flatMap(step => (step.run ?? '').split('\n').map(line => ({
      command: line.trim(),
      cwd: step['working-directory'] ?? job.defaults?.run?.['working-directory'] ?? '.',
    })));
}

export function checkRegistry({ map, sources, inventories, validate, core, selectedJob, requiredEvidence = {} }) {
  const issues = [];
  const workflows = { ...validate.jobs };
  for (const [id, job] of Object.entries(core.jobs)) workflows[`${caller}/${id}`] = job;
  const needs = new Set([validate.jobs['ci-required']?.needs ?? []].flat());
  const mandatory = job => workflows[job] && !workflows[job].if && !workflows[job]['continue-on-error'];
  if (!Object.hasOwn(validate.on ?? {}, 'pull_request')
      || validate.on.pull_request != null
      || validate.jobs[caller]?.uses !== './.github/workflows/core.yaml'
      || !Object.hasOwn(core.on ?? {}, 'workflow_call')) {
    issues.push('The unfiltered pull_request workflow must call core.yaml');
  }
  for (const [job, suite] of Object.entries(inventories)) {
    const expected = suite.commands.map(command => typeof command === 'string' ? { command, cwd: '.' } : command);
    if (suite.deferred && (!selectedJob || job === selectedJob)) expected.push({ command: `node script/core/check-coverage.mjs --job ${job}`, cwd: '.' });
    if (!expected.every(({ command, cwd }) => workflowCommands(workflows[job])
      .some(step => step.command === command && resolve(root, step.cwd) === resolve(root, cwd)))) {
      issues.push(`A test command is absent or conditional in hosted job ${job}`);
    }
  }
  const checkJob = job => {
    const parent = job.startsWith(`${caller}/`) ? caller : job;
    if (!Object.hasOwn(workflows, job)) issues.push(`Unknown hosted job ${job}`);
    else if (!needs.has(parent) || !mandatory(job) || !mandatory(parent)) {
      issues.push(`Hosted job ${job} is missing from the mandatory ci-required set`);
    }
  };

  for (const id of Object.keys(core.jobs)) checkJob(`${caller}/${id}`);

  if (selectedJob && !inventories[selectedJob]?.tests.size) issues.push(`No test inventory for ${selectedJob}`);
  const known = new Set(Object.values(sources).flat());
  const seen = new Set();
  const mappedLeaseTests = new Set();
  for (const group of map.coverage) {
    if (!group.capabilities?.length || !group.checks?.length) {
      issues.push('Coverage groups require at least one capability and check');
      continue;
    }
    for (const capability of group.capabilities) {
      if (seen.has(capability)) issues.push(`Duplicate capability ${capability}`);
      seen.add(capability);
      if (!selectedJob && !known.has(capability) && !capability.startsWith('feature:')) {
        issues.push(`Unknown derived capability ${capability}`);
      }
    }
    for (const { job, tests } of group.checks) {
      checkJob(job);
      if (!tests?.length) issues.push(`Hosted job ${job} has no tests for ${group.capabilities[0]}`);
      for (const test of tests ?? []) {
        const suite = inventories[job];
        const deferred = suite?.deferred && job !== selectedJob;
        if (!suite || (!deferred && !suite.tests.has(test))) {
          issues.push(`Unknown or ignored test ${test} in hosted job ${job}`);
        }
        if (job === leaseModel) mappedLeaseTests.add(test);
      }
    }
  }
  for (const entry of map.unhosted ?? []) {
    if (!entry.capability || !entry.reason || seen.has(entry.capability)) {
      issues.push(`Invalid or also-covered unhosted capability ${entry.capability}`);
    }
  }
  const uncovered = new Set();
  for (const { capability, package: owner, reason } of selectedJob ? [] : map.uncovered ?? []) {
    if (!capability?.startsWith('api:') || !known.has(capability)) {
      issues.push(`Unknown or non-API uncovered capability ${capability}`);
    }
    if (typeof owner !== 'string' || !owner.trim() || typeof reason !== 'string' || !reason.trim()) {
      issues.push(`Uncovered capability ${capability} needs a package and reason`);
    }
    if (seen.has(capability) || uncovered.has(capability)) {
      issues.push(`Duplicate capability ${capability}`);
    }
    uncovered.add(capability);
  }
  for (const capability of known) {
    if (!seen.has(capability) && !uncovered.has(capability)) issues.push(`Missing capability ${capability}`);
  }
  for (const test of inventories[leaseModel]?.tests ?? []) {
    if (!mappedLeaseTests.has(test)) issues.push(`Missing coverage mapping for ${test}`);
  }
  for (const [capability, { job, test }] of Object.entries(requiredEvidence)) {
    if (selectedJob && selectedJob !== job) continue;
    if (!map.coverage.some(group => group.capabilities?.includes(capability)
      && group.checks?.some(check => check.job === job && check.tests?.includes(test)))) {
      issues.push(`${capability} requires ${test} in ${job}`);
    }
  }
  if (issues.length) throw new Error([...new Set(issues)].join('\n'));
}

export function parseLeaseInventory(output) {
  const names = output.trim().split('\n');
  const modes = new Set();
  for (const name of names) {
    const match = /^lease-model::(full|mutations|witnesses)\/\w+\/[\w-]+\/\w+(?:\/\w+)?$/.exec(name);
    if (!match) throw new Error(`Invalid lease inventory entry ${name}`);
    modes.add(match[1]);
  }
  if (new Set(names).size !== names.length || modes.size !== leaseCommands.length) {
    throw new Error('Duplicate or incomplete lease inventory');
  }
  return new Set(names);
}

function invoke(executable, args, env = {}, cwd = '.') {
  return execFileSync(executable, args, {
    cwd: resolve(root, cwd),
    encoding: 'utf8',
    env: { ...process.env, ...env },
    maxBuffer: 32 * 1024 * 1024,
    stdio: ['ignore', 'pipe', 'inherit'],
    timeout: 12 * 60 * 1000,
  });
}

function rustTests(binary, args, invokeTest) {
  return invokeTest(binary, ['--list', '--format', 'terse', ...args])
    .split(/\r?\n/)
    .filter(line => line.endsWith(': test'))
    .map(line => line.slice(0, -': test'.length));
}

export function assertFixtureRequiresSetup(executable, variable, execute = spawnSync) {
  const env = { ...process.env };
  delete env[variable];
  const result = execute(executable, [], { env, encoding: 'utf8', timeout: 5000 });
  if (result.status !== 2 || !result.stderr?.includes(`requires ${variable}`)) {
    throw new Error(`Fixture ${executable} must refuse to run without ${variable}`);
  }
}

export function selectRustTests(all, ignored, explicitIgnored) {
  const skipped = new Set(ignored);
  if (explicitIgnored) {
    for (const name of explicitIgnored) {
      if (!all.includes(name) || !skipped.has(name)) throw new Error(`Missing explicit ignored test ${name}`);
    }
    return { names: explicitIgnored, skipped: [] };
  }
  return { names: all.filter(name => !skipped.has(name)), skipped: ignored };
}

export function rustInventory({ targets, command, inventoryCommand = command, suffix = '', env, cwd, customTargets = [], requiredSetup = {}, explicitIgnored },
  commandIds, { invokeTest = invoke, execute = spawnSync } = {}) {
  const output = invokeTest('cargo', [
    ...inventoryCommand.split(' ').slice(1), '--no-run', '--message-format=json',
  ], env, cwd);
  const names = new Set();
  const skipped = new Set();
  const found = new Set();
  for (const line of output.trim().split('\n')) {
    const artifact = JSON.parse(line);
    if (artifact.reason !== 'compiler-artifact' || !artifact.executable || !artifact.profile.test) continue;
    const target = artifact.target.kind.includes('bin') ? `${artifact.target.name}-bin` : artifact.target.name;
    if (!targets.includes(target)) continue;
    found.add(target);
    for (const variable of requiredSetup[target] ?? []) assertFixtureRequiresSetup(artifact.executable, variable, execute);
    const listed = selectRustTests(rustTests(artifact.executable, [], invokeTest),
      customTargets.includes(target) ? [] : rustTests(artifact.executable, ['--ignored'], invokeTest), explicitIgnored);
    for (const name of listed.names) names.add(`${target}${suffix}::${name}`);
    for (const name of listed.skipped) skipped.add(`${target}${suffix}::${name}`);
    if (target === 'canaverald-bin' || target === 'canaveral-bin') {
      const module = target === 'canaverald-bin' ? 'local_cli' : 'cli';
      const inventory = invokeTest(artifact.executable, ['--exact', `${module}::tests::subcommand_inventory`, '--nocapture']);
      const line = inventory.split('\n').find(line => line.startsWith('CORE_CLI_SUBCOMMANDS='));
      if (!line) throw new Error(`${target} did not report its CLI command tree`);
      const prefix = target === 'canaverald-bin' ? 'daemon' : 'cli';
      for (const name of JSON.parse(line.slice('CORE_CLI_SUBCOMMANDS='.length))) commandIds.add(`${prefix}:${name}`);
    }
  }
  for (const target of targets) {
    if (!found.has(target)) throw new Error(`Cargo did not produce the ${target} test executable`);
  }
  return { names, skipped };
}

async function nodeInventory({ files, target, cwd = '.' }) {
  const names = new Set();
  const skipped = new Set();
  const original = process.cwd();
  try {
    process.chdir(resolve(root, cwd));
    const stream = run({ files: files.map(file => resolve(root, file)), timeout: 30_000 });
    for await (const { type, data } of stream) {
      if (type !== 'test:pass' && type !== 'test:fail') continue;
      const name = `${target}::${data.name}`;
      if (data.skip || data.todo) skipped.add(name);
      else if (type === 'test:pass') names.add(name);
      else throw new Error(`JavaScript inventory failed in ${data.name}`, { cause: data.details?.error });
    }
  } finally {
    process.chdir(original);
  }
  return { names, skipped };
}

export function swiftTestNames(output, target, filter) {
  const selected = new RegExp(filter);
  return output.split('\n').flatMap(line => {
    const match = /^(\w+)\.(\w+)\/(\w+)$/.exec(line.trim());
    if (match?.[1] !== target || !selected.test(line.trim())) return [];
    return [`${target}::${match[2]}.${match[3]}`];
  });
}

function swiftInventory({ command, target, cwd, env }) {
  const args = command.split(' ');
  const packagePath = args[args.indexOf('--package-path') + 1];
  const filter = args[args.indexOf('--filter') + 1].replace(/^'|'$/g, '');
  const output = invoke('swift', ['test', '--package-path', packagePath, '--disable-sandbox', 'list', '--skip-build'], env, cwd);
  return { names: swiftTestNames(output, target, filter), skipped: [] };
}

export function checkSkippedTests({ quarantine, extended }, skipped, today) {
  const declared = new Set();
  const record = (test) => {
    if (declared.has(test) || !skipped.has(test)) throw new Error(`Duplicate or stale skipped test entry ${test}`);
    declared.add(test);
  };
  console.log(`Core quarantine (${quarantine.length} entries)`);
  for (const { test, owner, expires, issue } of quarantine) {
    console.log(`  ${test} | ${owner} | expires ${expires} | ${issue}`);
    if (!test || !owner || !issue || !/^\d{4}-\d{2}-\d{2}$/.test(expires) || expires <= today
        || !Number.isFinite(Date.parse(expires)) || new Date(expires).toISOString().slice(0, 10) !== expires) {
      throw new Error(`Invalid or expired quarantine for ${test}`);
    }
    record(test);
  }
  for (const { test, reason } of extended) {
    if (!reason) throw new Error(`No reason given for extended test ${test}`);
    record(test);
    console.log(`Extended test: ${test} | ${reason}`);
  }
  for (const test of skipped) {
    if (!declared.has(test)) throw new Error(`Undeclared skipped test ${test}`);
  }
}

async function main() {
  const jobMode = process.argv[2] === '--job';
  const selectedJob = jobMode ? process.argv[3] : undefined;
  if (jobMode && !selectedJob) throw new Error('--job requires a hosted job ID');
  const inventories = {};
  const skipped = new Set();
  const commandIds = new Set();
  if (!selectedJob || selectedJob === leaseModel) {
    inventories[leaseModel] = {
      commands: leaseCommands,
      tests: parseLeaseInventory(invoke('models/lease/check.sh', ['inventory'])),
    };
  }
  for (const [runs, inventoryFor] of [[rustRuns, rustInventory], [nodeRuns, nodeInventory], [swiftRuns, swiftInventory]]) {
    for (const spec of runs) {
      const { job, command, cwd = '.', platformJob = false } = spec;
      const suite = inventories[job] ??= { commands: [], tests: new Set(), deferred: platformJob };
      suite.commands.push({ command, cwd });
      if (selectedJob ? job !== selectedJob : platformJob) {
        suite.deferred = true;
        continue;
      }
      const result = await inventoryFor(spec, commandIds);
      for (const name of result.names) suite.tests.add(name);
      for (const name of result.skipped) skipped.add(name);
    }
  }
  const quarantine = readYaml('script/core/quarantine.yaml');
  const relevant = ({ job }) => selectedJob
    ? job === selectedJob || (!job && selectedJob === foundation)
    : !job;
  checkSkippedTests({
    quarantine: quarantine.quarantine.filter(relevant),
    extended: quarantine.extended.filter(relevant),
  }, skipped, new Date().toISOString().slice(0, 10));
  const sources = selectedJob ? {} : deriveCapabilities(readYaml('api/openapi.yaml'), commandIds);
  const map = readYaml((selectedJob ? process.argv[4] : process.argv[2]) ?? 'script/core/coverage.yaml');
  if (selectedJob) {
    map.coverage = map.coverage.flatMap(group => {
      const checks = group.checks.filter(check => check.job === selectedJob);
      return checks.length ? [{ ...group, checks }] : [];
    });
  }
  checkRegistry({
    map,
    sources,
    inventories,
    validate: readYaml('.github/workflows/validate.yaml'),
    core: readYaml('.github/workflows/core.yaml'),
    requiredEvidence: workloadEvidence,
    selectedJob,
  });
  const counts = Object.entries(sources).map(([name, ids]) => `${name}=${ids.length}`);
  if (selectedJob) {
    console.log(`Verified test inventory for ${selectedJob}`);
    return;
  }
  const total = map.coverage.reduce((count, group) => count + group.capabilities.length, 0);
  console.log(`Core coverage verified for ${total} capabilities. Derived inventory: ${counts.join(', ')}`);
  for (const { capability, package: owner, reason } of map.uncovered ?? []) {
    console.log(`Core capability not covered: ${capability} | ${owner} | ${reason}`);
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await main().catch(error => {
    console.error(error.message);
    process.exitCode = 1;
  });
}
