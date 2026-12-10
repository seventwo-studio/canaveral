import assert from 'node:assert/strict';
import test from 'node:test';
import { changedCoverageJobs, changedLockPackages, changedMembers, packageKey, workflowJobs } from './ci-inputs.mjs';
import { classify, commandScopeIssues, diffPaths, lockAreas, planJobs, rustAreas } from './ci-plan.mjs';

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
  ['planner changes run the full suite', ['script/core/ci-plan.mjs'], [], true],
  ['planner helper changes run the full suite', ['script/core/ci-inputs.mjs'], [], true],
  ['gate source changes run the full suite', ['script/core/ci-gate.mjs'], [], true],
  ['gate tests run the full suite', ['script/core/ci-gate.test.mjs'], [], true],
  ['shared parser dependencies run the full suite', ['script/core/package-lock.json'], [], true],
  ['unknown core tools run the full suite', ['script/core/check-coverage-extra.mjs'], [], true],
  ['validate workflow', ['.github/workflows/validate.yaml'], [], true],
  ['core workflow changes run the full suite', ['.github/workflows/core.yaml'], [], true],
  ['reusable workflow changes run the full suite', ['.github/workflows/coordination-shard.yaml'], [], true],
  ['area map changes run the full suite', ['script/core/ci-areas.json'], [], true],
  ['input discovery changes run the full suite', ['script/core/ci-discovery.mjs'], [], true],
  ['draft history changes run the full suite', ['script/core/ci-history.mjs'], [], true],
  ['code owners run the full suite', ['.github/CODEOWNERS'], [], true],
  ['coverage checker changes run the full suite', ['script/core/check-coverage.mjs'], [], true],
  ['member manifests select the workspace graph jobs', ['crates/canaveral-domain/Cargo.toml'], ['foundation', 'core', 'images'], false],
  ['full event or failed comparison', null, [], true],
]) test(label, () => {
  const result = classify(paths, cargo, inputs);
  assert.equal(result.full, full);
  const selected = Object.keys(result.areas).filter(area => result.areas[area]);
  assert.deepEqual(selected.sort(), (full ? Object.keys(result.areas) : enabled).sort());
});

test('checker helpers and tests select inventory jobs and no product-only jobs', () => {
  const validate = { jobs: {
    validate: { steps: [{ run: 'node --test script/core/check-coverage.test.mjs' },
      { run: "node script/core/check-coverage.mjs\necho checked" }] },
    'legacy-validation': { steps: [{ run: 'node ./script/core/check-coverage.mjs' }] },
    rust: { steps: [{ run: 'echo node script/core/check-coverage.mjs' }] },
    'workflow-lint': {},
  } };
  const core = { jobs: {
    foundation: { steps: [{ run: 'node script/core/check-coverage.mjs --job core/foundation' }] },
    'linux-capabilities': { steps: [{ run: 'bash script/core/check-linux.sh' }] },
  } };
  for (const file of ['check-coverage.test.mjs', 'vm.coverage.mjs', 'linux-mesh.coverage.mjs']) {
    const scope = classify(['script/core/' + file], cargo);
    assert.equal(scope.full, false, file);
    const plan = planJobs(scope, validate, core);
    assert.deepEqual(plan.jobs, ['validate', 'legacy-validation', 'core/foundation'], file);
    assert.deepEqual(plan.core, { foundation: true, 'linux-capabilities': false }, file);
    assert.equal(plan.validate.rust, false, file);
    assert.equal(plan.validate['workflow-lint'], true, file);
  }
  const combined = planJobs(classify(['script/core/vm.coverage.mjs', 'fixtures/migration/model-job.json'], cargo), validate, core);
  assert.equal(combined.validate.rust, true);
});

test('lease models and lab harness select their own core jobs when present', () => {
  const validate = { jobs: { validate: {}, 'model-conformance': {}, rust: {} } };
  const core = { jobs: {
    'lease-protocol-model': {}, 'lease-proofs': {}, 'lease-projection': {}, 'lease-mutations': {},
    'lease-witnesses': {}, lab: {}, foundation: {},
  } };
  for (const [path, enabled] of [
    ['models/lease/proof.cfg', ['lease-protocol-model', 'lease-proofs', 'lease-projection', 'lease-mutations', 'lease-witnesses']],
    ['script/lab/apple', ['lab']],
    ['script/lab/README.md', ['lab']],
  ]) {
    const scope = classify([path], cargo);
    assert.equal(scope.full, false, path);
    const plan = planJobs(scope, validate, core);
    assert.deepEqual(Object.keys(plan.core).filter(id => plan.core[id]), enabled, path);
    assert.equal(plan.validate['model-conformance'], false, path);
    assert.equal(plan.validate.rust, false, path);
  }
});

test('standalone Linux probe and nightly soak scripts are scoped to their workflows', () => {
  const validate = { jobs: { validate: {}, rust: {} } };
  const core = { jobs: { foundation: {}, 'linux-capabilities': {} } };
  for (const [file, area, probe] of [
    ['check-linux.sh', 'linux-capabilities', true],
    ['repeat-tests.sh', 'soak', false],
  ]) {
    const scope = classify(['script/core/' + file], cargo);
    assert.equal(scope.full, false, file);
    assert.equal(scope.areas[area], true, file);
    const plan = planJobs(scope, validate, core);
    assert.deepEqual(plan.core, { foundation: false, 'linux-capabilities': probe }, file);
    assert.equal(plan.validate.rust, false, file);
  }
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
  assert.deepEqual([...lockAreas(new Set([packageKey('old', '1')]), graph('added'), graph('old'))].sort(), ['foundation', 'rust', 'typescript']);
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

test('a workflow reading a changed input maps to its caller jobs', () => {
  const validate = { jobs: { caller: { uses: './.github/workflows/shard.yaml' }, rust: {} } };
  const core = { jobs: { foundation: {}, future: {} } };
  assert.deepEqual(workflowJobs('.github/workflows/shard.yaml', validate, core), ['caller']);
  assert.deepEqual(workflowJobs('.github/workflows/core.yaml', validate, core), ['core/foundation', 'core/future']);
});

test('a job running a workspace-wide or globbed command must have an area that covers what it reads', () => {
  const scopes = {
    paths: { rust: [], mesh: [], foundation: [], images: [], tooling: ['script/tool.mjs'], docs: ['docs/'] },
    cargo: {
      rust: { workspaceExcept: ['canaveral-mesh'] },
      mesh: { packages: ['canaveral-mesh'] },
      foundation: { packages: ['canaveral-domain'] },
      images: { workspaceExcept: [], binsOnly: true },
    },
    workspaceGraph: ['foundation'],
    jobs: { rust: ['rust'], mesh: ['mesh'], foundation: ['foundation'], images: ['images'], tools: ['tooling'] },
  };
  const check = (commands, options = {}) => commandScopeIssues(commands, { scopes, ...options });
  // The reported case: formatting every crate from a job whose area leaves one out.
  assert.deepEqual(check({ rust: ['rustup show\ncargo fmt --all --check'] }),
    ['Job rust runs workspace-wide `cargo fmt` but no area covers every workspace member it reads']);
  assert.deepEqual(check({ rust: ['cargo fmt --all --check'] }, { always: ['rust'] }), []);
  assert.deepEqual(check({ rust: ['cargo clippy --workspace --exclude canaveral-mesh --all-targets -- -D warnings'] }), []);
  assert.equal(check({ rust: ['cargo test --workspace --locked'] }).length, 1);
  assert.equal(check({ rust: ['CARGO_TERM_COLOR=always cargo build --locked'] }).length, 1, 'no package list reads the workspace');
  assert.deepEqual(check({ rust: ['cargo check -p canaveral-store --target x'] }), []);
  assert.deepEqual(check({ mesh: ['cargo test -p canaveral-mesh && cargo test -p canaveral-store'] }),
    ['Job mesh runs `cargo test` on canaveral-store outside its areas']);
  assert.deepEqual(check({ mesh: ['cargo deny --locked check'] }),
    ['Job mesh runs cargo deny over the workspace graph but has no area in workspaceGraph']);
  assert.deepEqual(check({ foundation: ['cargo deny --locked check advisories licenses'] }), []);
  // Binary-only areas cover `--workspace --bins` builds, as the Dockerfile runs, and nothing else.
  assert.deepEqual(check({ images: ['docker buildx build .', 'FROM rust\nRUN cargo build --release --workspace --bins --locked'] }), []);
  assert.equal(check({ images: ['RUN cargo build --release --workspace --locked'] }).length, 1);
  assert.equal(check({ images: ['cargo fmt --all --check'] }).length, 1);
  // Globbed test runners, including root npm scripts, read every file they
  // match. Files are classified with the repository's area map; an
  // unclassified file selects the full suite and needs no area.
  const tracked = ['script/publish_release.test.mjs', 'script/unclassified.test.mjs', 'script/nested/x.test.mjs'];
  const scripts = { 'test:tools': 'node --test script/*.test.mjs' };
  assert.deepEqual(check({ tools: ['npm run test:tools'] }, { tracked, scripts }), []);
  assert.deepEqual(check({ mesh: ['npm run test:tools'] }, { tracked, scripts }),
    ['Job mesh runs script/publish_release.test.mjs through script/*.test.mjs but no area of the job contains it']);
  assert.deepEqual(check({ mesh: ['npm --prefix dashboard run test:tools'] }, { tracked, scripts }), []);
});

test('the scope check follows the scripts a job runs into the Cargo commands they start', () => {
  const scopes = {
    paths: { mesh: [], guard: [], tooling: [] },
    cargo: { mesh: { packages: ['canaveral-mesh'] }, guard: { packages: ['canaveral-execution-core'] } },
    jobs: { legacy: ['tooling'], guarded: ['tooling', 'guard'], mesh: ['mesh'] },
  };
  const sources = {
    'fixtures/verify.mjs': "spawnSync('cargo',['test','-p','canaveral-execution-core','--test','lease_guard'],{});",
    'fixtures/dynamic.mjs': "spawn('cargo', command(args), { stdio: 'inherit' });",
    'fixtures/shell-string.mjs': "execSync('cargo test -p canaveral-execution-core --locked');",
    'fixtures/template.mjs': 'execSync(`cargo test -p ${name}`);',
    'fixtures/asserts.test.mjs': "assert.equal(program, 'cargo');",
    'script/mesh.sh': '#!/bin/sh\n# cargo test -p canaveral-store is only a comment\nartifacts=$(cargo test -p canaveral-mesh --no-run)\nbash script/inner.sh\n',
    'script/inner.sh': 'cargo build -p canaveral-execution-core\n',
    'pkg/package.json': JSON.stringify({ scripts: { build: 'node ../fixtures/verify.mjs', test: 'node ../fixtures/verify.mjs --quick' } }),
    'script/core/check-coverage.mjs': "invoke('cargo', [...command.split(' ')]);",
  };
  const tracked = Object.keys(sources);
  const check = (commands, options = {}) => commandScopeIssues(commands, { scopes, tracked, read: path => sources[path], ...options });
  const outside = via => `Job legacy runs \`cargo test\` on canaveral-execution-core outside its areas (through ${via})`;
  // The reported case: a Node script that tests one crate from a job without that crate's area.
  assert.deepEqual(check({ legacy: ['node fixtures/verify.mjs'] }), [outside('fixtures/verify.mjs')]);
  assert.deepEqual(check({ guarded: ['node fixtures/verify.mjs'] }), []);
  assert.deepEqual(check({ legacy: ['node fixtures/verify.mjs'] }, { read: undefined }), [], 'without sources nothing is followed');
  assert.deepEqual(check({ legacy: ['node fixtures/shell-string.mjs'] }), [outside('fixtures/shell-string.mjs')]);
  for (const file of ['fixtures/dynamic.mjs', 'fixtures/template.mjs']) {
    assert.deepEqual(check({ legacy: ['node ' + file] }), [`Job legacy runs ${file}, which starts Cargo with arguments the scope check cannot read`]);
  }
  // Only a call with Cargo as its program counts, not a test asserting the name.
  assert.deepEqual(check({ legacy: ['node --test fixtures/*.test.mjs'] }), []);
  // Shell scripts are read line by line, including command substitutions and the scripts they run.
  assert.deepEqual(check({ mesh: ['bash script/mesh.sh'] }),
    ['Job mesh runs `cargo build` on canaveral-execution-core outside its areas (through script/inner.sh)']);
  assert.deepEqual(check({ mesh: ['./script/inner.sh'] }),
    ['Job mesh runs `cargo build` on canaveral-execution-core outside its areas (through script/inner.sh)']);
  // Scripts resolve against the step's working directory, and package scripts expand there.
  assert.deepEqual(check({ legacy: ['cd pkg\nnode ../fixtures/verify.mjs'] }), [outside('fixtures/verify.mjs')]);
  for (const run of ['npm --prefix pkg run build', 'npm run build --prefix pkg', 'cd pkg\nnpm run build', 'cd pkg\nnpm test -- --x']) {
    assert.deepEqual(check({ legacy: [run] }), [outside('fixtures/verify.mjs')], run);
  }
  assert.deepEqual(check({ legacy: ['cd "$(dirname "$0")"\nnode ../fixtures/verify.mjs'] }), [], 'an unreadable directory resolves nothing');
  // The coverage checker's Cargo commands are proven to be steps of the same job instead.
  assert.deepEqual(check({ mesh: ['node script/core/check-coverage.mjs --job mesh'] }), []);
});
