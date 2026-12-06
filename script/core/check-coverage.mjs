import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { run } from 'node:test';
import { fileURLToPath } from 'node:url';
import { parse } from 'yaml';

const root = fileURLToPath(new URL('../../', import.meta.url));
const read = path => readFileSync(resolve(root, path), 'utf8');
const readYaml = path => parse(read(path));

const caller = 'core';
const foundation = 'core/foundation';
const domain = 'crates/canaveral-domain/src';
const daemon = 'crates/canaverald/src';
const rustRuns = [
  {
    job: foundation,
    command: 'cargo test -p canaveral-domain -p canaveral-store --all-features --locked',
    targets: ['canaveral_domain', 'canaveral_store', 'contract_lint', 'command_roundtrip'],
  },
  {
    job: foundation,
    command: 'cargo test -p canaverald --locked',
    targets: ['canaverald', 'canaverald-bin', 'http', 'durable'],
  },
  {
    job: foundation,
    command: 'cargo test -p canaverald --features embedded-dashboard --locked',
    targets: ['canaverald'],
    suffix: '-embedded',
    env: { CANAVERAL_DASHBOARD_DIST: resolve(root, 'crates/canaverald/tests/fixtures/dashboard') },
  },
];
const nodeRuns = [
  {
    job: 'validate',
    command: 'node --test script/core/check-coverage.test.mjs',
    files: ['script/core/check-coverage.test.mjs'],
    target: 'coverage-checker',
  },
];
const webJobs = ['core/foundation-web', 'core/foundation-web-portable'];
const webRuns = [
  { jobs: webJobs, command: 'npm --prefix sdk/typescript test', target: 'sdk-unit', format: 'vitest' },
  { jobs: webJobs, command: 'npm --prefix dashboard/foundation test', target: 'dashboard-unit', format: 'vitest' },
  { jobs: ['core/foundation-browser'], command: 'npm --prefix dashboard/foundation run test:browser', format: 'playwright' },
];

function httpOperations(contract) {
  return Object.values(contract.paths).flatMap(path => Object.entries(path)
    .filter(([method]) => /^(get|put|post|patch|delete|options|head|trace)$/.test(method))
    .map(([, operation]) => operation.operationId));
}

export function sdkCapabilities(contract) {
  return httpOperations(contract).map(name => `sdk-method:${name}`);
}

function rustMembers(path, declaration, memberPattern) {
  // These declarations use rustfmt's top-level layout. Match only member
  // lines, leaving multiline fields, attributes and method bodies alone.
  const source = read(path);
  const type = new RegExp(`^${declaration}[^\\n]*\\{\\n([\\s\\S]*?)^}`, 'm').exec(source);
  const members = [...(type?.[1] ?? '').matchAll(memberPattern)].map(match => match[1]);
  if (!members.length) throw new Error(`Cannot derive ${declaration} from ${path}`);
  return members;
}

function deriveCapabilities(contract, cli) {
  const sources = {};
  const add = (kind, names) => {
    if (!Array.isArray(names) || !names.length || names.some(name => typeof name !== 'string' || !name)) {
      throw new Error(`Empty or invalid ${kind} capability source`);
    }
    const ids = names.map(name => `${kind}:${name}`);
    if (new Set(ids).size !== ids.length) throw new Error(`Duplicate ${kind} capabilities`);
    sources[kind] = ids;
  };

  const operations = httpOperations(contract);
  add('api', operations);
  add('sdk-method', sdkCapabilities(contract).map(id => id.slice('sdk-method:'.length)));
  const schemas = contract.components.schemas;
  add('error', schemas.ErrorCode.enum);
  add('state', Object.entries(schemas)
    .filter(([name]) => name.endsWith('State') || name === 'OwnerSetup')
    .flatMap(([name, schema]) => schema.enum?.map(value => `${name}.${value}`) ?? []));
  const variant = /^    ([A-Z][A-Za-z0-9_]*)[ \t]*[({,=]/gm;
  add('command', rustMembers(`${domain}/model.rs`, 'pub enum Mutation', variant));
  add('query', rustMembers(`${domain}/store.rs`, 'pub enum QueryKind', variant));
  add('watch-refusal', rustMembers(`${domain}/wire.rs`, 'pub enum WatchRefusal', variant));
  add('cli', cli);
  add('limit', rustMembers(`${daemon}/limits.rs`, 'pub struct Limits', /^    pub (\w+):/gm));
  add('config-limit', rustMembers(`${daemon}/config.rs`, 'pub struct Settings', /^    pub ((?:max_|watch_)\w+):/gm));
  const traits = [
    [`${domain}/store.rs`, 'Store'],
    [`${domain}/apply.rs`, 'Reader'],
    [`${domain}/apply.rs`, 'Transaction'],
    // Register the public driver and adapter traits as their packages land.
  ];
  add('trait', traits.flatMap(([path, name]) =>
    rustMembers(path, `pub trait ${name}\\b`, /^    (?:async )?fn (\w+)\b/gm)
      .map(method => `${name}.${method}`),
  ));
  return sources;
}

function workflowCommands(job) {
  return (job?.steps ?? [])
    .filter(step => !step.if && !step['continue-on-error'] && !step['working-directory'])
    .flatMap(step => (step.run ?? '').split('\n').map(line => line.trim()));
}

export function checkRegistry({ map, sources, inventories, validate, core }) {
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
    if (!suite.commands.every(command => workflowCommands(workflows[job]).includes(command))) {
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

  const known = new Set(Object.values(sources).flat());
  const seen = new Set();
  for (const group of map.coverage) {
    if (!group.capabilities?.length || !group.checks?.length) {
      issues.push('Coverage groups require at least one capability and check');
      continue;
    }
    for (const capability of group.capabilities) {
      if (seen.has(capability)) issues.push(`Duplicate capability ${capability}`);
      seen.add(capability);
      if (!known.has(capability) && !capability.startsWith('feature:')) {
        issues.push(`Unknown derived capability ${capability}`);
      }
    }
    for (const { job, tests, commands } of group.checks) {
      checkJob(job);
      if (!tests?.length && !commands?.length) issues.push(`Hosted job ${job} has no tests for ${group.capabilities[0]}`);
      for (const command of commands ?? []) {
        if (!workflowCommands(workflows[job]).includes(command)) {
          issues.push(`Proof command ${command} is absent or conditional in hosted job ${job}`);
        }
      }
      for (const test of tests ?? []) {
        if (!inventories[job]?.tests.has(test)) {
          issues.push(`Unknown or ignored test ${test} in hosted job ${job}`);
        }
      }
    }
  }
  for (const capability of known) {
    if (!seen.has(capability)) issues.push(`Missing capability ${capability}`);
  }
  if (issues.length) throw new Error([...new Set(issues)].join('\n'));
}

function invoke(executable, args, env = {}) {
  return execFileSync(executable, args, {
    cwd: root,
    encoding: 'utf8',
    env: { ...process.env, ...env },
    maxBuffer: 32 * 1024 * 1024,
    stdio: ['ignore', 'pipe', 'inherit'],
    timeout: 12 * 60 * 1000,
  });
}

function rustTests(binary, args = []) {
  return invoke(binary, ['--list', '--format', 'terse', ...args])
    .split('\n')
    .filter(line => line.endsWith(': test'))
    .map(line => line.slice(0, -': test'.length));
}

function rustInventory({ targets, command, suffix = '', env }, cli) {
  const output = invoke('cargo', [
    ...command.split(' ').slice(1), '--no-run', '--message-format=json',
  ], env);
  const names = new Set();
  const skipped = new Set();
  const found = new Set();
  for (const line of output.trim().split('\n')) {
    const artifact = JSON.parse(line);
    if (artifact.reason !== 'compiler-artifact' || !artifact.executable || !artifact.profile.test) continue;
    const target = artifact.target.kind.includes('bin') ? `${artifact.target.name}-bin` : artifact.target.name;
    if (!targets.includes(target)) continue;
    found.add(target);
    const ignored = new Set(rustTests(artifact.executable, ['--ignored']));
    for (const name of rustTests(artifact.executable)) {
      const inventory = ignored.has(name) ? skipped : names;
      inventory.add(`${target}${suffix}::${name}`);
    }
    if (target === 'canaverald-bin') {
      const inventory = invoke(artifact.executable, ['--exact', 'cli::tests::subcommand_inventory', '--nocapture']);
      const line = inventory.split('\n').find(line => line.startsWith('CORE_CLI_SUBCOMMANDS='));
      if (!line) throw new Error('Canaverald did not report its CLI command tree');
      for (const name of JSON.parse(line.slice('CORE_CLI_SUBCOMMANDS='.length))) cli.add(name);
    }
  }
  for (const target of targets) {
    if (!found.has(target)) throw new Error(`Cargo did not produce the ${target} test executable`);
  }
  return { names, skipped };
}

async function nodeInventory({ files, target }) {
  const names = new Set();
  const skipped = new Set();
  const stream = run({ files: files.map(file => resolve(root, file)), timeout: 30_000 });
  for await (const { type, data } of stream) {
    if (type !== 'test:pass' && type !== 'test:fail') continue;
    const name = `${target}::${data.name}`;
    if (data.skip || data.todo) skipped.add(name);
    else if (type === 'test:pass') names.add(name);
    else throw new Error(`JavaScript inventory failed in ${data.name}`, { cause: data.details?.error });
  }
  return { names, skipped };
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

export function webInventory(report, format, target) {
  const names = new Set();
  const skipped = new Set();
  if (format === 'vitest') {
    if (!report.success) throw new Error(`Vitest failed for ${target}`);
    for (const file of report.testResults) {
      for (const entry of file.assertionResults) {
        (entry.status === 'passed' ? names : skipped).add(`${target}::${entry.fullName}`);
      }
    }
  } else {
    function visit(suite, parents) {
      for (const spec of suite.specs ?? []) {
        for (const test of spec.tests) {
          const title = [...parents, spec.title].join(' ');
          (test.expectedStatus === 'passed' ? names : skipped).add(`browser-${test.projectName}::${title}`);
        }
      }
      for (const nested of suite.suites ?? []) visit(nested, [...parents, nested.title]);
    }
    for (const suite of report.suites) visit(suite, []);
  }
  if (!names.size) throw new Error(`Empty ${format} inventory`);
  return { names, skipped };
}

async function main() {
  const inventories = {};
  const skipped = new Set();
  const cli = new Set();
  const add = ({ job, command }, results) => {
    const inventory = inventories[job] ??= { commands: [], tests: new Set() };
    inventory.commands.push(command);
    for (const name of results.names) inventory.tests.add(name);
    for (const name of results.skipped) skipped.add(name);
  };
  for (const run of rustRuns) add(run, rustInventory(run, cli));
  for (const run of nodeRuns) add(run, await nodeInventory(run));
  for (const { jobs, command, target, format } of webRuns) {
    const args = ['--silent', ...command.split(' ').slice(1), '--', '--reporter=json'];
    if (format === 'playwright') args.push('--list');
    let report;
    try {
      report = JSON.parse(invoke('npm', args));
    } catch {
      // Do not echo runner output that could include an assertion's sensitive input.
      throw new Error(`Could not collect the ${format} inventory for ${command}`);
    }
    const results = webInventory(report, format, target);
    for (const job of jobs) add({ job, command }, results);
  }
  checkSkippedTests(readYaml('script/core/quarantine.yaml'), skipped, new Date().toISOString().slice(0, 10));
  const sources = deriveCapabilities(readYaml('api/openapi.yaml'), [...cli]);
  const map = readYaml(process.argv[2] ?? 'script/core/coverage.yaml');
  checkRegistry({
    map,
    sources,
    inventories,
    validate: readYaml('.github/workflows/validate.yaml'),
    core: readYaml('.github/workflows/core.yaml'),
  });
  const counts = Object.entries(sources).map(([name, ids]) => `${name}=${ids.length}`);
  const total = map.coverage.reduce((count, group) => count + group.capabilities.length, 0);
  console.log(`Core coverage verified for ${total} capabilities (${counts.join(', ')})`);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await main().catch(error => {
    console.error(error.message);
    process.exitCode = 1;
  });
}
