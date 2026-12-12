import assert from 'node:assert/strict';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { createServer } from 'node:http';
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test, { after } from 'node:test';
import { fileURLToPath } from 'node:url';
import { parse } from 'yaml';
import { calledWorkflows, checkScopes } from './check-coverage.mjs';
import { discoverInputs, repositoryInputs, undeclaredInputs } from './ci-discovery.mjs';
import { carryTitle, gateErrors, proofJobs, readyOmissions, readyScoped, requiredCoreJobs, requiredJobs, shards } from './ci-gate.mjs';
import { carryJobs, chooseMode, fingerprintJobs } from './ci-history.mjs';
import {
  activeEvent, classify, classifyCheckout, comparisonAncestry, condition, config, coreJobsInput, diffPaths, draftFeedback,
  gateName, planDraft, planEvent, planJobs, planReady, rustAreas,
} from './ci-plan.mjs';

const root = fileURLToPath(new URL('../../', import.meta.url));
const workflow = file => parse(readFileSync(join(root, '.github/workflows', file + '.yaml'), 'utf8'));
const workflows = { validate: workflow('validate'), core: workflow('core') };

function repo(t) {
  const cwd = realpathSync(mkdtempSync(join(tmpdir(), 'canaveral-ci-git-')));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const env = { ...process.env, GIT_AUTHOR_NAME: 'CI', GIT_AUTHOR_EMAIL: 'ci@example.test',
    GIT_COMMITTER_NAME: 'CI', GIT_COMMITTER_EMAIL: 'ci@example.test' };
  const git = (args, input) => execFileSync('git', args, { cwd, env, input, encoding: 'utf8', stdio: ['pipe', 'pipe', 'pipe'] }).trim();
  git(['init', '-q']);
  function commit(files, ...parents) {
    const tree = {};
    for (const [path, content] of Object.entries(files)) {
      const parts = path.split('/');
      const leaf = parts.pop();
      let dir = tree;
      for (const part of parts) dir = dir[part] ??= {};
      dir[leaf] = git(['hash-object', '-w', '--stdin'], content);
    }
    function writeTree(dir) {
      return git(['mktree'], Object.entries(dir).map(([name, value]) => typeof value === 'string'
        ? '100644 blob ' + value + '\t' + name
        : '040000 tree ' + writeTree(value) + '\t' + name).join('\n') + (Object.keys(dir).length ? '\n' : ''));
    }
    return git(['commit-tree', writeTree(tree), ...parents.flatMap(parent => ['-p', parent])], 'fixture\n');
  }
  return { cwd, git, commit };
}

test('Git comparisons use the merge base and retain both sides of a rename', t => {
  const { cwd, commit } = repo(t);
  const old = 'unexpected-input.bin';
  const after = 'dashboard/copied.ts';
  const start = commit({ [old]: 'same bytes' });
  const base = commit({ [old]: 'same bytes', 'dashboard/only-on-base.ts': 'changed here only' }, start);
  const head = commit({ [after]: 'same bytes' }, start);
  assert.deepEqual(diffPaths(cwd, base, head).sort(), [after, old].sort());
  assert.equal(classifyCheckout(cwd, base, head, cwd, workflows).reason, 'unknown input ' + old);
  assert.equal(classifyCheckout(cwd, 'e'.repeat(40), head, cwd, workflows).full, true);
});

test('Git planner follows document readers and changed coverage rows, and any workflow change runs everything', t => {
  const { cwd, commit } = repo(t);
  const files = {
    'docs/example.md': 'old',
    'coordination/test/read.test.ts': 'readFile("docs/example.md")',
    '.github/workflows/coordination-shard.yaml': 'steps:\n  - uses: actions/checkout@' + 'a'.repeat(40),
    'script/core/coverage.yaml': 'coverage:\n  - capabilities: [feature:a]\n    checks: [{job: core/foundation, tests: [a]}]',
  };
  const start = commit(files);
  const compare = changes => classifyCheckout(cwd, start, commit({ ...files, ...changes }, start), cwd, workflows);
  assert.equal(compare({ 'docs/example.md': 'new' }).areas.typescript, true);
  assert.deepEqual(compare({ 'script/core/coverage.yaml': files['script/core/coverage.yaml'].replace('tests: [a]', 'tests: [b]') }).jobs, ['core/foundation']);
  for (const change of [files['.github/workflows/coordination-shard.yaml'].replace(/a{40}/, 'b'.repeat(40)), 'steps: []']) {
    const scope = compare({ '.github/workflows/coordination-shard.yaml': change });
    assert.equal(scope.full, true);
    assert.equal(scope.reason, 'global input .github/workflows/coordination-shard.yaml');
  }
  assert.equal(compare({ 'script/core/ci-areas.json': '{}' }).reason, 'global input script/core/ci-areas.json');
  const contract = classify(['api/openapi.yaml'], new Map());
  assert.equal(contract.full, false);
  assert.equal(contract.areas.foundation, true);
});

const roots = [...new Set(Object.values(config.cargo).filter(row => !row.optional).flatMap(row => row.packages ?? []))];
function metadata(cwd, names = roots, modelDep = false) {
  const packages = [...names, ...(modelDep ? ['retired-dependency'] : [])].map(name => ({
    id: name, name, targets: [{ kind: ['lib'] }], version: '1', source: null, manifest_path: join(cwd, 'crates', name, 'Cargo.toml'),
  }));
  return {
    packages, workspace_members: names,
    resolve: { nodes: packages.map(({ id }) => ({
      id, dependencies: modelDep && id === 'canaveral-model-execution' ? ['retired-dependency'] : [],
    })) },
  };
}

test('Git planner reads both lock and member graphs and widens on graph errors', t => {
  const { cwd, commit } = repo(t);
  const entry = name => '[[package]]\nname = "' + name + '"\nversion = "1"\n';
  const file = (extra = '') => '[workspace]\nmembers = ["crates/first"' + extra + ']\n';
  const start = commit({ 'Cargo.lock': entry('kept') + entry('retired-dependency'), 'Cargo.toml': file(', "crates/retired-member"') });
  const lock = commit({ 'Cargo.lock': entry('kept'), 'Cargo.toml': file(', "crates/retired-member"') }, start);
  const member = commit({ 'Cargo.lock': entry('kept') + entry('retired-dependency'), 'Cargo.toml': file() }, start);
  const oldGraph = { directory: cwd, metadata: metadata(cwd, [...roots, 'retired-member'], true) };
  const newGraph = { directory: cwd, metadata: metadata(cwd) };
  const compare = (head, graph) => classifyCheckout(cwd, start, head, cwd, { ...workflows, oldGraph, newGraph: graph });
  assert.equal(compare(lock, newGraph).areas.models, true);
  // cargo deny reads the whole lock, so any lock change selects its job.
  assert.equal(compare(lock, newGraph).areas.foundation, true);
  const removed = compare(member, newGraph);
  assert.equal(removed.areas.rust, true);
  assert.equal(removed.areas.models, false);
  assert.equal(compare(lock, { directory: cwd, metadata: {} }).areas.typescript, true);
  assert.throws(() => rustAreas(metadata(cwd, roots.filter(root => root !== 'canaveral-model-execution')), cwd), /Missing Cargo root/);
});

test('Git planner runs locked all-feature Cargo metadata', t => {
  const { cwd, commit } = repo(t);
  const start = commit({ 'crates/my-test/src/lib.rs': 'old' });
  const head = commit({ 'crates/my-test/src/lib.rs': 'new' }, start);
  const cargo = join(cwd, 'cargo');
  writeFileSync(cargo, '#!/bin/sh\nprintf "%s\\n" "$@" > "' + join(cwd, 'args') + '"\ncat "' + join(cwd, 'graph') + '"\n', { mode: 0o700 });
  writeFileSync(join(cwd, 'graph'), JSON.stringify(metadata(cwd, [...roots, 'my-test'])));
  const original = process.env.PATH;
  process.env.PATH = cwd + ':' + original;
  t.after(() => { process.env.PATH = original; });
  assert.equal(classifyCheckout(cwd, start, head, cwd, workflows).areas.rust, true);
  assert.equal(readFileSync(join(cwd, 'args'), 'utf8'), 'metadata\n--locked\n--all-features\n--format-version\n1\n');
});

test('Git ancestry and merge-tree proofs reject rewrites, base advances and changed inputs', t => {
  const { cwd, commit, git } = repo(t);
  const files = { 'data.txt': 'value', '.github/workflows/validate.yaml': 'jobs: {}' };
  const common = commit(files);
  const base = commit({ ...files, 'base.txt': 'same base' }, common);
  const before = commit({ ...files, 'pr.txt': 'previous' }, common);
  const branch = commit({ ...files, 'pr.txt': 'next' }, before);
  const merge = commit(files, base, branch);
  const { ancestor, advancedBase } = comparisonAncestry(cwd, base);
  assert.equal(ancestor(before, branch), true);
  assert.equal(ancestor(before, base), false);
  assert.equal(advancedBase(before, branch), false);
  assert.equal(advancedBase(before, merge), true);

  const plan = () => ({ validate: { rust: false, core: false }, core: { foundation: false } });
  git(['update-ref', 'HEAD', merge]);
  const prior = { pending: ['rust'], passed: { 'core/foundation': fingerprintJobs(cwd, base, plan())['core/foundation'] } };
  const same = carryJobs(plan(), prior, false, fingerprintJobs(cwd, base, plan()));
  assert.deepEqual(same.carried, ['rust']);
  assert.ok(same.reused['core/foundation']);
  assert.equal(carryJobs(plan(), prior, false, fingerprintJobs(cwd, common, plan())).core.foundation, true);
  for (const [path, value] of [['data.txt', 'changed'], ['.github/workflows/validate.yaml', 'jobs: {other: {}}']]) {
    git(['update-ref', 'HEAD', commit({ ...files, [path]: value }, merge)]);
    assert.equal(carryJobs(plan(), prior, false, fingerprintJobs(cwd, base, plan())).core.foundation, true);
  }
  const link = git(['hash-object', '-w', '--stdin'], 'some/other/path');
  const workflowsTree = git(['rev-parse', 'HEAD:.github']);
  const linked = git(['mktree'], '040000 tree ' + workflowsTree + '\t.github\n120000 blob ' + link + '\tlink\n');
  git(['update-ref', 'HEAD', git(['commit-tree', linked, '-p', merge], 'linked tree\n')]);
  assert.throws(() => fingerprintJobs(cwd, base, plan()), /links without an input proof/);
  const event = { action: 'synchronize', before, after: branch, pull_request: { draft: true, base: { sha: base, ref: 'main', repo: { full_name: 'org/repo' } }, head: { sha: branch, repo: { full_name: 'org/repo' } } } };
  assert.equal(chooseMode('pull_request', event, { head: before, base, branch: 'main' }, ancestor, 2, advancedBase).mode, 'full');
});

test('input discovery requires explicit sharing for Rust, script, workflow and fixture reads', () => {
  const actual = repositoryInputs(root);
  assert.ok(actual.get('coordination/src/providers/apple-native.rs').has('crates/apple-native/src/main.rs'));
  assert.ok(actual.get('qualification/promotions.json').has('crates/model-execution/build.rs'));
  assert.deepEqual(undeclaredInputs(actual, config.sharedInputs), []);
  const edges = discoverInputs(new Map([
    ['crates/a/src/main.rs', ['#[path = "../../../fixtures/module.rs"]',
      'include!("../../../fixtures/included.rs")', 'include_str!("../../../fixtures/text.txt")',
      'include_bytes!("../../../fixtures/blob.bin")'].join('\n')],
    ['crates/a/build.rs', 'println!("cargo:rerun-if-changed=../../fixtures/build.txt");'],
    ['script/verify.mjs', 'readFileSync("fixtures/shared.json")'],
    ['.github/workflows/test.yaml', 'run: node script/verify.mjs'],
    ...['module.rs', 'included.rs', 'text.txt', 'blob.bin', 'build.txt', 'shared.json'].map(path => ['fixtures/' + path, '']),
  ]));
  assert.deepEqual([...edges.keys()].sort(), [
    'fixtures/blob.bin', 'fixtures/build.txt', 'fixtures/included.rs', 'fixtures/module.rs', 'fixtures/shared.json', 'fixtures/text.txt', 'script/verify.mjs',
  ]);
  assert.equal(undeclaredInputs(edges, []).length, 7);
  const plan = classify(['coordination/src/providers/apple-native.rs', 'qualification/promotions.json'], new Map());
  assert.equal(plan.areas.rust && plan.areas.models, true);
});

test('checked-in validation separates draft feedback and cannot skip the required gate', () => {
  const { validate, core } = workflows;
  const gate = validate.jobs['ci-required'];
  assert.deepEqual(checkScopes(validate, core), []);
  assert.deepEqual(validate.on.merge_group.types, ['checks_requested']);
  assert.equal(validate.on.pull_request.types.includes('unlabeled'), false);
  assert.equal(validate.concurrency['cancel-in-progress'], "$" + "{{ github.event_name == 'pull_request' }}");
  assert.deepEqual(gate.needs.toSorted(), ['detect', ...requiredJobs].sort());
  assert.equal(gate.if, '$' + '{{ always() }}');
  assert.equal(gate.name, gateName);
  assert.equal(core.on.workflow_call.inputs.jobs.default, '');
  assert.equal(validate.jobs.core.with.jobs, coreJobsInput);
  const detector = validate.jobs.detect;
  assert.equal(detector.steps.find(step => step.id === 'scope').if, planEvent);
  const selected = detector.steps.find(step => step.with?.path === 'ci-selected.json');
  const final = gate.steps.find(step => step.with?.path === 'ci-state.json');
  assert.match(selected.uses, /^actions\/upload-artifact@/);
  assert.match(final.uses, /^actions\/upload-artifact@/);
  assert.equal(selected.if, draftFeedback + " && github.event.action != 'ready_for_review'");
  assert.equal(final.if, 'always() && !cancelled() && ' + draftFeedback);
  assert.equal(gate.steps.find(step => step.if === 'cancelled()').run, 'exit 1');
  for (const id of requiredJobs.filter(id => !['validate', 'workflow-lint'].includes(id))) {
    assert.equal(validate.jobs[id].needs, 'detect');
    assert.equal(validate.jobs[id].if, condition(id));
  }
  for (const [id, job] of Object.entries(core.jobs)) assert.equal(job.if, condition('core/' + id));

  for (const change of [
    (v) => { v.jobs['ci-required'].if = false; },
    (v) => { delete v.jobs.rust.needs; },
    (v) => { v.jobs.core.with.jobs = ''; },
    (v) => { v.jobs['ci-required'].steps.at(-1).run = 'exit 0'; },
    (v, c, scopes) => { scopes.jobs.unknown = ['rust']; },
  ]) {
    const v = structuredClone(validate), c = structuredClone(core), scopes = structuredClone(config);
    change(v, c, scopes);
    assert.notEqual(checkScopes(v, c, scopes).length, 0);
  }
});

test('the actual full gate ignores an undersized planner output and rejects skips', () => {
  const results = Object.fromEntries(['detect', ...requiredJobs].map(id => [id, { result: 'success', outputs: {} }]));
  results.detect.outputs.plan = '{"validate":{"rust":false}}';
  results.core.outputs.results = JSON.stringify(Object.fromEntries(requiredCoreJobs.map(id => [id, { result: 'success' }])));
  results.validate.outputs['core-coverage'] = 'true';
  for (const id of proofJobs) results[id].outputs.completed = 'true';
  results['remote-tls-acceptance'].result = 'skipped';
  const gate = overrides => spawnSync(process.execPath, ['script/core/ci-gate.mjs'], {
    cwd: root, env: { ...process.env, RESULTS: JSON.stringify({ ...results, ...overrides }), DRAFT_FEEDBACK: 'false' },
  }).status;
  assert.equal(gate(), 0);
  for (const result of ['skipped', 'failure', 'cancelled']) {
    assert.equal(gate({ rust: { result } }), 1);
    assert.equal(gate({ detect: { result } }), 1);
  }
  assert.equal(gate({ detect: undefined }), 1);
  assert.equal(gate({ core: { result: 'success', outputs: { results: '{}' } } }), 1);
});

test('draft gate requires a separate fingerprint proof for each skipped core job', () => {
  const digest = 'a'.repeat(64);
  const plan = {
    validate: Object.fromEntries(requiredJobs.map(id => [id, id !== 'core' && id !== 'remote-tls-acceptance'])),
    core: { foundation: false, 'linux-capabilities': false },
    checkpoint: { pr: 1 }, fingerprints: { 'core/foundation': digest, 'core/linux-capabilities': digest },
    reused: { 'core/foundation': digest, 'core/linux-capabilities': digest },
  };
  const jobs = Object.fromEntries(Object.entries(plan.validate).map(([id, selected]) =>
    [id, { result: selected ? 'success' : 'skipped', outputs: { completed: 'true', 'core-coverage': 'true' } }]));
  const result = () => spawnSync(process.execPath, [join(root, 'script/core/ci-gate.mjs')], {
    cwd: root, env: { ...process.env, GITHUB_EVENT_NAME: 'fixture', DRAFT_FEEDBACK: 'true',
      RESULTS: JSON.stringify({ ...jobs, detect: { result: 'success', outputs: { plan: JSON.stringify(plan) } } }) },
  }).status;
  assert.equal(result(), 0);
  delete plan.reused['core/foundation'];
  assert.equal(result(), 1);
  delete plan.checkpoint;
  assert.equal(result(), 1);
});

test('draft scope compares the tested tree against the current base and reuses only matching job inputs', t => {
  const { cwd, commit } = repo(t);
  const files = {
    '.github/workflows/validate.yaml': 'jobs: {}',
    'tools/browser-image/feature.txt': 'old',
    'dashboard/src/feature.txt': 'old',
  };
  const ancestor = commit(files);
  const baseFiles = { ...files, 'dashboard/src/base-only.ts': 'present on the current base' };
  const base = commit(baseFiles, ancestor);
  const rawHead = commit({ ...files, 'tools/browser-image/feature.txt': 'new' }, ancestor);
  const change = { ...baseFiles, 'tools/browser-image/feature.txt': 'new' };
  const first = commit(change, base, rawHead);
  const next = commit({ ...change, 'dashboard/src/feature.txt': 'new' }, first);
  const options = { newGraph: { directory: cwd, metadata: metadata(cwd) } };
  const draft = (tree, extra) => planDraft(cwd, base, tree, workflows.validate, workflows.core, { ...options, ...extra });
  const selected = ({ validate }) => Object.keys(validate).filter(id => validate[id]).sort();
  const firstPlan = draft(first);
  assert.deepEqual(selected(firstPlan), ['browser-vm-image', 'validate', 'workflow-lint']);
  assert.ok(firstPlan.unaffected.includes('rust'));
  assert.ok(!firstPlan.reused.rust);
  const report = join(cwd, 'summary');
  const gate = plan => {
    const results = Object.fromEntries(Object.entries(plan.validate).map(([id, selected]) =>
      [id, { result: selected ? 'success' : 'skipped', outputs: { completed: 'true', 'core-coverage': 'true' } }]));
    results.detect = { result: 'success', outputs: { plan: JSON.stringify({ ...plan, checkpoint: { pr: 1 } }) } };
    return spawnSync(process.execPath, [join(root, 'script/core/ci-gate.mjs')], { cwd, env: {
      ...process.env, GITHUB_EVENT_NAME: 'fixture', DRAFT_FEEDBACK: 'true', RESULTS: JSON.stringify(results), GITHUB_STEP_SUMMARY: report,
    } }).status;
  };
  assert.equal(gate(firstPlan), 0);
  assert.match(readFileSync(report, 'utf8'), /Ran: .*browser-vm-image \(success\)/);
  assert.match(readFileSync(report, 'utf8'), /Skipped as unaffected: .*rust/);
  assert.equal(gate({ ...firstPlan, unaffected: firstPlan.unaffected.filter(id => id !== 'rust') }), 1);
  const prior = { passed: { 'browser-vm-image': firstPlan.fingerprints['browser-vm-image'] }, pending: [] };
  const second = draft(next, { prior });
  assert.equal(second.validate['browser-vm-image'], false);
  assert.equal(second.reused['browser-vm-image'], prior.passed['browser-vm-image']);
  assert.equal(gate(second), 0);
  assert.match(readFileSync(report, 'utf8'), /Reused success: .*browser-vm-image/);
  assert.equal(second.validate.dashboard, true);
  assert.notEqual(second.fingerprints.dashboard, firstPlan.fingerprints.dashboard);
  assert.equal(second.fingerprints.rust, firstPlan.fingerprints.rust);
  const third = commit({ ...change, 'tools/browser-image/feature.txt': 'third' }, next);
  assert.equal(draft(third, { prior }).validate['browser-vm-image'], true);
  assert.equal(draft(first, { prior: { pending: ['rust'], passed: {} } }).validate.rust, true);
  assert.equal(draft(first, { prior, uncertain: true }).validate.rust, true);
  const policy = commit({ ...change, 'script/core/ci-areas.json': '{}' }, first);
  assert.equal(draft(policy, { prior }).validate['browser-vm-image'], true);
});

test('a shared include changes the scope and proof for both consuming areas', t => {
  const { cwd, commit } = repo(t);
  const files = {
    '.github/workflows/validate.yaml': 'jobs: {}',
    'api/openapi.yaml': 'old',
    'crates/canaveral-model-execution/src/lib.rs': 'include_str!("../../../api/openapi.yaml");',
  };
  const base = commit(files);
  const changed = { ...files, 'api/openapi.yaml': 'new' };
  const head = commit(changed, base);
  const graph = { directory: cwd, metadata: metadata(cwd) };
  const draft = tree => planDraft(cwd, base, tree, workflows.validate, workflows.core, { newGraph: graph });
  const previous = draft(base), current = draft(head);
  assert.equal(current.full, false);
  assert.equal(current.validate.rust, true);
  assert.equal(current.core.foundation, true);
  assert.equal(current.validate.dashboard, false);
  assert.notEqual(current.fingerprints.rust, previous.fingerprints.rust);
  assert.notEqual(current.fingerprints['core/foundation'], previous.fingerprints['core/foundation']);
  const removed = draft(commit({ ...files, 'crates/canaveral-model-execution/src/lib.rs': '' }, head));
  assert.equal(removed.validate.rust, true);
  assert.notEqual(removed.fingerprints.rust, current.fingerprints.rust);
});

test('a draft edit to a crate that a validation script tests selects that job', t => {
  // legacy-validation runs fixtures/migration/verify_lease_guard.mjs, which runs
  // `cargo test -p canaveral-execution-core`. An isolated edit to that crate
  // once selected only the Rust job.
  const { cwd, commit } = repo(t);
  const files = {
    '.github/workflows/validate.yaml': 'jobs: {}',
    'crates/execution-core/src/lease_guard.rs': 'old',
    'dashboard/src/feature.txt': 'old',
  };
  const base = commit(files);
  const head = commit({ ...files, 'crates/execution-core/src/lease_guard.rs': 'new' }, base);
  const graph = metadata(cwd);
  graph.packages.find(pkg => pkg.name === 'canaveral-execution-core').manifest_path = join(cwd, 'crates/execution-core/Cargo.toml');
  const draft = tree => planDraft(cwd, base, tree, workflows.validate, workflows.core, { newGraph: { directory: cwd, metadata: graph } });
  const before = draft(base), plan = draft(head);
  assert.equal(plan.full, false);
  assert.equal(plan.validate['legacy-validation'], true);
  assert.equal(plan.validate.rust, true);
  assert.equal(plan.validate.dashboard, false);
  assert.notEqual(plan.fingerprints['legacy-validation'], before.fingerprints['legacy-validation']);
  // The scope check finds the edge through the script, so the area cannot be dropped silently.
  const scopes = structuredClone(config);
  scopes.jobs['legacy-validation'] = scopes.jobs['legacy-validation'].filter(area => area !== 'lease-guard');
  assert.ok(checkScopes(workflows.validate, workflows.core, scopes).includes('Job legacy-validation runs `cargo test` on '
    + 'canaveral-execution-core outside its areas (through fixtures/migration/verify_lease_guard.mjs)'));
});

test('ready and merge-group events read no draft proof', () => {
  const before = 'a'.repeat(40), after = 'b'.repeat(40);
  const pr = { draft: false, base: { sha: before, ref: 'main' }, head: { sha: after } };
  const prior = { head: before, base: before, branch: 'main', passed: { rust: 'a'.repeat(64) } };
  for (const [type, event] of [['pull_request', { action: 'ready_for_review', pull_request: pr }],
    ['merge_group', { action: 'checks_requested' }]]) {
    assert.equal(chooseMode(type, event, prior, () => true).mode, 'full');
  }
  // A ready pull request is planned by planReady, which takes no prior run.
  assert.equal(workflows.validate.jobs.detect.steps.find(step => step.id === 'scope').if, planEvent);
  assert.equal(planReady.length, 4);
});

const fullResults = () => {
  const results = Object.fromEntries(['detect', ...requiredJobs].map(id => [id, { result: 'success', outputs: {} }]));
  results.core.outputs.results = JSON.stringify(Object.fromEntries(requiredCoreJobs.map(id => [id, { result: 'success' }])));
  results.validate.outputs['core-coverage'] = 'true';
  for (const id of proofJobs) results[id].outputs.completed = 'true';
  results['remote-tls-acceptance'].result = 'skipped';
  return results;
};
// The gate writes its proof and checkpoint files to its working directory.
const gateDirectory = realpathSync(mkdtempSync(join(tmpdir(), 'canaveral-ci-gate-')));
after(() => rmSync(gateDirectory, { recursive: true, force: true }));
function runGate(env) {
  rmSync(join(gateDirectory, 'ci-required-proof.json'), { force: true });
  return new Promise((done, fail) => {
    const child = spawn(process.execPath, [join(root, 'script/core/ci-gate.mjs')], { cwd: gateDirectory, env: { ...process.env, ...env }, stdio: ['ignore', 'pipe', 'pipe'] });
    let output = '';
    child.stdout.on('data', data => { output += data; });
    child.stderr.on('data', data => { output += data; });
    child.on('error', fail);
    child.on('close', status => done({ status, output }));
  });
}

test('the actual gate re-reads the pull request base on ready pull requests', async t => {
  const tested = { merge: '3'.repeat(40), base: '1'.repeat(40), head: '2'.repeat(40) };
  const live = { base: tested.base, head: tested.head, ref: 'main', status: 200 };
  const server = createServer((request, response) => {
    const path = request.url.split('?')[0].replace('/repos/owner/repo/', '');
    const body = path === `commits/${tested.merge}` ? { parents: [{ sha: tested.base }, { sha: tested.head }] }
      : path === 'pulls/7' ? { base: { ref: live.ref }, head: { sha: live.head } }
        : path === `git/ref/heads/${live.ref}` ? { object: { sha: live.base } }
          : path === 'rules/branches/main' ? live.rules ?? [] : undefined;
    response.writeHead(body ? live.status : 404, { 'content-type': 'application/json' });
    response.end(JSON.stringify(body ?? {}));
  });
  await new Promise(ready => server.listen(0, '127.0.0.1', ready));
  t.after(() => server.close());
  const env = {
    RESULTS: JSON.stringify(fullResults()), DRAFT_FEEDBACK: 'false', BASE_CHECK: 'true', PR_NUMBER: '7', GATE_TOKEN: 'fixture',
    GITHUB_API_URL: `http://127.0.0.1:${server.address().port}`, GITHUB_REPOSITORY: 'owner/repo', GITHUB_SHA: tested.merge, GITHUB_BASE_REF: 'main',
  };
  assert.equal((await runGate({ ...env, GITHUB_RUN_ID: '41', GITHUB_RUN_ATTEMPT: '2' })).status, 0);
  // The ready gate records whose run this is for later carried runs.
  assert.deepEqual(JSON.parse(readFileSync(join(gateDirectory, 'ci-required-proof.json'), 'utf8')), {
    version: 1, repository: 'owner/repo', pr: 7, run: 41, attempt: 2, head: tested.head, baseRef: 'main', baseSha: tested.base, passed: true });
  // A ready run may omit a ready-scoped job only with a plan for this merge
  // commit. Push and merge group runs (no BASE_CHECK) omit nothing.
  const omitting = tree => {
    const results = fullResults();
    results['native-compile'] = { result: 'skipped', outputs: {} };
    results.detect.outputs.plan = JSON.stringify({
      validate: Object.fromEntries(requiredJobs.map(id => [id, !['native-compile', 'remote-tls-acceptance'].includes(id)])),
      core: Object.fromEntries(requiredCoreJobs.map(id => [id, true])), omitted: ['native-compile'], ready: { tree },
    });
    return JSON.stringify(results);
  };
  assert.equal((await runGate({ ...env, RESULTS: omitting(tested.merge) })).status, 0);
  assert.equal((await runGate({ ...env, RESULTS: omitting('4'.repeat(40)) })).status, 1);
  assert.equal((await runGate({ ...env, RESULTS: omitting(tested.merge), BASE_CHECK: 'false' })).status, 1);
  live.base = '9'.repeat(40);
  const moved = await runGate(env);
  assert.equal(moved.status, 1);
  assert.equal(JSON.parse(readFileSync(join(gateDirectory, 'ci-required-proof.json'), 'utf8')).passed, false);
  assert.match(moved.output, /Base branch main moved/);
  assert.doesNotMatch(moved.output, /fixture|127\.0\.0\.1/);
  live.rules = [{ type: 'merge_queue' }];
  const queued = await runGate(env);
  assert.equal(queued.status, 0);
  assert.match(queued.output, /merge queue revalidates against the current base/);
  assert.equal((await runGate({ ...env, BASE_CHECK: 'false' })).status, 0);
  live.base = tested.base;
  live.status = 500;
  const unavailable = await runGate(env);
  assert.equal(unavailable.status, 1);
  assert.match(unavailable.output, /Could not re-read/);
});

// A small evaluator for the GitHub expression forms the workflow uses, so the
// event routing can be checked against the checked-in expressions.
function evaluate(source, context) {
  const tokens = source.match(/'(?:[^']|'')*'|[A-Za-z_][\w-]*(?:\.[A-Za-z_][\w-]*)*|\d+|==|!=|&&|\|\||[!(),.[\]]|\S/g);
  let index = 0;
  const truthy = value => !(value === false || value === null || value === undefined || value === '' || value === 0);
  const equal = (a, b) => typeof a === 'string' && typeof b === 'string' ? a.toLowerCase() === b.toLowerCase() : (a ?? null) === (b ?? null);
  const expect = token => assert.equal(tokens[index++], token);
  function primary() {
    let value = atom();
    while (['.', '['].includes(tokens[index])) {
      const bracket = tokens[index++] === '[';
      const key = bracket ? or() : (name => () => name)(tokens[index++]);
      if (bracket) expect(']');
      const object = value;
      value = () => object()?.[key()] ?? null;
    }
    return value;
  }
  function atom() {
    const token = tokens[index++];
    if (token === '!') { const operand = primary(); return () => !truthy(operand()); }
    if (token === '(') { const inner = or(); expect(')'); return inner; }
    if (token.startsWith("'")) return () => token.slice(1, -1).replace(/''/g, "'");
    if (['true', 'false', 'null'].includes(token) || /^\d+$/.test(token)) return () => JSON.parse(token);
    if (tokens[index] === '(') {
      assert.ok(['format', 'fromJSON', 'toJSON'].includes(token));
      index++;
      const args = [];
      while (tokens[index] !== ')') { args.push(or()); if (tokens[index] === ',') index++; }
      index++;
      if (token === 'fromJSON') return () => JSON.parse(args[0]());
      if (token === 'toJSON') return () => JSON.stringify(args[0]());
      return () => { const values = args.map(arg => arg()); return values[0].replace(/\{(\d+)\}/g, (_, n) => String(values[Number(n) + 1])); };
    }
    assert.match(token, /^[A-Za-z_]/);
    return () => token.split('.').reduce((value, key) => value?.[key] ?? null, context);
  }
  function compare() {
    let left = primary();
    while (['==', '!='].includes(tokens[index])) {
      const op = tokens[index++], a = left, b = primary();
      left = () => equal(a(), b()) === (op === '==');
    }
    return left;
  }
  function chain(operator, next, pick) {
    return () => {
      let left = next();
      while (tokens[index] === operator) { index++; const a = left, b = next(); left = () => pick(a, b); }
      return left;
    };
  }
  const and = chain('&&', compare, (a, b) => { const value = a(); return truthy(value) ? b() : value; });
  const or = chain('||', and, (a, b) => { const value = a(); return truthy(value) ? value : b(); });
  const result = or();
  assert.equal(index, tokens.length);
  return result();
}
const render = (text, context) => {
  const whole = /^\$\{\{([\s\S]*)\}\}$/.exec(text.trim());
  return whole ? evaluate(whole[1], context) : text.replace(/\$\{\{([\s\S]*?)\}\}/g, (_, inner) => String(evaluate(inner, context)));
};

test('unchanged-input events neither cancel the full run nor leave the head without ci-required', async t => {
  const { validate } = workflows;
  // A ready run's plan selects every job; ready omissions are checked below.
  const plan = JSON.stringify({ validate: Object.fromEntries(requiredJobs.map(id => [id, true])) });
  const pr = (draft, action, extra = {}) => ({ github: { event_name: 'pull_request', run_id: '99',
    event: { action, pull_request: { number: 7, draft }, ...extra } }, needs: { detect: { outputs: { plan } } } });
  for (const [label, context, active, gate] of [
    ['push', { github: { event_name: 'push', run_id: '99', event: {} } }, true, 'ci-required'],
    ['merge group', { github: { event_name: 'merge_group', run_id: '99', event: { action: 'checks_requested' } } }, true, 'ci-required'],
    ['ready push', pr(false, 'synchronize'), true, 'ci-required'],
    ['ready for review', pr(false, 'ready_for_review'), true, 'ci-required'],
    ['ready base change', pr(false, 'edited', { changes: { base: { ref: { from: 'old' } } } }), true, 'ci-required'],
    ['ready title edit', pr(false, 'edited', { changes: { title: { from: 'old' } } }), false, 'ci-required'],
    ['ready body edit', pr(false, 'edited', { changes: { body: { from: 'old' } } }), false, 'ci-required'],
    ['ready label', pr(false, 'labeled', { label: { name: 'documentation' } }), false, 'ci-required'],
    ['ready full label', pr(false, 'labeled', { label: { name: 'ci:full' } }), true, 'ci-required'],
    ['draft label', pr(true, 'labeled', { label: { name: 'documentation' } }), true, 'ci-draft'],
    ['draft full label', pr(true, 'labeled', { label: { name: 'ci:full' } }), true, 'ci-draft'],
    ['draft edit', pr(true, 'edited', { changes: { title: { from: 'old' } } }), true, 'ci-draft'],
  ]) {
    assert.equal(!!evaluate(activeEvent, context), active, label);
    assert.equal(render(validate.jobs['ci-required'].name, context), gate, label);
    assert.equal(render(validate.jobs['ci-required'].steps[1].env.UNCHANGED_INPUT, context), !active, label);
    assert.equal(render(validate['run-name'], context), active ? '' : carryTitle, label);
    assert.equal(render(String(validate.jobs['ci-required']['timeout-minutes']), context), active ? 5 : 120, label);
    const group = render(validate.concurrency.group, context);
    assert.equal(group, context.github.event_name === 'pull_request' ? `validate-7-${active ? 'run' : 'unchanged'}` : 'validate-99', label);
    if (context.github.event.pull_request?.draft) continue;
    for (const [id, job] of Object.entries(validate.jobs)) {
      if (['detect', 'ci-required', 'remote-tls-acceptance'].includes(id)) continue;
      assert.equal(!!evaluate(job.if, context), active, `${label}: ${id}`);
    }
  }
  // The carried run's gate reports the newest full run's ci-required for the
  // same head. The fixture repeats PR #217: a synchronize run (10) and a body
  // edit's run (11) one second apart, the edit's run carrying forward.
  const head = '2'.repeat(40);
  const live = { head, runs: [], jobs: {}, proofs: {} };
  const server = createServer((request, response) => {
    const url = new URL(request.url, 'http://fixture');
    const path = url.pathname.replace('/repos/owner/repo/', '');
    const job = /^actions\/runs\/(\d+)\/jobs$/.exec(path);
    const artifacts = /^actions\/runs\/(\d+)\/artifacts$/.exec(path);
    const download = /^actions\/artifacts\/(\d+)\/zip$/.exec(path);
    if (download && live.proofs[download[1]]) {
      const directory = mkdtempSync(join(tmpdir(), 'canaveral-proof-fixture-'));
      writeFileSync(join(directory, 'ci-required-proof.json'), JSON.stringify(live.proofs[download[1]]));
      execFileSync('zip', ['-q', 'proof.zip', 'ci-required-proof.json'], { cwd: directory });
      response.writeHead(200, { 'content-type': 'application/zip' });
      response.end(readFileSync(join(directory, 'proof.zip')));
      rmSync(directory, { recursive: true, force: true });
      return;
    }
    const body = path === 'actions/runs/11' ? { id: 11, head_sha: head, workflow_id: 5, head_repository: { id: 100 }, head_branch: 'feat/x' }
      : path === 'pulls/7' ? { head: { sha: live.head }, base: { ref: 'main' } }
        : path === 'actions/workflows/5/runs' && url.searchParams.get('head_sha') === head
          && url.searchParams.get('event') === 'pull_request' ? { workflow_runs: live.runs }
          : job && live.jobs[job[1]] ? { total_count: live.jobs[job[1]].length, jobs: live.jobs[job[1]] }
            : artifacts ? { artifacts: live.proofs[artifacts[1]] ? [{ id: Number(artifacts[1]), name: 'ci-required-proof-1', expired: false, size_in_bytes: 200 }] : [] }
              : undefined;
    response.writeHead(body ? 200 : 404, { 'content-type': 'application/json' });
    response.end(JSON.stringify(body ?? {}));
  });
  await new Promise(ready => server.listen(0, '127.0.0.1', ready));
  t.after(() => server.close());
  const results = Object.fromEntries(['detect', ...requiredJobs].map(id => [id, { result: 'skipped' }]));
  results.detect = { result: 'success', outputs: {} };
  const env = { RESULTS: JSON.stringify(results), DRAFT_FEEDBACK: 'false', UNCHANGED_INPUT: 'true', BASE_CHECK: 'true',
    PR_NUMBER: '7', GATE_TOKEN: 'fixture', GITHUB_API_URL: `http://127.0.0.1:${server.address().port}`,
    GITHUB_REPOSITORY: 'owner/repo', GITHUB_RUN_ID: '11' };
  // GitHub lists every open pull request with this head on each run, so a
  // stacked pull request's run lists #7 as well; only the proof tells them apart.
  const run = (id, title, conclusion) => ({ id, run_attempt: 1, head_sha: head, event: 'pull_request', display_title: title, status: 'completed', conclusion,
    head_repository: { id: 100 }, head_branch: 'feat/x', pull_requests: [{ number: 7, base: { ref: 'main' } }, { number: 8, base: { ref: 'release' } }] });
  const proof = (id, pr, baseRef, passed) => ({ version: 1, repository: 'owner/repo', pr, run: id, attempt: 1, head, baseRef, baseSha: '1'.repeat(40), passed });
  live.runs = [run(11, carryTitle, null), run(10, 'feat: example', 'success')];
  live.jobs[10] = ['detect', 'validate', 'ci-required'].map(name => ({ name, status: 'completed', conclusion: 'success' }));
  live.proofs[10] = proof(10, 7, 'main', true);
  const carried = await runGate(env);
  assert.equal(carried.status, 0, carried.output);
  assert.match(carried.output, /Full run 10 for this head and base passed ci-required/);
  live.jobs[10][2].conclusion = 'failure';
  live.proofs[10] = proof(10, 7, 'main', false);
  assert.match((await runGate(env)).output, /concluded failure/);
  assert.equal((await runGate(env)).status, 1);
  // A stacked pull request's passing run for the same commit is not carried.
  live.runs = [run(11, carryTitle, null), run(12, 'feat: example', 'success'), run(10, 'feat: example', 'failure')];
  live.jobs[12] = ['detect', 'validate', 'ci-required'].map(name => ({ name, status: 'completed', conclusion: 'success' }));
  live.proofs[12] = proof(12, 8, 'release', true);
  const stacked = await runGate(env);
  assert.match(stacked.output, /full run 10 for this head concluded failure/);
  assert.doesNotMatch(stacked.output, /fixture|127\.0\.0\.1/);
  // Polling while no full run is listed is covered in ci-gate.test.mjs.
  live.runs = [run(11, carryTitle, null), run(10, 'feat: example', 'success')];
  live.head = '3'.repeat(40);
  assert.match((await runGate(env)).output, /head is now 3{40}/);
  assert.equal((await runGate({ ...env, GATE_TOKEN: '' })).status, 1);
  assert.equal((await runGate({ ...env, UNCHANGED_INPUT: 'false' })).status, 1);
});

test('the workflow check rejects step skips, allowed failures and unproven reusable jobs', () => {
  const { validate, core } = workflows;
  const called = calledWorkflows(validate);
  const shard = 'coordination-shard.yaml', browser = 'browser-image.yaml';
  assert.deepEqual(Object.keys(called).sort(), [browser, shard]);
  assert.deepEqual(checkScopes(validate, core, config, called), []);
  const step = (job, run) => job.steps.find(item => item.run?.startsWith(run));
  for (const [label, change, pattern] of [
    ['step condition', v => { step(v.jobs.rust, 'cargo test').if = false; }, /Unsanctioned step condition in Job rust/],
    ['step expression', v => { step(v.jobs.rust, 'cargo test').if = "${{ github.event_name == 'push' }}"; }, /Unsanctioned step condition/],
    ['step allowed to fail', v => { step(v.jobs.rust, 'cargo test')['continue-on-error'] = true; }, /Job rust step .* is allowed to fail/],
    ['failure condition outside an upload', v => { step(v.jobs.rust, 'cargo test').if = 'failure()'; }, /Unsanctioned step condition/],
    ['nested core step', (v, c) => { step(c.jobs.foundation, 'cargo test').if = 'false'; }, /Job core\/foundation/],
    ['nested core step failure', (v, c) => { step(c.jobs.foundation, 'cargo test')['continue-on-error'] = '${{ true }}'; }, /allowed to fail/],
    ['job allowed to fail', v => { v.jobs.rust['continue-on-error'] = false; }, /Job rust is allowed to fail/],
    ['workspace formatting in a scoped job', v => { v.jobs.rust.steps.push({ run: 'cargo fmt --all --check' }); }, /Job rust runs workspace-wide `cargo fmt`/],
    ['workspace graph check outside its area', (v, c) => { c.jobs['mesh-control'].steps.push({ run: 'cargo deny --locked check' }); }, /Job core\/mesh-control runs cargo deny/],
    ['reusable workflow command outside the area', (v, c, w) => { w[shard].jobs.test.steps.splice(1, 0, { run: 'cargo test -p canaveral-mesh' }); }, /Job typescript-parallel-1 runs `cargo test` on canaveral-mesh/],
    ['inner job condition', (v, c, w) => { w[browser].jobs.build.if = "github.event_name == 'push'"; }, /condition for job browser-vm-image\/build/],
    ['inner job failure', (v, c, w) => { w[shard].jobs.test['continue-on-error'] = true; }, /typescript-parallel-1\/test is allowed to fail/],
    ['inner step condition', (v, c, w) => { step(w[shard].jobs.test, 'npm run build').if = "inputs.group == 'timed'"; }, /Unsanctioned step condition in Job typescript-timed-1\/test/],
    ['inner step failure', (v, c, w) => { step(w[browser].jobs.build, 'sudo bash tools/browser-image/build.sh')['continue-on-error'] = true; }, /browser-vm-image\/build step .* is allowed to fail/],
    ['browser proof removed', (v, c, w) => { w[browser].jobs.build.steps.pop(); }, /browser-vm-image must return the completion proof/],
    ['browser proof output removed', (v, c, w) => { delete w[browser].on.workflow_call.outputs; }, /browser-vm-image must return the completion proof/],
    ['proof step conditional', (v, c, w) => { w[shard].jobs.test.steps.at(-1).if = "runner.os == 'Linux'"; }, /typescript-parallel-1 must return the completion proof/],
    ['second inner job', (v, c, w) => { w[browser].jobs.other = { steps: [] }; }, /browser-vm-image must return the completion proof/],
    ['proof job inlined', v => { v.jobs['browser-vm-image'] = { needs: 'detect', if: condition('browser-vm-image'), steps: [] }; }, /must call a reusable workflow/],
    ['detect step condition', v => { v.jobs.detect.steps[0].if = 'false'; }, /Unsanctioned step condition in Job detect/],
    ['gate step allowed to fail', v => { v.jobs['ci-required'].steps[1]['continue-on-error'] = true; }, /ci-required must run the shared gate/],
    ['gate base check removed', v => { delete v.jobs['ci-required'].steps[1].env.BASE_CHECK; }, /ci-required must run the shared gate/],
    ['gate cannot read the pull request', v => { delete v.jobs['ci-required'].permissions; }, /ci-required must run the shared gate/],
    ['gate cannot read earlier runs', v => { delete v.jobs['ci-required'].permissions.actions; }, /ci-required must run the shared gate/],
    ['carried runs untitled', v => { delete v['run-name']; }, /ci-required must run the shared gate/],
    ['full runs record no proof', v => { v.jobs['ci-required'].steps = v.jobs['ci-required'].steps.filter(step => step.with?.path !== 'ci-required-proof.json'); }, /ci-required must run the shared gate/],
    ['proof upload skipped on failure', v => { v.jobs['ci-required'].steps.find(step => step.with?.path === 'ci-required-proof.json').if = 'success()'; }, /ci-required must run the shared gate|Unsanctioned step condition/],
    ['carried run cannot wait for the full run', v => { v.jobs['ci-required']['timeout-minutes'] = 5; }, /ci-required must run the shared gate/],
    ['unchanged events report another check', v => { v.jobs['ci-required'].name = v.jobs['ci-required'].name.replace("|| 'ci-required'", "|| 'ci-unchanged'"); }, /ci-required must run the shared gate/],
    ['gate unchanged mode widened', v => { v.jobs['ci-required'].steps[1].env.UNCHANGED_INPUT = 'true'; }, /ci-required must run the shared gate/],
    ['edits cancel full runs', v => { v.concurrency.group = "validate-${{ github.event.pull_request.number || github.run_id }}"; }, /cancel only superseded runs/],
    ['always-on job skipped', v => { delete v.jobs.validate.if; }, /Unsanctioned condition for job validate/],
  ]) {
    const v = structuredClone(validate), c = structuredClone(core), w = structuredClone(called);
    change(v, c, w);
    const issues = checkScopes(v, c, config, w);
    assert.ok(issues.some(issue => pattern.test(issue)), `${label}: ${issues.join('; ')}`);
  }
});

test('input discovery reads every tracked source kind', () => {
  const edges = discoverInputs(new Map([
    ['VirtualMachines/Tests/Reader.swift', 'let url = root.appendingPathComponent("fixtures/shared.json")'],
    ['Dockerfile', 'COPY script/shared.mjs ./script/'],
    ['coordination/package.json', '{"scripts": {"test": "node ../script/shared.mjs"}}'],
    ['crates/runner-client/tests/reader.mjs', 'readFileSync("fixtures/other.json")'],
    ['examples/reader.ts', 'import "../fixtures/third.json"'],
    ['canaveral/web/app.js', 'fetch("fixtures/generated.json")'],
    ...['shared.json', 'other.json', 'third.json', 'generated.json'].map(path => ['fixtures/' + path, '']),
    ['script/shared.mjs', ''],
  ]));
  assert.deepEqual(Object.fromEntries([...edges].map(([target, sources]) => [target, [...sources].sort()])), {
    'fixtures/shared.json': ['VirtualMachines/Tests/Reader.swift'],
    'script/shared.mjs': ['Dockerfile', 'coordination/package.json'],
    'fixtures/other.json': ['crates/runner-client/tests/reader.mjs'],
    'fixtures/third.json': ['examples/reader.ts'],
  });
});

test('a gate without an explicit draft flag applies the full rule', async () => {
  const plan = { validate: Object.fromEntries(requiredJobs.map(id => [id, ['validate', 'workflow-lint'].includes(id)])),
    core: { foundation: false }, checkpoint: { pr: 1 }, fingerprints: {}, unaffected: [] };
  plan.validate.core = false;
  const results = fullResults();
  results.detect.outputs.plan = JSON.stringify(plan);
  results.rust = { result: 'skipped' };
  assert.equal((await runGate({ RESULTS: JSON.stringify(results), DRAFT_FEEDBACK: '' })).status, 1);
  assert.equal((await runGate({ RESULTS: JSON.stringify(fullResults()), DRAFT_FEEDBACK: '' })).status, 0);
});

test('only a pull request draft gate writes its checkpoint', t => {
  const cwd = realpathSync(mkdtempSync(join(tmpdir(), 'canaveral-ci-state-')));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const plan = { validate: Object.fromEntries(requiredJobs.map(id => [id, id !== 'remote-tls-acceptance'])),
    core: { foundation: true }, checkpoint: { pr: 1, head: 'a'.repeat(40) }, fingerprints: {} };
  const results = fullResults();
  results.core.outputs.results = JSON.stringify({ foundation: { result: 'success' } });
  results.detect.outputs.plan = JSON.stringify(plan);
  const gate = event => spawnSync(process.execPath, [join(root, 'script/core/ci-gate.mjs')], {
    cwd, env: { ...process.env, RESULTS: JSON.stringify(results), DRAFT_FEEDBACK: 'true', GITHUB_EVENT_NAME: event } }).status;
  assert.equal(gate('push'), 0);
  assert.throws(() => readFileSync(join(cwd, 'ci-state.json')));
  assert.equal(gate('pull_request'), 0);
  assert.equal(JSON.parse(readFileSync(join(cwd, 'ci-state.json'), 'utf8')).pr, 1);
});

test('every job in the checked-in workflows has inputs in the area map', () => {
  const { validate, core } = workflows;
  const fixed = ['detect', 'ci-required', 'core', 'validate', 'workflow-lint', 'remote-tls-acceptance'];
  for (const id of Object.keys(validate.jobs).filter(id => !fixed.includes(id))) assert.ok(Object.hasOwn(config.jobs, id), id);
  for (const id of Object.keys(core.jobs)) assert.ok(Object.hasOwn(config.jobs, 'core/' + id), 'core/' + id);
  for (const id of ['core/linux-mesh-wire', 'core/apple-helper', 'core/lease-proofs', 'core/lease-witnesses']) {
    const scopes = structuredClone(config);
    delete scopes.jobs[id];
    assert.ok(checkScopes(validate, core, scopes).includes(`Job ${id} has no inputs in script/core/ci-areas.json`), id);
  }
});

test('both Foundation jobs build their own agent before running daemon tests', () => {
  const embedded = 'foundation-embedded';
  assert.deepEqual(config.jobs['core/' + embedded], config.jobs['core/foundation']);
  for (const id of ['foundation', embedded]) {
    const job = workflows.core.jobs[id];
    assert.equal(job.needs, undefined);
    const build = job.steps.findIndex(step => !step.if && step.run?.includes('--bin canaveral-agent-unverified-test'));
    const tests = job.steps.findIndex(step => !step.if && step.run?.includes(
      id === embedded ? 'cargo test -p canaverald --features embedded-dashboard --locked' : 'cargo test -p canaverald --locked'));
    assert.ok(build >= 0 && build < tests, id);
    if (id === embedded) {
      assert.match(job.steps[tests].env?.CANAVERAL_DASHBOARD_DIST ?? job.env?.CANAVERAL_DASHBOARD_DIST ?? '', /crates\/canaverald\/tests\/fixtures\/dashboard$/);
    }
  }
});

test('core jobs from main run only when their own inputs change', () => {
  const { validate, core } = workflows;
  const cargo = new Map([
    ['crates/canaveral-vm/', new Set(['vm'])],
    ['crates/canaveral-mesh/', new Set(['mesh'])],
    ['crates/canaveral-supervisor/', new Set(['supervisor'])],
    ['crates/canaveral-capability/', new Set(['capability'])],
  ]);
  const selectedCore = paths => {
    const plan = planJobs(classify(paths, cargo), validate, core);
    assert.equal(plan.full, false, paths.join());
    return Object.keys(plan.core).filter(id => plan.core[id]).sort();
  };
  assert.deepEqual(selectedCore(['crates/canaveral-vm/src/lib.rs']), ['apple-helper', 'linux-capabilities', 'vm-driver', 'vm-firecracker', 'vm-linux']);
  assert.deepEqual(selectedCore(['script/core/build-firecracker-fixture.sh']), ['apple-helper', 'linux-capabilities', 'vm-driver', 'vm-firecracker', 'vm-linux']);
  assert.deepEqual(selectedCore(['crates/canaveral-capability/src/lib.rs']), ['capability-agent', 'capability-windows', 'foundation', 'foundation-embedded', 'installer', 'linux-capabilities', 'mcp']);
  assert.deepEqual(selectedCore(['crates/canaveral-mesh/src/relay.rs']), ['linux-capabilities', 'linux-mesh-wire', 'macos-mesh-wire', 'mesh-control']);
  assert.deepEqual(selectedCore(['script/test_mesh_linux.sh']), ['linux-capabilities', 'linux-mesh-wire', 'macos-mesh-wire', 'mesh-control']);
  assert.deepEqual(selectedCore(['script/core/linux-mesh-fixture.test.mjs']), ['linux-capabilities', 'linux-mesh-wire', 'macos-mesh-wire', 'mesh-control']);
  assert.deepEqual(selectedCore(['crates/canaveral-supervisor/src/lib.rs']), ['host-supervisor', 'linux-capabilities']);
  assert.deepEqual(selectedCore(['VirtualMachines/Sources/CanaveralVMHelper/Wire.swift']), ['apple-helper']);
  assert.deepEqual(selectedCore(['models/lease/RaftLease.tla']), ['lease-mutations', 'lease-projection', 'lease-proofs', 'lease-witnesses']);
  assert.deepEqual(selectedCore(['dashboard/src/app.tsx']), []);
  const webJobs = ['foundation-browser', 'foundation-web', 'foundation-web-portable'];
  assert.deepEqual(selectedCore(['sdk/typescript/src/client.ts']), webJobs);
  assert.deepEqual(selectedCore(['dashboard/foundation/src/App.tsx']), webJobs);
  // Quarantine entries are read by every inventory, including the platform jobs.
  const quarantine = selectedCore(['script/core/quarantine.yaml']);
  for (const id of ['foundation', 'vm-driver', 'vm-linux', 'mesh-control', 'linux-mesh-wire', 'apple-helper']) assert.ok(quarantine.includes(id), id);
  // The macOS mesh wire job runs for mesh changes.
  assert.deepEqual(config.jobs['core/macos-mesh-wire'], ['mesh']);
  const plan = planJobs(classify(['script/test_mesh_macos.sh'], cargo), validate, core);
  assert.equal(plan.core['macos-mesh-wire'], true);
  assert.equal(plan.core['vm-driver'], false);
});

test('a red core job from main stays selected on a later unrelated draft push', () => {
  const { validate, core } = workflows;
  const later = planJobs(classify(['dashboard/src/app.tsx'], new Map()), validate, core);
  assert.equal(later.core['linux-mesh-wire'], false);
  const carried = carryJobs(later, { pending: ['core/linux-mesh-wire'], passed: {} });
  assert.equal(carried.core['linux-mesh-wire'], true);
  assert.equal(carried.validate.core, true);
  assert.deepEqual(carried.carried, ['core/linux-mesh-wire']);
  const results = Object.fromEntries(Object.entries(carried.validate).map(([id, selected]) =>
    [id, { result: selected ? 'success' : 'skipped', outputs: { completed: 'true', 'core-coverage': 'true' } }]));
  // Unselected jobs carry an input proof, as planDraft records for unaffected jobs.
  const unaffected = [...Object.keys(carried.validate).filter(id => !carried.validate[id]),
    ...Object.keys(carried.core).filter(id => !carried.core[id]).map(id => 'core/' + id)];
  const fingerprints = Object.fromEntries(unaffected.map(id => [id, 'a'.repeat(64)]));
  const plan = { ...carried, unaffected, fingerprints, checkpoint: { pr: 1 } };
  results.detect = { result: 'success', outputs: { plan: JSON.stringify(plan) } };
  const report = jobs => {
    results.core.outputs.results = JSON.stringify(Object.fromEntries(Object.entries(carried.core).map(([id, selected]) =>
      [id, { result: selected ? jobs[id] ?? 'success' : 'skipped' }])));
    return gateErrors(results, false, { requireCheckpoint: true });
  };
  assert.deepEqual(report({}), []);
  for (const result of ['failure', 'cancelled', 'skipped']) {
    assert.deepEqual(report({ 'linux-mesh-wire': result }), [`core/linux-mesh-wire did not succeed (${result}).`], result);
  }
});

// A ready pull request runs every required job except the ready-scoped ones
// its merge tree leaves unchanged against the tested base.
const readyEvent = (base, head, extra = {}) => ({ action: 'synchronize', pull_request: {
  number: 7, draft: false, labels: [], base: { sha: base, ref: 'main', repo: { full_name: 'owner/repo' } },
  head: { sha: head, repo: { full_name: 'owner/repo' } }, ...extra,
} });
const omittedFlags = plan => [...Object.keys(plan.validate).filter(id => id !== 'remote-tls-acceptance' && !plan.validate[id]),
  ...Object.keys(plan.core).filter(id => !plan.core[id]).map(id => 'core/' + id)].sort();

function readyResults(plan) {
  const results = fullResults();
  for (const id of Object.keys(plan.validate)) if (results[id] && !plan.validate[id] && id !== 'remote-tls-acceptance') results[id] = { result: 'skipped', outputs: {} };
  results.core.outputs.results = JSON.stringify(Object.fromEntries(requiredCoreJobs.map(id => [id, { result: plan.core[id] === false ? 'skipped' : 'success' }])));
  results.detect.outputs.plan = JSON.stringify(plan);
  return results;
}

test('a ready pull request omits only ready-scoped jobs that its merge tree leaves unchanged', t => {
  const { cwd, git, commit } = repo(t);
  const files = {
    '.github/workflows/validate.yaml': 'jobs: {}',
    'models/lease/Spec.tla': 'old',
    'dashboard/src/feature.txt': 'old',
    'tools/browser-image/feature.txt': 'old',
  };
  const base = commit(files);
  const merged = (changes, parents = []) => {
    const head = commit({ ...files, ...changes }, base, ...parents);
    const tree = commit({ ...files, ...changes }, base, head);
    git(['update-ref', 'HEAD', tree]);
    return { head, tree };
  };
  const ready = (changes, { event = {}, payload = {}, options = {} } = {}) => {
    const { head, tree } = merged(changes);
    return { plan: planReady(cwd, { ...readyEvent(base, head, event), ...payload }, workflows.validate, workflows.core, { sha: tree, ...options }), head, tree };
  };

  // Unrelated input: every ready-scoped job whose areas are untouched is omitted.
  const unrelated = ready({ 'dashboard/src/feature.txt': 'new' });
  assert.equal(unrelated.plan.full, false, unrelated.plan.reason);
  assert.deepEqual(unrelated.plan.omitted.toSorted(), readyScoped.filter(id => id !== 'container-images').sort());
  assert.deepEqual(omittedFlags(unrelated.plan), unrelated.plan.omitted.toSorted());
  assert.deepEqual(unrelated.plan.ready, { base, head: unrelated.head, tree: unrelated.tree });
  for (const key of ['reused', 'carried', 'fingerprints', 'checkpoint', 'unaffected']) assert.equal(Object.hasOwn(unrelated.plan, key), false, key);
  assert.equal(unrelated.plan.validate.rust, true);
  assert.equal(unrelated.plan.validate['remote-tls-acceptance'], false);
  assert.equal(unrelated.plan.core.foundation, true);
  assert.deepEqual(gateErrors(readyResults(unrelated.plan), false, { full: true, ready: { sha: unrelated.tree } }), []);

  const readme = ready({ 'dashboard/README.md': 'A documented class: bg-rose-900' }).plan;
  assert.equal(readme.full, false, readme.reason);
  assert.equal(readme.validate['container-images'], true);
  assert.ok(readme.omitted.includes('browser-vm-image'));

  // Changed input: a lease model edit keeps the TLC suites, a browser image
  // edit keeps the browser image.
  const lease = ready({ 'models/lease/Spec.tla': 'new' }).plan;
  assert.deepEqual(lease.omitted.toSorted(), ['browser-vm-image', 'container-images', 'native-compile']);
  for (const id of ['lease-proofs', 'lease-projection', 'lease-mutations', 'lease-witnesses']) assert.equal(lease.core[id], true, id);
  assert.equal(ready({ 'tools/browser-image/feature.txt': 'new' }).plan.validate['browser-vm-image'], true);

  // Fail closed: unknown inputs, workflow and CI policy changes, the full
  // label, forks, reruns and an unverified merge checkout run every job.
  const everything = plan => {
    assert.equal(plan.full, true, plan.reason);
    assert.deepEqual(plan.omitted, []);
    assert.deepEqual(omittedFlags(plan), []);
  };
  everything(ready({ 'unexpected.bin': 'new' }).plan);
  const retargeted = ready({ 'dashboard/src/feature.txt': 'new' }, {
    payload: { action: 'edited', changes: { base: { ref: { from: 'old-base' } } } },
  }).plan;
  everything(retargeted);
  assert.equal(retargeted.reason, 'base retargeted');
  everything(ready({ '.github/workflows/validate.yaml': 'jobs: { changed: {} }' }).plan);
  everything(ready({ 'script/core/ci-areas.json': '{}' }).plan);
  everything(ready({ 'script/core/ci-gate.mjs': '' }).plan);
  everything(ready({ 'dashboard/src/feature.txt': 'new' }, { event: { labels: [{ name: 'ci:full' }] } }).plan);
  everything(ready({ 'dashboard/src/feature.txt': 'new' }, { event: { head: { sha: 'x', repo: { full_name: 'fork/repo' } } } }).plan);
  everything(ready({ 'dashboard/src/feature.txt': 'new' }, { options: { attempt: 2 } }).plan);
  everything(ready({ 'dashboard/src/feature.txt': 'new' }, { options: { sha: 'f'.repeat(40) } }).plan);
  const { head, tree } = merged({ 'dashboard/src/feature.txt': 'new' });
  everything(planReady(cwd, readyEvent(base, 'e'.repeat(40)), workflows.validate, workflows.core, { sha: tree }));
  // The scope is the merge commit against its first parent, even when the
  // event reports an older base, as GitHub does after remaking the merge.
  const stale = planReady(cwd, readyEvent('e'.repeat(40), head), workflows.validate, workflows.core, { sha: tree });
  assert.equal(stale.full, false);
  assert.deepEqual(stale.ready, { base, head, tree });
  // A checkout that is not a two-parent merge commit runs everything.
  git(['update-ref', 'HEAD', head]);
  everything(planReady(cwd, readyEvent(base, head), workflows.validate, workflows.core, { sha: head }));
});

test('the ready gate accepts only planned ready-scoped omissions for the tested merge commit', () => {
  const sha = 'a'.repeat(40);
  const plan = {
    validate: Object.fromEntries(requiredJobs.map(id => [id, !['native-compile', 'rust', 'remote-tls-acceptance'].includes(id)])),
    core: Object.fromEntries(requiredCoreJobs.map(id => [id, !['lease-proofs', 'foundation'].includes(id)])),
    omitted: ['native-compile', 'rust', 'core/lease-proofs', 'core/foundation'],
    ready: { base: 'b'.repeat(40), head: 'c'.repeat(40), tree: sha },
  };
  // Only jobs on the ready-scoped list can be omitted, whatever the plan says.
  assert.deepEqual(readyOmissions(plan, sha), ['native-compile', 'core/lease-proofs']);
  assert.deepEqual(readyOmissions(plan, 'd'.repeat(40)), []);
  assert.deepEqual(readyOmissions({ ...plan, checkpoint: { pr: 7 } }, sha), []);
  assert.deepEqual(readyOmissions({ ...plan, omitted: undefined }, sha), []);
  assert.deepEqual(readyOmissions({ ...plan, validate: { ...plan.validate, 'native-compile': true } }, sha), ['core/lease-proofs']);

  const results = fullResults();
  results.detect.outputs.plan = JSON.stringify(plan);
  results['native-compile'] = { result: 'skipped', outputs: {} };
  const core = jobs => { results.core.outputs.results = JSON.stringify(Object.fromEntries(requiredCoreJobs.map(id => [id, { result: jobs[id] ?? 'success' }]))); };
  core({ 'lease-proofs': 'skipped' });
  assert.deepEqual(gateErrors(results, false, { full: true, ready: { sha } }), []);
  // Push, merge group, nightly and release runs pass no ready commit: nothing may be omitted.
  assert.deepEqual(gateErrors(results, false, { full: true }),
    ['native-compile did not succeed (skipped).', 'core/lease-proofs did not succeed (skipped).']);
  assert.deepEqual(gateErrors(results, false, { full: true, ready: { sha: 'd'.repeat(40) } }),
    ['native-compile did not succeed (skipped).', 'core/lease-proofs did not succeed (skipped).']);
  // A job outside the ready-scoped list, or one a draft proof claims, still has to run.
  core({ 'lease-proofs': 'skipped', foundation: 'skipped' });
  assert.deepEqual(gateErrors(results, false, { full: true, ready: { sha } }), ['core/foundation did not succeed (skipped).']);
  core({ 'lease-proofs': 'skipped', 'foundation-embedded': 'skipped' });
  assert.deepEqual(gateErrors(results, false, { full: true, ready: { sha } }), ['core/foundation-embedded did not succeed (skipped).']);
  core({ 'lease-proofs': 'skipped' });
  results.rust = { result: 'skipped', outputs: {} };
  results.detect.outputs.plan = JSON.stringify({ ...plan, reused: { rust: 'a'.repeat(64) }, unaffected: ['rust'], fingerprints: { rust: 'a'.repeat(64) } });
  assert.deepEqual(gateErrors(results, false, { full: true, ready: { sha } }), ['rust did not succeed (skipped).']);
  results.rust = { result: 'success', outputs: {} };
  // An omitted job that ran anyway must still succeed.
  results['native-compile'] = { result: 'failure', outputs: {} };
  assert.deepEqual(gateErrors(results, false, { full: true, ready: { sha } }), ['native-compile did not succeed (failure).']);
});

test('ready-scoped jobs follow the plan on pull requests and always run on full events', () => {
  const { validate } = workflows;
  const plan = {
    validate: Object.fromEntries(requiredJobs.map(id => [id, !['native-compile', 'rust'].includes(id)])),
    core: { foundation: true, 'lease-proofs': false },
  };
  const context = (event_name, draft, action = 'synchronize') => ({
    github: { event_name, event: { action, pull_request: event_name === 'pull_request' ? { number: 7, draft } : undefined } },
    needs: { detect: { outputs: { plan: event_name === 'pull_request' ? JSON.stringify(plan) : '' } } },
  });
  const runs = (id, ctx) => !!evaluate(validate.jobs[id].if, ctx);
  for (const id of readyScoped.filter(id => !id.startsWith('core/'))) {
    assert.equal(validate.jobs[id].if, condition(id), id);
    assert.equal(runs(id, context('pull_request', false)), plan.validate[id], `ready ${id}`);
    assert.equal(runs(id, context('pull_request', true)), plan.validate[id], `draft ${id}`);
    for (const event of ['push', 'merge_group', 'workflow_dispatch']) assert.equal(runs(id, context(event)), true, `${event} ${id}`);
  }
  // Other scoped jobs ignore the plan on ready pull requests.
  assert.equal(runs('rust', context('pull_request', false)), true);
  assert.equal(runs('rust', context('pull_request', true)), false);
  // The core caller passes the plan's flags on drafts and ready pull requests only.
  assert.equal(validate.jobs.core.with.jobs, coreJobsInput);
  assert.equal(render(coreJobsInput, context('push')), '');
  assert.equal(render(coreJobsInput, context('merge_group')), '');
  for (const draft of [false, true]) assert.deepEqual(JSON.parse(render(coreJobsInput, context('pull_request', draft))), plan.core);
  for (const id of readyScoped.filter(id => id.startsWith('core/'))) {
    assert.equal(workflows.core.jobs[id.slice(5)].if, condition(id), id);
  }
});

test('ready-scoped jobs read only inputs inside their areas', () => {
  const { validate, core } = workflows;
  const tracked = execFileSync('git', ['ls-files', '-z'], { cwd: root, encoding: 'utf8' }).split('\0').filter(Boolean);
  const files = new Set(tracked);
  for (const id of readyScoped) {
    assert.ok(Object.hasOwn(config.jobs, id), id);
    assert.ok(id.startsWith('core/') ? core.jobs[id.slice(5)] : validate.jobs[id], id);
  }
  // A changed file selects the job, or makes the whole plan full. A README or
  // a docs page selects the jobs of the files that name it, like any document.
  const selects = (id, path, { allowDocument = true } = {}) => {
    if (allowDocument && (/(^|\/)README(?:\.[^/]+)?$/i.test(path) || /^docs\/.*\.md$/i.test(path))) return true;
    const plan = planJobs(classify([path], new Map()), validate, core);
    return plan.full || (id.startsWith('core/') ? plan.core[id.slice(5)] : plan.validate[id]) === true;
  };
  const named = text => text.split(/[\s"'=;|&()]+/).flatMap(word => {
    const path = word.replace(/^\.\//, '').replace(/\/$/, '');
    if (files.has(path)) return [path];
    return path.length > 1 && path !== '.' && tracked.some(file => file.startsWith(path + '/')) ? tracked.filter(file => file.startsWith(path + '/')) : [];
  });
  // Steps an operator requests on a dispatch never run on a pull request.
  const dispatchOnly = step => /workflow_dispatch|verify_guest/.test(String(step.if ?? ''));
  const called = calledWorkflows(validate);
  for (const id of readyScoped) {
    const job = id.startsWith('core/') ? core.jobs[id.slice(5)] : validate.jobs[id];
    const inner = job.uses ? Object.values(called[job.uses.split('/').at(-1)].jobs) : [job];
    const steps = inner.flatMap(item => item.steps ?? []).filter(step => typeof step.run === 'string' && !dispatchOnly(step));
    assert.ok(steps.length, id);
    for (const step of steps) for (const path of named(step.run)) assert.ok(selects(id, path), `${id} reads ${path}`);
  }
  // container-images builds the orchestrator and dashboard targets: every
  // file those stages copy from the context selects the job.
  const stages = new Map();
  let current;
  for (const line of readFileSync(join(root, 'Dockerfile'), 'utf8').split('\n')) {
    const from = /^FROM\s+(\S+)(?:\s+AS\s+(\S+))?/i.exec(line);
    if (from) { current = { name: from[2], parents: [from[1]], copies: [] }; stages.set(current.name, current); continue; }
    const copy = /^COPY\s+(.*)$/i.exec(line);
    if (!copy) continue;
    const words = copy[1].split(/\s+/);
    const source = words.find(word => word.startsWith('--from='));
    if (source) current.parents.push(source.slice('--from='.length));
    else current.copies.push(...words.filter(word => !word.startsWith('--')).slice(0, -1));
  }
  const built = [...validate.jobs['container-images'].steps.find(step => /docker buildx build/.test(step.run ?? '')).run
    .matchAll(/for target in ([\w\s-]+); do/g)][0][1].trim().split(/\s+/);
  assert.deepEqual(built, ['orchestrator', 'dashboard']);
  const reached = new Set(), pending = [...built];
  while (pending.length) {
    const stage = stages.get(pending.pop());
    if (!stage || reached.has(stage.name)) continue;
    reached.add(stage.name);
    pending.push(...stage.parents);
  }
  assert.deepEqual([...reached].sort(), ['base', 'dashboard', 'node-build', 'orchestrator']);
  const copied = [...reached].flatMap(name => stages.get(name).copies).flatMap(source => named(source));
  assert.ok(copied.includes('qualification/promotions.json'));
  for (const path of ['Dockerfile', '.dockerignore', ...copied]) assert.ok(selects('container-images', path, { allowDocument: false }), `container-images reads ${path}`);
  // The lease suites run only check.sh, which works inside models/lease/ and
  // verifies the pinned upstream source archive before building TLC.
  const check = readFileSync(join(root, 'models/lease/check.sh'), 'utf8');
  assert.match(check, /^cd "\$\(dirname "\$0"\)"$/m);
  assert.doesNotMatch(check, /\.\.\//);
  assert.match(check, /^revision=[0-9a-f]{40}$/m);
  assert.match(check, /^source_sha=[0-9a-f]{64}$/m);
  for (const id of readyScoped.filter(id => id.startsWith('core/lease-'))) {
    const steps = core.jobs[id.slice(5)].steps;
    const runs = steps.filter(step => step.run);
    assert.equal(runs.length, 2, id);
    assert.equal(runs[0].id, 'tlc', id);
    assert.match(runs[0].run, /models\/lease\/check\.sh tlc-revision/, id);
    assert.equal(runs[1].run, `models/lease/check.sh ${id.slice('core/lease-'.length)}`, id);
    const cache = steps.find(step => step.uses?.startsWith('actions/cache@'));
    assert.match(cache?.with.key, /steps\.tlc\.outputs\.revision/, id);
    assert.match(cache?.with.key, /hashFiles\('models\/lease\/check\.sh'\)/, id);
  }
});
