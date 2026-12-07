import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { run } from 'node:test';
import { fileURLToPath } from 'node:url';
import { parse } from 'yaml';
import { proofJobs, stepConditions, failureUpload } from './ci-gate.mjs';
import { activeEvent, concurrencyGroup, condition, config, coreJobsInput, coreResultsOutput, draftFeedback, fullValidation, gateEnv, gateName } from './ci-plan.mjs';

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
    command: 'node --test script/core/check-coverage.test.mjs script/core/workflow-startup.test.mjs',
    files: ['script/core/check-coverage.test.mjs', 'script/core/workflow-startup.test.mjs'],
    target: 'coverage-checker',
  },
  {
    job: 'validate',
    command: 'node --test script/core/ci-plan.test.mjs script/core/ci-gate.test.mjs script/core/ci-history.test.mjs script/core/ci-integration.test.mjs',
    files: ['script/core/ci-plan.test.mjs', 'script/core/ci-gate.test.mjs', 'script/core/ci-history.test.mjs', 'script/core/ci-integration.test.mjs'],
    target: 'ci-scoping',
  },
];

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

const workflowFile = uses => /^\.\/\.github\/workflows\/([\w.-]+\.ya?ml)$/.exec(uses ?? '')?.[1];
const expression = value => typeof value === 'string' ? value.trim().replace(/^\$\{\{\s*([\s\S]*?)\s*\}\}$/, '$1') : String(value);
const detectStepConditions = [draftFeedback, draftFeedback + " && github.event.action != 'ready_for_review'", fullValidation];
const gateStepConditions = ['always() && !cancelled() && ' + draftFeedback, 'cancelled()'];
const proofStep = 'echo \'completed=true\' >> "$GITHUB_OUTPUT"';

// Every step of a required job either runs or carries a sanctioned condition,
// and none may fail without failing its job.
function stepIssues(label, job, allowed = stepConditions) {
  const issues = [];
  for (const [index, step] of (job?.steps ?? []).entries()) {
    const name = `${label} step ${step.id ?? step.name ?? index + 1}`;
    if (Object.hasOwn(step, 'continue-on-error')) issues.push(`${name} is allowed to fail`);
    if (step.if === undefined) continue;
    const test = expression(step.if);
    if (test === failureUpload && /^actions\/upload-artifact@/.test(step.uses ?? '')) continue;
    if (!allowed.includes(test)) issues.push(`Unsanctioned step condition in ${name}`);
  }
  return issues;
}

export function calledWorkflows(validate) {
  const files = Object.values(validate?.jobs ?? {}).map(job => workflowFile(job.uses)).filter(file => file && file !== 'core.yaml');
  return Object.fromEntries([...new Set(files)].map(file => [file, readYaml('.github/workflows/' + file)]));
}

export function checkScopes(validate, core, scopes = config, called = calledWorkflows(validate)) {
  const issues = [];
  const top = validate.jobs;
  const gate = top['ci-required'];
  const needs = new Set([gate?.needs ?? []].flat());
  const jobs = { ...top, ...Object.fromEntries(Object.entries(core.jobs).map(([id, job]) => [`core/${id}`, job])) };
  const indirect = new Set(['core', 'remote-tls-acceptance']);
  const optionalJobs = scopes.optionalJobs ?? {};
  const scopedJobs = { ...optionalJobs, ...scopes.jobs };
  for (const [id, areas] of Object.entries(scopedJobs)) {
    if (!jobs[id] && Object.hasOwn(scopes.jobs, id)) issues.push(`Unknown area-scoped job ${id}`);
    if (!Array.isArray(areas) || !areas.length || areas.some(area => !Object.hasOwn(scopes.paths, area))) {
      issues.push(`Job ${id} must have a nonempty list of known areas`);
    }
  }
  for (const [id, job] of Object.entries(jobs)) {
    if (id === 'ci-required') continue;
    if (Object.hasOwn(job, 'continue-on-error')) issues.push(`Job ${id} is allowed to fail`);
    const nested = id.startsWith('core/');
    if (!nested && !needs.has(id)) issues.push(`Job ${id} is missing from ci-required accounting`);
    const scoped = Object.hasOwn(scopedJobs, id) || indirect.has(id);
    // A job without an area may skip only on an event that changes no input.
    const allowed = scoped || ['validate', 'workflow-lint'].includes(id) ? [condition(id)]
      : nested || id === 'detect' ? [undefined] : [undefined, activeEvent];
    if (!allowed.includes(job.if)) {
      issues.push(`Unsanctioned condition for job ${id}`);
    }
    if (scoped && !nested && (job.needs !== 'detect' || !top.detect)) {
      issues.push(`Job ${id} must depend on change detection`);
    }
    issues.push(...stepIssues(`Job ${id}`, job, id === 'detect' ? detectStepConditions : stepConditions));
  }
  for (const [id, job] of Object.entries(top)) {
    const file = workflowFile(job.uses);
    if (!job.uses || file === 'core.yaml') continue;
    const callee = called[file];
    const inner = Object.entries(callee?.jobs ?? {});
    for (const [innerId, innerJob] of inner) {
      const label = `${id}/${innerId}`;
      if (innerJob.if !== undefined) issues.push(`Unsanctioned condition for job ${label}`);
      if (Object.hasOwn(innerJob, 'continue-on-error')) issues.push(`Job ${label} is allowed to fail`);
      if (innerJob.uses) issues.push(`Job ${label} cannot call another workflow`);
      issues.push(...stepIssues(`Job ${label}`, innerJob));
    }
    const [innerId, innerJob] = inner[0] ?? [];
    const last = innerJob?.steps?.at(-1);
    if (!proofJobs.includes(id) || inner.length !== 1
        || callee.on?.workflow_call?.outputs?.completed?.value !== '${{ jobs.' + innerId + '.outputs.completed }}'
        || innerJob.outputs?.completed !== '${{ steps.proof.outputs.completed }}'
        || last?.id !== 'proof' || last.run?.trim() !== proofStep || last.if !== undefined) {
      issues.push(`Job ${id} must return the completion proof of its called workflow`);
    }
  }
  for (const id of proofJobs) {
    if (top[id] && !top[id].uses) issues.push(`Proof job ${id} must call a reusable workflow`);
  }
  if (validate.concurrency?.group !== concurrencyGroup
      || validate.concurrency?.['cancel-in-progress'] !== "${{ github.event_name == 'pull_request' }}") {
    issues.push('Validation must cancel only superseded runs with the same input');
  }
  if (top.core?.with?.jobs !== coreJobsInput
      || core.on?.workflow_call?.outputs?.results?.value !== coreResultsOutput) {
    issues.push('The core reusable workflow must receive the plan and return all job results');
  }
  if (gate?.if !== '${{ always() }}' || gate.name !== gateName || Object.hasOwn(gate, 'continue-on-error')
      || gate.permissions?.['pull-requests'] !== 'read'
      || !gate.steps?.some(step => step.run === 'node script/core/ci-gate.mjs'
        && Object.entries(gateEnv).every(([key, value]) => step.env?.[key] === value)
        && !step.if && !Object.hasOwn(step, 'continue-on-error'))
      || !gate.steps?.some(step => step.if === 'cancelled()' && step.run === 'exit 1')
      || stepIssues('Job ci-required', gate, gateStepConditions).length) {
    issues.push('ci-required must run the shared gate and reject cancellation');
  }
  return issues;
}

export function checkRegistry({ map, sources, inventories, validate, core, scopes = config }) {
  const issues = checkScopes(validate, core, scopes);
  const workflows = { ...validate.jobs };
  for (const [id, job] of Object.entries(core.jobs)) workflows[`${caller}/${id}`] = job;
  const needs = new Set([validate.jobs['ci-required']?.needs ?? []].flat());
  const mandatory = id => workflows[id] && !workflows[id]['continue-on-error']
    && (workflows[id].if === undefined || workflows[id].if === condition(id));
  const pullRequest = validate.on?.pull_request;
  const events = ['opened', 'synchronize', 'reopened', 'labeled', 'ready_for_review', 'converted_to_draft', 'edited'];
  if (!Array.isArray(pullRequest?.types) || !events.every(type => pullRequest.types.includes(type))
      || Object.keys(pullRequest).some(key => key !== 'types')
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
    for (const { job, tests } of group.checks) {
      checkJob(job);
      if (!tests?.length) issues.push(`Hosted job ${job} has no tests for ${group.capabilities[0]}`);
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
