import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { parse } from 'yaml';
import { checkScopes } from './check-coverage.mjs';
import { discoverInputs, repositoryInputs, undeclaredInputs } from './ci-discovery.mjs';
import { requiredJobs, shards } from './ci-gate.mjs';
import { carryJobs, chooseMode, fingerprintJobs } from './ci-history.mjs';
import { classify, classifyCheckout, comparisonAncestry, condition, config, coreJobsInput, diffPaths, draftFeedback, rustAreas } from './ci-plan.mjs';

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

test('Git planner follows document readers, changed coverage rows and action pins', t => {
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
  assert.equal(compare({ '.github/workflows/coordination-shard.yaml': files['.github/workflows/coordination-shard.yaml'].replace(/a{40}/, 'b'.repeat(40)) }).reason,
    'action or toolchain pin changed');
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
  const event = { action: 'synchronize', before, after: branch, pull_request: { draft: true, base: { sha: base, ref: 'main' }, head: { sha: branch } } };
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
  assert.match(gate.name, /draft == true && 'ci-draft' \|\| 'ci-required'/);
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
  results.core.outputs.results = JSON.stringify({ foundation: { result: 'success' }, 'linux-capabilities': { result: 'success' } });
  results.validate.outputs['core-coverage'] = 'true';
  for (const shard of shards) results[shard].outputs.completed = 'true';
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
