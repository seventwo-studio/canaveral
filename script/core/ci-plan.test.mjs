import assert from 'node:assert/strict';
import test from 'node:test';
import { classify, diffPaths, planJobs, rustAreas } from './ci-plan.mjs';

const cwd = '/repo';
const packageAt = (name, source = null) => ({ id: name, name, source, manifest_path: `/repo/crates/${name}/Cargo.toml` });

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
  ['root lockfile', ['Cargo.lock'], [], true],
  ['workflow', ['.github/workflows/core.yaml'], [], true],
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
