import { execFileSync } from 'node:child_process';
import { readFileSync, readdirSync } from 'node:fs';
import { resolve } from 'node:path';
import { run } from 'node:test';
import { fileURLToPath } from 'node:url';
import { parse } from 'yaml';
import { proofJobs, stepConditions, failureUpload } from './ci-gate.mjs';
import { activeEvent, commandScopeIssues, concurrencyGroup, condition, config, coreJobsInput, coreResultsOutput, draftFeedback, gateEnv, gateName, planEvent } from './ci-plan.mjs';
import { evidenceInventory, evidenceWiringIssues, readEvidence } from './web-evidence.mjs';

// Coverage invariant: a (test, runner) pair earns credit only from evidence that the test
// ran and passed on that runner, in a workflow step that fails its job when the test fails.
// Each step's effective shell and working directory come from the step, else the job's
// and then the workflow's `defaults.run`. Platform suites are credited only by the per-job
// check on each runner of the job's effective matrix (after `include` and `exclude`),
// never by the central run, so a skipped or reduced job earns nothing. They are credited
// only from the results the required step itself recorded in that job run, bound by the
// job's nonce, and the check step must run after those steps (web-evidence.mjs).

const root = fileURLToPath(new URL('../../', import.meta.url));
const read = path => readFileSync(resolve(root, path), 'utf8');
const readYaml = path => parse(read(path));

const caller = 'core';
const foundation = 'core/foundation';
const leaseModes = ['proofs', 'projection', 'mutations', 'witnesses'];
const leaseJobs = leaseModes.map(mode => `core/lease-${mode}`);
const domain = 'crates/canaveral-domain/src';
const daemon = 'crates/canaverald/src';
const packages = await Promise.all(readdirSync(new URL('.', import.meta.url))
  .filter(name => name.endsWith('.coverage.mjs'))
  .sort()
  .map(name => import(new URL(name, import.meta.url))));
const store = 'crates/canaveral-store/src';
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
  ...packages.flatMap(pkg => pkg.rustRuns ?? []),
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
  ...packages.flatMap(pkg => pkg.nodeRuns ?? []),
];
const swiftRuns = packages.flatMap(pkg => pkg.swiftRuns ?? []);
// A web run names every job that executes its command. A platform web run
// is inventoried by each of those jobs on its own runners.
const webRuns = packages.flatMap(pkg => (pkg.webRuns ?? []).flatMap(({ jobs, runners, ...run }) =>
  jobs.map(job => ({ ...run, job, runners: runners?.[job] }))));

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
    ...rustMembers(`${daemon}/config.rs`, 'pub struct Settings', /^    pub ((?:max_|watch_|snapshot_|node_certificate_|node_renew_)\w+):/gm),
    ...rustMembers(`${store}/lib.rs`, 'pub struct CompactionOptions', /^    pub (\w+):/gm)
      .map(name => `compaction.${name}`),
  ];
}

function deriveCapabilities(contract, cli) {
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
  add('command', rustMembers(`${domain}/model.rs`, 'pub enum Mutation', variant));
  add('query', rustMembers(`${domain}/store.rs`, 'pub enum QueryKind', variant));
  add('watch-refusal', rustMembers(`${domain}/wire.rs`, 'pub enum WatchRefusal', variant));
  add('cli', cli);
  add('limit', rustMembers(`${daemon}/limits.rs`, 'pub struct Limits', /^    pub (\w+):/gm));
  add('config-limit', configLimits());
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
  for (const pkg of packages) pkg.derive?.(add, rustMembers, read, contract);
  const ids = Object.values(sources).flat();
  if (new Set(ids).size !== ids.length) throw new Error('Duplicate derived capabilities');
  return sources;
}

// Shells that run a step's script with errexit, so a single command's failure fails the step.
const failingShells = new Set([undefined, 'bash', 'sh']);

// A command is evidence only as a plain command line: no lists, pipes,
// conditionals, substitutions, subshells, redirections or comments. Single
// quotes may hold such characters as data.
export function simpleCommand(command) {
  return typeof command === 'string' && command.length > 0
    && !/[\r\n;&|<>`$(){}\\#!*?[\]~"']/.test(command.replace(/'[^'\r\n]*'/g, ''));
}

// Commands that run unconditionally: each must be a whole step of its own,
// so no guard, `||`, `&&` or conditional around it can hide its failure.
// `job` carries its workflow's defaults, merged by `inheritDefaults`.
function workflowCommands(job) {
  const defaults = job?.defaults?.run ?? {};
  const setting = (step, key) => Object.hasOwn(step, key) ? step[key] : defaults[key];
  return (job?.steps ?? [])
    .map((step, index) => ({ step, index }))
    .filter(({ step }) => typeof step.run === 'string' && !Object.hasOwn(step, 'if')
      && !step['continue-on-error'] && failingShells.has(setting(step, 'shell')))
    .map(({ step, index }) => ({ command: step.run.trim(), cwd: setting(step, 'working-directory') ?? '.', index }))
    .filter(({ command }) => simpleCommand(command));
}

// A job's `defaults.run` overrides its workflow's key by key; a step's own keys override both.
export function inheritDefaults(job, workflow) {
  const run = { ...workflow?.defaults?.run, ...job?.defaults?.run };
  return { ...job, defaults: { ...job?.defaults, run } };
}

// The runner labels a job runs on: `runs-on` as a literal label, or `${{ matrix.KEY }}` over
// the matrix after `exclude` and `include`, following GitHub's expansion rules.
export function jobRunners(job) {
  const runsOn = job?.['runs-on'];
  if (typeof runsOn !== 'string') return undefined;
  const key = /^\$\{\{\s*matrix\.([\w-]+)\s*\}\}$/.exec(runsOn)?.[1];
  if (!runsOn.includes('${{')) return [runsOn];
  const matrix = job.strategy?.matrix;
  if (!key || !matrix || typeof matrix !== 'object') return undefined;
  const { include = [], exclude = [], ...axes } = matrix;
  if (!Array.isArray(include) || !Array.isArray(exclude)
      || Object.values(axes).some(values => !Array.isArray(values) || !values.length)) return undefined;
  let combinations = Object.entries(axes).reduce((all, [axis, values]) =>
    all.flatMap(combination => values.map(value => ({ ...combination, [axis]: value }))), [{}]);
  if (!Object.keys(axes).length) combinations = [];
  const matches = (combination, entry, keys) => keys.every(axis => !Object.hasOwn(entry, axis)
    || JSON.stringify(entry[axis]) === JSON.stringify(combination[axis]));
  combinations = combinations.filter(combination =>
    !exclude.some(entry => matches(combination, entry, Object.keys(entry))));
  const original = Object.keys(axes);
  const added = [];
  for (const entry of include) {
    let extended = false;
    combinations = combinations.map(combination => {
      if (!matches(combination, entry, original)) return combination;
      extended = true;
      return { ...combination, ...entry };
    });
    if (!extended) added.push({ ...entry });
  }
  const labels = [...combinations, ...added].map(combination => combination[key]);
  return labels.length && labels.every(label => typeof label === 'string') ? labels : undefined;
}

// Indexes of the steps that run `command` as evidence in `cwd`.
const stepPositions = (job, command, cwd = '.') => workflowCommands(job)
  .filter(step => step.command === command && resolve(root, step.cwd) === resolve(root, cwd))
  .map(step => step.index);
const runsIn = (job, command, cwd = '.') => stepPositions(job, command, cwd).length > 0;

const workflowFile = uses => /^\.\/\.github\/workflows\/([\w.-]+\.ya?ml)$/.exec(uses ?? '')?.[1];
const expression = value => typeof value === 'string' ? value.trim().replace(/^\$\{\{\s*([\s\S]*?)\s*\}\}$/, '$1') : String(value);
// Change detection checks out and plans every active pull request event, keeps
// draft checkpoints, and only reports on other events.
const detectStepConditions = [planEvent, draftFeedback + " && github.event.action != 'ready_for_review'", "github.event_name != 'pull_request'"];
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

// Events that run a base-branch workflow with repository secrets and a write
// token on a pull request's content. None may start a workflow here: CI for
// pull requests runs on pull_request, where the plan reads only changed paths
// on same-repository drafts and nothing else is scoped.
const untrustedTriggers = ['pull_request_target', 'workflow_run'];

export function repositoryWorkflows() {
  const directory = resolve(root, '.github/workflows');
  return Object.fromEntries(readdirSync(directory).filter(name => /\.ya?ml$/.test(name))
    .map(name => [name, readYaml('.github/workflows/' + name)]));
}

export function triggerIssues(workflows) {
  const issues = [];
  for (const [file, workflow] of Object.entries(workflows)) {
    const events = typeof workflow?.on === 'string' ? [workflow.on]
      : Array.isArray(workflow?.on) ? workflow.on : Object.keys(workflow?.on ?? {});
    for (const event of events.filter(event => untrustedTriggers.includes(event))) {
      issues.push(`Workflow ${file} must not run on ${event}`);
    }
  }
  return issues;
}

export function calledWorkflows(validate) {
  const files = Object.values(validate?.jobs ?? {}).map(job => workflowFile(job.uses)).filter(file => file && file !== 'core.yaml');
  return Object.fromEntries([...new Set(files)].map(file => [file, readYaml('.github/workflows/' + file)]));
}

// Jobs that run on every active event and therefore need no row in the area
// map: change detection, the reusable core caller (each nested job has its own
// row), the coverage and workflow checks, and the operator-requested TLS check.
const fixedJobs = new Set(['detect', 'core', 'validate', 'workflow-lint', 'remote-tls-acceptance']);

export function repositoryFiles() {
  return {
    tracked: execFileSync('git', ['ls-files', '-z'], { cwd: root, encoding: 'utf8' }).split('\0').filter(Boolean),
    scripts: JSON.parse(read('package.json')).scripts ?? {},
    dockerfile: read('Dockerfile'),
    read,
  };
}

// The commands each job runs, with the jobs of the workflow it calls and the
// Dockerfile it builds. A step with a working directory starts with `cd` into
// it, so the scope check resolves the scripts and npm packages it runs from
// there.
export function jobCommands(validate, core, called, dockerfile = '') {
  const runs = job => (job.steps ?? []).flatMap(step => {
    if (typeof step.run !== 'string') return [];
    const directory = step['working-directory'] ?? job.defaults?.run?.['working-directory'];
    const text = directory ? `cd ${directory}\n` + step.run : step.run;
    return /\bdocker (?:buildx )?build \./.test(text) ? [text, dockerfile] : [text];
  });
  const commands = {};
  for (const [id, job] of Object.entries(validate.jobs)) {
    const file = workflowFile(job.uses);
    const inner = file && file !== 'core.yaml' ? Object.values(called[file]?.jobs ?? {}) : [];
    commands[id] = [...runs(job), ...inner.flatMap(runs)];
  }
  for (const [id, job] of Object.entries(core.jobs)) commands['core/' + id] = runs(job);
  return commands;
}

export function checkScopes(validate, core, scopes = config, called = calledWorkflows(validate), workflows = repositoryWorkflows(), files = repositoryFiles()) {
  const issues = triggerIssues(workflows);
  // Jobs that run on every event, or only on operator request, need no area.
  const always = ['detect', 'core', 'ci-required', 'validate', 'workflow-lint', 'remote-tls-acceptance',
    ...Object.entries(core.jobs).filter(([, job]) => job.if === undefined).map(([id]) => 'core/' + id)];
  issues.push(...commandScopeIssues(jobCommands(validate, core, called, files.dockerfile), { scopes, always, ...files }));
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
    // A job the area map does not know would run on every draft push, and the
    // full gate would not know to require it. Fail here so it is registered.
    if (!fixedJobs.has(id) && !Object.hasOwn(scopedJobs, id)) {
      issues.push(`Job ${id} has no inputs in script/core/ci-areas.json`);
    }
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

export function checkRegistry({ map, sources, inventories, validate, core, selectedJob, scopes = config }) {
  const issues = checkScopes(validate, core, scopes);
  const workflows = Object.fromEntries(Object.entries(validate.jobs).map(([id, job]) => [id, inheritDefaults(job, validate)]));
  for (const [id, job] of Object.entries(core.jobs)) workflows[`${caller}/${id}`] = inheritDefaults(job, core);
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
    const expected = suite.commands.map(command => typeof command === 'string' ? { command, cwd: '.' } : command);
    const check = `node script/core/check-coverage.mjs --job ${job}`;
    const inScope = suite.deferred && (!selectedJob || job === selectedJob);
    if (inScope) expected.push({ command: check, cwd: '.' });
    if (!expected.every(({ command, cwd }) => runsIn(workflows[job], command, cwd))) {
      issues.push(`A test command is absent or conditional in hosted job ${job}`);
    } else if (inScope) {
      // The per-job check inventories what the job's test steps ran, so it runs after them.
      const last = Math.max(...stepPositions(workflows[job], check));
      for (const { command, cwd } of expected.slice(0, -1)) {
        if (!(Math.max(...stepPositions(workflows[job], command, cwd)) < last)) {
          issues.push(`The check step of hosted job ${job} must run after ${command}`);
        }
      }
    }
    if (inScope && suite.evidence?.length) {
      issues.push(...evidenceWiringIssues({
        job: workflows[job], label: job, commands: suite.evidence, check,
        positions: (command, cwd) => stepPositions(workflows[job], command, cwd),
      }));
    }
    if (suite.runners) {
      const effective = jobRunners(workflows[job]);
      const registered = [...new Set(suite.runners)].sort();
      if (!effective || JSON.stringify([...new Set(effective)].sort()) !== JSON.stringify(registered)) {
        issues.push(`Hosted job ${job} runs on ${effective?.join(', ') ?? 'unresolved runners'}, not the registered ${registered.join(', ')}`);
      }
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
  // Capabilities whose only evidence is in deferred suites: their per-job checks credit them.
  const pending = new Set();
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
    const credited = group.checks.some(({ job, tests, commands }) => commands?.length
      || (tests?.length && !(inventories[job]?.deferred && job !== selectedJob)));
    if (!credited) for (const capability of group.capabilities) pending.add(capability);
    for (const { job, tests, commands } of group.checks) {
      checkJob(job);
      if (!tests?.length && !commands?.length) issues.push(`Hosted job ${job} has no tests for ${group.capabilities[0]}`);
      for (const command of commands ?? []) {
        if (!runsIn(workflows[job], command)) {
          issues.push(`Proof command ${command} is absent or conditional in hosted job ${job}`);
        }
      }
      for (const test of tests ?? []) {
        const suite = inventories[job];
        const deferred = suite?.deferred && job !== selectedJob;
        if (!suite || (!deferred && !suite.tests.has(test))) {
          issues.push(`Unknown or ignored test ${test} in hosted job ${job}`);
        }
        if (leaseJobs.includes(job)) mappedLeaseTests.add(test);
      }
    }
  }
  for (const entry of map.unhosted ?? []) {
    if (!entry.capability || !entry.reason || seen.has(entry.capability)) {
      issues.push(`Invalid or also-covered unhosted capability ${entry.capability}`);
    }
  }
  const uncovered = new Set();
  for (const { capability, package: owner, reason } of map.uncovered ?? []) {
    if (capability?.startsWith('feature:')) {
      if (typeof reason !== 'string' || !reason.trim()) {
        issues.push('Uncovered entries require a feature capability and a reason');
      }
    } else {
      if (!capability?.startsWith('api:') || (!selectedJob && !known.has(capability))) {
        issues.push(`Unknown or non-API uncovered capability ${capability}`);
      }
      if (typeof owner !== 'string' || !owner.trim() || typeof reason !== 'string' || !reason.trim()) {
        issues.push(`Uncovered capability ${capability} needs a package and reason`);
      }
    }
    if (seen.has(capability) || uncovered.has(capability)) {
      issues.push(`Duplicate capability ${capability}`);
    }
    uncovered.add(capability);
  }
  for (const capability of known) {
    if (!seen.has(capability) && !uncovered.has(capability)) issues.push(`Missing capability ${capability}`);
  }
  // A selected job checks only its own suite; sibling suites are checked in their own runs.
  const leaseScope = selectedJob ? leaseJobs.filter(job => job === selectedJob) : leaseJobs;
  for (const test of leaseScope.flatMap(job => [...(inventories[job]?.tests ?? [])])) {
    if (!mappedLeaseTests.has(test)) issues.push(`Missing coverage mapping for ${test}`);
  }
  if (issues.length) throw new Error([...new Set(issues)].join('\n'));
  return { pending };
}

export function parseLeaseInventory(output) {
  const names = output.trim().split('\n');
  const modes = new Set();
  for (const name of names) {
    const match = /^lease-model::(proofs|projection|mutations|witnesses)\/\w+\/[\w-]+\/\w+(?:\/\w+)?$/.exec(name);
    if (!match) throw new Error(`Invalid lease inventory entry ${name}`);
    modes.add(match[1]);
  }
  if (new Set(names).size !== names.length || modes.size !== leaseModes.length) {
    throw new Error('Duplicate or incomplete lease inventory');
  }
  return new Set(names);
}

export function leaseInventories(output) {
  const tests = output === undefined ? new Set() : parseLeaseInventory(output);
  return Object.fromEntries(leaseModes.map(mode => [
    `core/lease-${mode}`,
    {
      commands: [`models/lease/check.sh ${mode}`],
      tests: new Set([...tests].filter(name => name.startsWith(`lease-model::${mode}/`))),
    },
  ]));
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

function rustTests(binary, args = []) {
  return invoke(binary, ['--list', '--format', 'terse', ...args])
    .split(/\r?\n/)
    .filter(line => line.endsWith(': test'))
    .map(line => line.slice(0, -': test'.length));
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

function rustInventory({ targets, command, inventoryCommand = command, suffix = '', env, cwd, customTargets = [], explicitIgnored }, cli) {
  const output = invoke('cargo', [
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
    const listed = selectRustTests(rustTests(artifact.executable),
      customTargets.includes(target) ? [] : rustTests(artifact.executable, ['--ignored']), explicitIgnored);
    for (const name of listed.names) names.add(`${target}${suffix}::${name}`);
    for (const name of listed.skipped) skipped.add(`${target}${suffix}::${name}`);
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

export { evidenceInventory as webInventory };

// A web run is credited from the results its required step recorded in this job run.
function webRunInventory({ target, format, results }) {
  return evidenceInventory(readEvidence({ file: results, format, checkout: root }), format, target);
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
  const cli = new Set();
  for (const [runs, inventoryFor] of [[rustRuns, rustInventory], [nodeRuns, nodeInventory], [swiftRuns, swiftInventory], [webRuns, webRunInventory]]) {
    for (const spec of runs) {
      const { job, command, cwd = '.', platformJob = false } = spec;
      const suite = inventories[job] ??= { commands: [], tests: new Set(), deferred: platformJob };
      suite.commands.push({ command, cwd });
      if (spec.results) (suite.evidence ??= []).push({ command, cwd });
      if (spec.runners) suite.runners = [...suite.runners ?? [], ...spec.runners];
      if (selectedJob ? job !== selectedJob : platformJob) {
        suite.deferred = true;
        continue;
      }
      const result = await inventoryFor(spec, cli);
      for (const name of result.names) suite.tests.add(name);
      for (const name of result.skipped) skipped.add(name);
    }
  }
  Object.assign(inventories, leaseInventories(!selectedJob || leaseJobs.includes(selectedJob)
    ? invoke('models/lease/check.sh', ['inventory'])
    : undefined));
  const quarantine = readYaml('script/core/quarantine.yaml');
  const relevant = ({ job }) => selectedJob ? job === selectedJob : !job;
  checkSkippedTests({
    quarantine: quarantine.quarantine.filter(relevant),
    extended: quarantine.extended.filter(relevant),
  }, skipped, new Date().toISOString().slice(0, 10));
  const sources = selectedJob ? {} : deriveCapabilities(readYaml('api/openapi.yaml'), [...cli]);
  const map = readYaml((selectedJob ? process.argv[4] : process.argv[2]) ?? 'script/core/coverage.yaml');
  if (selectedJob) {
    map.coverage = map.coverage.flatMap(group => {
      const checks = group.checks.filter(check => check.job === selectedJob);
      return checks.length ? [{ ...group, checks }] : [];
    });
  }
  const { pending } = checkRegistry({
    map,
    sources,
    inventories,
    validate: readYaml('.github/workflows/validate.yaml'),
    core: readYaml('.github/workflows/core.yaml'),
    selectedJob,
  });
  const counts = Object.entries(sources).map(([name, ids]) => `${name}=${ids.length}`);
  if (selectedJob) {
    console.log(`Verified test inventory for ${selectedJob} on ${process.env.RUNNER_OS ?? process.platform}`);
    return;
  }
  const total = map.coverage.reduce((count, group) => count + group.capabilities.length, 0);
  console.log(`Core coverage verified for ${total - pending.size} capabilities. Derived inventory: ${counts.join(', ')}`);
  // A skipped platform job earns nothing: these are credited only by its own check.
  console.log(`Credited only by per-job inventories on their runners: ${pending.size} capabilities`);
  for (const { capability, package: owner, reason } of map.uncovered ?? []) {
    console.log(`Core capability not covered: ${capability} | ${owner ? `${owner} | ` : ''}${reason}`);
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await main().catch(error => {
    console.error(error.message);
    process.exitCode = 1;
  });
}
