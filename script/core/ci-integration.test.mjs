import assert from 'node:assert/strict';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { createServer } from 'node:http';
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { parse } from 'yaml';
import { calledWorkflows, checkScopes } from './check-coverage.mjs';
import { discoverInputs, repositoryInputs, undeclaredInputs } from './ci-discovery.mjs';
import { gateErrors, proofJobs, requiredCoreJobs, requiredJobs, shards } from './ci-gate.mjs';
import { carryJobs, chooseMode, fingerprintJobs } from './ci-history.mjs';
import { activeEvent, classify, classifyCheckout, comparisonAncestry, condition, config, coreJobsInput, diffPaths, draftFeedback, gateName, planDraft, planJobs, rustAreas } from './ci-plan.mjs';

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
  assert.equal(detector.steps.find(step => step.id === 'scope').if, draftFeedback + " && github.event.action != 'ready_for_review'");
  const selected = detector.steps.find(step => step.with?.path === 'ci-selected.json');
  const final = gate.steps.find(step => step.with?.path === 'ci-state.json');
  assert.match(selected.uses, /^actions\/upload-artifact@/);
  assert.match(final.uses, /^actions\/upload-artifact@/);
  assert.equal(selected.if, detector.steps.find(step => step.id === 'scope').if);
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

test('ready and merge-group events select full validation regardless of a draft proof', () => {
  const before = 'a'.repeat(40), after = 'b'.repeat(40);
  const pr = { draft: false, base: { sha: before, ref: 'main' }, head: { sha: after } };
  const prior = { head: before, base: before, branch: 'main', passed: { rust: 'a'.repeat(64) } };
  for (const [type, event] of [['pull_request', { action: 'ready_for_review', pull_request: pr }],
    ['merge_group', { action: 'checks_requested' }]]) {
    assert.equal(chooseMode(type, event, prior, () => true).mode, 'full');
  }
  assert.equal(workflows.validate.jobs.detect.steps.find(step => step.id === 'scope').if,
    draftFeedback + " && github.event.action != 'ready_for_review'");
});

const fullResults = () => {
  const results = Object.fromEntries(['detect', ...requiredJobs].map(id => [id, { result: 'success', outputs: {} }]));
  results.core.outputs.results = JSON.stringify(Object.fromEntries(requiredCoreJobs.map(id => [id, { result: 'success' }])));
  results.validate.outputs['core-coverage'] = 'true';
  for (const id of proofJobs) results[id].outputs.completed = 'true';
  results['remote-tls-acceptance'].result = 'skipped';
  return results;
};
function runGate(env) {
  return new Promise((done, fail) => {
    const child = spawn(process.execPath, ['script/core/ci-gate.mjs'], { cwd: root, env: { ...process.env, ...env }, stdio: ['ignore', 'pipe', 'pipe'] });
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
    const path = request.url.replace('/repos/owner/repo/', '');
    const body = path === `commits/${tested.merge}` ? { parents: [{ sha: tested.base }, { sha: tested.head }] }
      : path === 'pulls/7' ? { base: { ref: live.ref }, head: { sha: live.head } }
        : path === `git/ref/heads/${live.ref}` ? { object: { sha: live.base } } : undefined;
    response.writeHead(body ? live.status : 404, { 'content-type': 'application/json' });
    response.end(JSON.stringify(body ?? {}));
  });
  await new Promise(ready => server.listen(0, '127.0.0.1', ready));
  t.after(() => server.close());
  const env = {
    RESULTS: JSON.stringify(fullResults()), DRAFT_FEEDBACK: 'false', BASE_CHECK: 'true', PR_NUMBER: '7', GATE_TOKEN: 'fixture',
    GITHUB_API_URL: `http://127.0.0.1:${server.address().port}`, GITHUB_REPOSITORY: 'owner/repo', GITHUB_SHA: tested.merge, GITHUB_BASE_REF: 'main',
  };
  assert.equal((await runGate(env)).status, 0);
  live.base = '9'.repeat(40);
  const moved = await runGate(env);
  assert.equal(moved.status, 1);
  assert.match(moved.output, /Base branch main moved/);
  assert.doesNotMatch(moved.output, /fixture|127\.0\.0\.1/);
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
    if (['true', 'false', 'null'].includes(token)) return () => JSON.parse(token);
    if (tokens[index] === '(') {
      assert.ok(['format', 'fromJSON'].includes(token));
      index++;
      const args = [];
      while (tokens[index] !== ')') { args.push(or()); if (tokens[index] === ',') index++; }
      index++;
      if (token === 'fromJSON') return () => JSON.parse(args[0]());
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

test('unchanged-input events neither cancel nor satisfy the full run', async () => {
  const { validate } = workflows;
  const pr = (draft, action, extra = {}) => ({ github: { event_name: 'pull_request', run_id: '99',
    event: { action, pull_request: { number: 7, draft }, ...extra } } });
  for (const [label, context, active, gate] of [
    ['push', { github: { event_name: 'push', run_id: '99', event: {} } }, true, 'ci-required'],
    ['merge group', { github: { event_name: 'merge_group', run_id: '99', event: { action: 'checks_requested' } } }, true, 'ci-required'],
    ['ready push', pr(false, 'synchronize'), true, 'ci-required'],
    ['ready for review', pr(false, 'ready_for_review'), true, 'ci-required'],
    ['ready base change', pr(false, 'edited', { changes: { base: { ref: { from: 'old' } } } }), true, 'ci-required'],
    ['ready title edit', pr(false, 'edited', { changes: { title: { from: 'old' } } }), false, 'ci-unchanged'],
    ['ready body edit', pr(false, 'edited', { changes: { body: { from: 'old' } } }), false, 'ci-unchanged'],
    ['ready label', pr(false, 'labeled', { label: { name: 'documentation' } }), false, 'ci-unchanged'],
    ['ready full label', pr(false, 'labeled', { label: { name: 'ci:full' } }), true, 'ci-required'],
    ['draft label', pr(true, 'labeled', { label: { name: 'documentation' } }), true, 'ci-draft'],
    ['draft full label', pr(true, 'labeled', { label: { name: 'ci:full' } }), true, 'ci-draft'],
    ['draft edit', pr(true, 'edited', { changes: { title: { from: 'old' } } }), true, 'ci-draft'],
  ]) {
    assert.equal(!!evaluate(activeEvent, context), active, label);
    assert.equal(render(validate.jobs['ci-required'].name, context), gate, label);
    assert.equal(render(validate.jobs['ci-required'].steps[1].env.UNCHANGED_INPUT, context), !active, label);
    const group = render(validate.concurrency.group, context);
    assert.equal(group, context.github.event_name === 'pull_request' ? `validate-7-${active ? 'run' : 'unchanged'}` : 'validate-99', label);
    if (context.github.event.pull_request?.draft) continue;
    for (const [id, job] of Object.entries(validate.jobs)) {
      if (['detect', 'ci-required', 'remote-tls-acceptance'].includes(id)) continue;
      assert.equal(!!evaluate(job.if, context), active, `${label}: ${id}`);
    }
  }
  const results = Object.fromEntries(['detect', ...requiredJobs].map(id => [id, { result: 'skipped' }]));
  results.detect = { result: 'success', outputs: {} };
  const unchanged = await runGate({ RESULTS: JSON.stringify(results), DRAFT_FEEDBACK: 'false', UNCHANGED_INPUT: 'true', BASE_CHECK: 'true' });
  assert.equal(unchanged.status, 0);
  assert.match(unchanged.output, /No validation input changed/);
  assert.equal((await runGate({ RESULTS: JSON.stringify(results), DRAFT_FEEDBACK: 'false', UNCHANGED_INPUT: 'false' })).status, 1);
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

test('core jobs from main run only when their own inputs change', () => {
  const { validate, core } = workflows;
  const cargo = new Map([
    ['crates/canaveral-vm/', new Set(['vm'])],
    ['crates/canaveral-mesh/', new Set(['mesh'])],
    ['crates/canaveral-supervisor/', new Set(['supervisor'])],
  ]);
  const selectedCore = paths => {
    const plan = planJobs(classify(paths, cargo), validate, core);
    assert.equal(plan.full, false, paths.join());
    return Object.keys(plan.core).filter(id => plan.core[id]).sort();
  };
  assert.deepEqual(selectedCore(['crates/canaveral-vm/src/lib.rs']), ['apple-helper', 'linux-capabilities', 'vm-driver', 'vm-linux']);
  assert.deepEqual(selectedCore(['crates/canaveral-mesh/src/relay.rs']), ['linux-capabilities', 'linux-mesh-wire', 'macos-mesh-wire', 'mesh-control']);
  assert.deepEqual(selectedCore(['script/test_mesh_linux.sh']), ['linux-capabilities', 'linux-mesh-wire', 'macos-mesh-wire', 'mesh-control']);
  assert.deepEqual(selectedCore(['script/core/linux-mesh-fixture.test.mjs']), ['linux-capabilities', 'linux-mesh-wire', 'macos-mesh-wire', 'mesh-control']);
  assert.deepEqual(selectedCore(['crates/canaveral-supervisor/src/lib.rs']), ['host-supervisor', 'linux-capabilities']);
  assert.deepEqual(selectedCore(['VirtualMachines/Sources/CanaveralVMHelper/Wire.swift']), ['apple-helper']);
  assert.deepEqual(selectedCore(['models/lease/RaftLease.tla']), ['lease-mutations', 'lease-projection', 'lease-proofs', 'lease-witnesses']);
  assert.deepEqual(selectedCore(['dashboard/src/app.tsx']), []);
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
