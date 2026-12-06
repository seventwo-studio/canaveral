import assert from 'node:assert/strict';
import test from 'node:test';
import { changedCoverageJobs, changedLockPackages, changedMembers, packageKey, workflowJobs, workflowPins, workflowPinsChanged } from './ci-inputs.mjs';
import { classify, diffPaths, lockAreas, planJobs, rustAreas } from './ci-plan.mjs';

const cwd = '/repo';
const packageAt = (name, source = null) => ({ id: name, name, version: '1', source, manifest_path: `/repo/crates/${name}/Cargo.toml` });

test('Cargo selection follows transitive, target-specific and development dependencies', () => {
  const packages = ['daemon', 'transport', 'test-helper', 'unrelated'].map(name => packageAt(name));
  const graph = {
    packages,
    workspace_members: packages.map(pkg => pkg.id),
    resolve: { nodes: [
      { id: 'daemon', dependencies: ['transport'] },
      { id: 'transport', dependencies: ['test-helper'] },
      { id: 'test-helper', dependencies: [] },
      { id: 'unrelated', dependencies: [] },
    ] },
  };
  const select = { core: { packages: ['daemon'] } };
  const depends = () => rustAreas(graph, cwd, select);
  assert.deepEqual([...depends().get('crates/test-helper/')], ['core']);
  assert.deepEqual([...depends().get('crates/unrelated/')], []);
  graph.resolve.nodes[2].dependencies.push('unrelated');
  assert.deepEqual([...depends().get('crates/unrelated/')], ['core']);
});

const cargo = new Map([
  ['crates/canaveral-domain/', new Set(['foundation', 'images'])],
  ['crates/runner-client/', new Set(['rust', 'runner', 'models', 'satellite', 'images'])],
]);
for (const [label, paths, enabled, full, inputs] of [
  ['docs', ['docs/core/testing.md', 'crates/canaveral-domain/README.md'], [], false],
  ['test-read docs', ['docs/events.md'], ['typescript'], false, new Map([['docs/events.md', ['coordination/test/error-catalogue.test.ts']]])],
  ['core dependency', ['crates/canaveral-domain/src/lib.rs'], ['foundation', 'core', 'images'], false],
  ['runner dependency', ['crates/runner-client/src/lib.rs'], ['rust', 'runner', 'models', 'satellite', 'images'], false],
  ['dashboard', ['dashboard/src/app.tsx'], ['dashboard'], false],
  ['migration fixtures', ['fixtures/migration/model-job.json'], ['typescript', 'rust'], false],
  ['unknown input', ['new-input'], [], true],
  ['unknown crate', ['crates/who-knows/src/lib.rs'], [], true],
  ['toolchain', ['rust-toolchain.toml'], [], true],
  ['mapping', ['script/core/ci-plan.mjs'], [], true],
  ['validate workflow', ['.github/workflows/validate.yaml'], [], true],
  ['full event or failed comparison', null, [], true],
]) test(label, () => {
  const result = classify(paths, cargo, inputs);
  assert.equal(result.full, full);
  const selected = Object.keys(result.areas).filter(area => result.areas[area]);
  assert.deepEqual(selected.sort(), (full ? Object.keys(result.areas) : enabled).sort());
});

test('invalid ref input cannot become a Git option', () => {
  assert.throws(() => diffPaths(cwd, '--output=other', 'a'.repeat(40)), /commit IDs/);
});

test('an unscoped job in a merging core branch always runs', () => {
  const validate = { jobs: { detect: {}, validate: {}, core: {}, 'ci-required': {}, 'browser-vm-image': {}, 'remote-tls-acceptance': {} } };
  const core = { jobs: { foundation: {}, follower: {} } };
  const plan = planJobs(classify(['docs/core/testing.md'], cargo), validate, core);
  assert.deepEqual(plan.core, { foundation: false, follower: true });
  assert.equal(plan.validate.core, true);
  assert.equal(plan.validate.validate, true);
  assert.equal(plan.validate['remote-tls-acceptance'], false);
  assert.equal(planJobs(classify(null, cargo), validate, core, { tls: true }).validate['remote-tls-acceptance'], true);
});

test('Cargo.lock updates reach Rust roots and leave other job families alone', () => {
  const entry = (name, version) => `[[package]]\nname = "${name}"\nversion = "${version}"\n`;
  const changed = changedLockPackages(entry('old', '1') + entry('dep', '1'), entry('dep', '2') + entry('added', '1'));
  assert.deepEqual([...changed].sort(), [packageKey('added', '1'), packageKey('dep', '1'), packageKey('dep', '2'), packageKey('old', '1')]);
  const graph = (name) => ({
    packages: ['canaveral-mobile-native', 'canaverald', name].map(name => packageAt(name)),
    workspace_members: ['canaveral-mobile-native', 'canaverald'],
    resolve: { nodes: [
      { id: 'canaveral-mobile-native', dependencies: [name] },
      { id: 'canaverald', dependencies: [name] },
      { id: name, dependencies: [] },
    ] },
  });
  assert.deepEqual([...lockAreas(new Set([packageKey('old', '1')]), graph('added'), graph('old'))].sort(), ['foundation', 'rust']);
});

test('membership-only edits are distinct from Cargo profile edits', () => {
  const before = '[workspace]\nmembers = ["crates/one"]\n[profile.dev]\ndebug = true\n';
  const after = before.replace('"crates/one"', '"crates/one", "crates/two"');
  assert.deepEqual([...changedMembers(before, after)], ['crates/two']);
  assert.equal(changedMembers(before, after.replace('true', 'false')), null);
});

test('coverage data selects jobs from changed capability rows', () => {
  const row = (capability, job, name) => ({ capabilities: [capability], checks: [{ job, tests: [name] }] });
  const a = row('feature:a', 'core/foundation', 'first'), b = row('feature:b', 'validate', 'same');
  const data = rows => JSON.stringify({ coverage: rows });
  const shared = { job: 'core/probe', tests: ['shared'] };
  a.checks.push(shared);
  const updated = row('feature:a', 'core/vm', 'new');
  updated.checks.push(shared);
  assert.deepEqual([...changedCoverageJobs(data([a, b]), data([b, updated]))], ['core/foundation', 'core/vm']);
});

test('reusable workflow edits reach callers and repeated existing pins are unchanged', () => {
  const old = '      - uses: actions/checkout@abc';
  assert.deepEqual(workflowPins([old, old]), workflowPins([old]));
  const candidate = old.replace('abc', 'def');
  assert.notDeepEqual(workflowPins([candidate]), workflowPins([old]));
  const known = new Map([['a.yaml', old], ['b.yaml', candidate + '\n' + old]]);
  assert.ok(workflowPinsChanged(known, new Map(known).set('a.yaml', candidate)));
  assert.equal(workflowPinsChanged(known, new Map(known).set('c.yaml', old)), false);
  const validate = { jobs: { caller: { uses: './.github/workflows/shard.yaml' }, rust: {} } };
  const core = { jobs: { foundation: {}, future: {} } };
  assert.deepEqual(workflowJobs('.github/workflows/shard.yaml', validate, core), ['caller']);
  assert.deepEqual(workflowJobs('.github/workflows/core.yaml', validate, core), ['core/foundation', 'core/future']);
});
