import assert from 'node:assert/strict';
import test from 'node:test';
import { changedCoverageJobs, changedLockPackages, changedMembers, packageKey, workflowJobs } from './ci-inputs.mjs';
import { jobCommands } from './check-coverage.mjs';
import { classify, commandScopeIssues, declaredInputJobs, diffPaths, lexShell, lockAreas, planJobs, processCalls, rustAreas } from './ci-plan.mjs';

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

test('served dashboard assets select the controller shard and enter its fingerprint inputs', () => {
  const validate = { jobs: { 'typescript-parallel-1': {}, 'typescript-parallel-2': {} } };
  const core = { jobs: {} };
  const path = 'canaveral/web/index.html';
  const scope = classify([path], cargo);
  const plan = planJobs(scope, validate, core);
  assert.equal(scope.full, false);
  assert.equal(plan.validate['typescript-parallel-1'], true);
  assert.equal(plan.validate['typescript-parallel-2'], false);
  assert.ok(declaredInputJobs(validate, core, cargo, new Map())(path).includes('typescript-parallel-1'));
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
    'lease-proofs': {}, 'lease-projection': {}, 'lease-mutations': {},
    'lease-witnesses': {}, 'lab-linux': {}, 'lab-macos': {}, foundation: {},
  } };
  for (const [path, enabled] of [
    ['models/lease/proof.cfg', ['lease-proofs', 'lease-projection', 'lease-mutations', 'lease-witnesses']],
    ['script/lab/apple', ['lab-linux', 'lab-macos']],
    ['script/lab/README.md', ['lab-linux', 'lab-macos']],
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
  assert.deepEqual(check({ mesh: ['cargo metadata --locked --format-version 1'] }),
    ['Job mesh runs cargo metadata over the workspace graph but has no area in workspaceGraph']);
  assert.deepEqual(check({ foundation: ['cargo metadata --locked --format-version 1'] }), []);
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
    ['Job mesh runs script/publish_release.test.mjs through script/*.test.mjs but no area of the job contains it (through package.json)']);
  assert.deepEqual(check({ mesh: ['npm --prefix dashboard run test:tools'] }, { tracked, scripts }), []);
});

test('the scope check follows the scripts a job runs into the Cargo commands they start', () => {
  const scopes = {
    paths: { mesh: [], guard: [], tooling: [] },
    cargo: { mesh: { packages: ['canaveral-mesh'] }, guard: { packages: ['canaveral-execution-core'] } },
    jobs: { legacy: ['tooling'], guarded: ['tooling', 'guard'], mesh: ['mesh'] },
  };
  const sources = {
    'fixtures/verify.mjs': "import { spawnSync } from 'node:child_process';\nspawnSync('cargo',['test','-p','canaveral-execution-core','--test','lease_guard'],{});",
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
    assert.deepEqual(check({ legacy: ['node ' + file] }), [`Job legacy starts Cargo with arguments the scope check cannot read (through ${file})`]);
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
  // A directory the check cannot resolve fails closed.
  assert.deepEqual(check({ legacy: ['cd "$(dirname "$0")"\nnode ../fixtures/verify.mjs'] }),
    ['Job legacy runs ../fixtures/verify.mjs from a working directory the scope check cannot resolve']);
  assert.deepEqual(check({ legacy: ['cd "$(dirname "$0")"\nnode ../fixtures/verify.mjs'] }, { always: ['legacy'] }), []);
  // Nested shell code keeps the unresolved directory instead of restarting at the root.
  for (const run of ['cd "$(dirname "$0")"\nbash -c "node fixtures/verify.mjs"', 'cd "$(dirname "$0")"\nbash <<EOF\nnode fixtures/verify.mjs\nEOF']) {
    assert.deepEqual(check({ legacy: [run] }),
      ['Job legacy runs fixtures/verify.mjs from a working directory the scope check cannot resolve'], run);
  }
  // The coverage checker's Cargo commands are proven to be steps of the same job instead.
  assert.deepEqual(check({ mesh: ['node script/core/check-coverage.mjs --job mesh'] }), []);
});

test('the scope check reports what it cannot read unless a checked declaration covers it', () => {
  const scopes = {
    paths: { guard: [], tooling: [], mesh: [] },
    cargo: { mesh: { packages: ['canaveral-mesh'] }, guard: { packages: ['canaveral-execution-core'] } },
    jobs: { legacy: ['tooling'], guarded: ['tooling', 'guard'] },
  };
  const sources = {
    'fixtures/guard.mjs': "import { spawnSync } from 'node:child_process';\nspawnSync('cargo', ['test', '-p', 'canaveral-execution-core']);",
    'fixtures/indirect.mjs': "import { spawnSync } from 'node:child_process';\nconst tool = 'cargo';\nspawnSync(tool, args);",
    'fixtures/passed.mjs': "import { spawnSync } from 'node:child_process';\nexport const run = (execute = spawnSync) => execute(program, args);",
    'fixtures/namespace.mjs': "import * as cp from 'node:child_process';\ncp.execFileSync(process.execPath, ['fixtures/guard.mjs']);",
    'fixtures/required.cjs': "const { execFile: run } = require('child_process');\nrun('bash', ['-c', 'cargo check -p canaveral-execution-core']);",
    'fixtures/promisified.mjs': "import { execFile } from 'node:child_process';\nimport { promisify } from 'node:util';\nconst exec = promisify(execFile);\nawait exec(name, []);",
    'fixtures/beside.mjs': "import { spawnSync } from 'node:child_process';\nimport { fileURLToPath } from 'node:url';\nspawnSync(process.execPath, [fileURLToPath(new URL('./guard.mjs', import.meta.url)), input]);\nspawnSync('/usr/bin/codesign', options);",
    'fixtures/both.mjs': "import { spawnSync } from 'node:child_process';\nspawnSync(tool, []);\nspawnSync('cargo', ['test', '-p', 'canaveral-mesh']);",
  };
  const tracked = Object.keys(sources);
  const check = (commands, options = {}) => commandScopeIssues(commands, { scopes, tracked, read: path => sources[path], ...options });
  const outside = via => `Job legacy runs \`cargo test\` on canaveral-execution-core outside its areas (through ${via})`;
  // The reported cases: an opaque target, and a program held in a variable.
  assert.deepEqual(check({ legacy: ['script=fixtures/guard.mjs\nnode "$script"'] }),
    ['Job legacy runs "$script", which the scope check cannot resolve to a tracked file']);
  assert.deepEqual(check({ legacy: ['node fixtures/indirect.mjs'] }),
    ['Job legacy starts a program the scope check cannot read (through fixtures/indirect.mjs)']);
  assert.deepEqual(check({ legacy: ['node fixtures/passed.mjs'] }),
    ['Job legacy uses spawnSync other than in a direct call, which the scope check cannot read (through fixtures/passed.mjs)']);
  assert.deepEqual(check({ legacy: ['node generated/guard.mjs'] }), ['Job legacy runs generated/guard.mjs, which is not a tracked file']);
  assert.deepEqual(check({ legacy: ['$RUNNER sh -c true'] }), ['Job legacy runs $RUNNER, a program the scope check cannot read']);
  assert.deepEqual(check({ legacy: ['eval "$command"'] }), ['Job legacy runs eval, a program the scope check cannot read']);
  assert.deepEqual(check({ legacy: ['cargo test -p "$crate"'] }), ['Job legacy starts Cargo with arguments the scope check cannot read']);
  // Literal forms are read: namespaces, require, absolute and file-relative paths.
  assert.deepEqual(check({ legacy: ['node fixtures/namespace.mjs'] }), [outside('fixtures/guard.mjs')]);
  assert.deepEqual(check({ legacy: ['node fixtures/required.cjs'] }),
    ['Job legacy runs `cargo check` on canaveral-execution-core outside its areas (through fixtures/required.cjs)']);
  assert.deepEqual(check({ legacy: ['node fixtures/promisified.mjs'] }),
    ['Job legacy starts a program the scope check cannot read (through fixtures/promisified.mjs)']);
  assert.deepEqual(check({ legacy: ['cd fixtures\nnode beside.mjs'] }), [outside('fixtures/guard.mjs')]);
  assert.deepEqual(check({ guarded: ['node fixtures/guard.mjs', 'node -e "require(\'child_process\').execSync(\'true\')"'] }),
    ['Job guarded uses a form of loading child_process, which the scope check cannot read']);
  // A declaration covers the file's unread forms, never its literal ones.
  const declare = (areas, reason = 'Starts a tool chosen at run time.') => ({ ...scopes, opaqueScripts: { 'fixtures/both.mjs': { areas, reason } } });
  assert.deepEqual(check({ guarded: ['node fixtures/both.mjs'] }, { scopes: declare(['tooling']) }),
    ['Job guarded runs `cargo test` on canaveral-mesh outside its areas (through fixtures/both.mjs)']);
  assert.deepEqual(check({ legacy: ['node fixtures/both.mjs'] }, { scopes: declare(['guard']) }), [
    'Job legacy runs fixtures/both.mjs, declared to reach guard, outside its areas',
    'Job legacy runs `cargo test` on canaveral-mesh outside its areas (through fixtures/both.mjs)',
  ]);
  const mesh = { ...scopes, jobs: { mesh: ['mesh'] } };
  assert.deepEqual(check({ mesh: ['node fixtures/both.mjs'] }, { scopes: { ...declare(['mesh']), jobs: mesh.jobs } }), []);
  assert.deepEqual(check({ mesh: ['node fixtures/both.mjs'] }, { scopes: mesh }),
    ['Job mesh starts a program the scope check cannot read (through fixtures/both.mjs)']);
  // Declarations are validated: a tracked file, known areas, a reason, and a use.
  const invalid = { ...scopes, jobs: mesh.jobs, opaqueScripts: {
    'fixtures/both.mjs': { areas: ['mesh'], reason: 'Starts a tool chosen at run time.' },
    'fixtures/missing.mjs': { areas: ['unknown'], reason: ' ' },
    'fixtures/guard.mjs': { areas: ['mesh'], reason: 'Nothing here is opaque.' },
  } };
  assert.deepEqual(check({ mesh: ['node fixtures/both.mjs', 'node fixtures/guard.mjs'] }, { scopes: invalid }).sort(), [
    'Declared opaque script fixtures/guard.mjs covers nothing the scope check cannot read',
    'Declared opaque script fixtures/missing.mjs covers nothing the scope check cannot read',
    'Declared opaque script fixtures/missing.mjs is not a tracked file',
    'Declared opaque script fixtures/missing.mjs must reach a nonempty list of known areas',
    'Declared opaque script fixtures/missing.mjs needs a reason',
    'Job mesh runs `cargo test` on canaveral-execution-core outside its areas (through fixtures/guard.mjs)',
  ]);
});

test('a step\'s working directory reaches the npm scripts and shell scripts it runs', () => {
  const scopes = { paths: { guard: [], tooling: [] }, cargo: { guard: { packages: ['canaveral-execution-core'] } }, jobs: { legacy: ['tooling'] } };
  const sources = {
    'pkg/package.json': JSON.stringify({ scripts: { prebuild: 'bash ../script/outer.sh', build: 'tsc', test: 'node ../fixtures/guard.mjs' } }),
    'fixtures/guard.mjs': "import { spawnSync } from 'node:child_process';\nspawnSync('cargo', ['test', '-p', 'canaveral-execution-core']);",
    'script/outer.sh': 'node ../fixtures/guard.mjs\ncd ..\nbash script/inner.sh\n',
    'script/inner.sh': 'cargo build -p canaveral-execution-core\n',
    'package.json': JSON.stringify({ scripts: { prepare: 'node fixtures/guard.mjs' } }),
  };
  const tracked = Object.keys(sources);
  const commands = (run, directory = 'pkg') => jobCommands({ jobs: { legacy: { steps: [{ 'working-directory': directory, run }] } } }, { jobs: {} }, {});
  const check = run => commandScopeIssues(commands(run), { scopes, tracked, read: path => sources[path], scripts: JSON.parse(sources['package.json']).scripts });
  const guard = via => `Job legacy runs \`cargo test\` on canaveral-execution-core outside its areas (through ${via})`;
  const inner = 'Job legacy runs `cargo build` on canaveral-execution-core outside its areas (through script/inner.sh)';
  // npm runs the package in the step's directory, with its pre and post scripts.
  assert.deepEqual(check('npm test'), [guard('fixtures/guard.mjs')]);
  assert.deepEqual(check('npm run build'), [guard('fixtures/guard.mjs'), inner]);
  // A followed shell script keeps the caller's directory and honours its own cd.
  assert.deepEqual(check('bash ../script/outer.sh'), [guard('fixtures/guard.mjs'), inner]);
  // The same script from another directory is read again there.
  assert.deepEqual(commandScopeIssues({ legacy: ['bash script/outer.sh', 'cd pkg\nbash ../script/outer.sh'] }, { scopes, tracked, read: path => sources[path] }), [
    'Job legacy runs ../fixtures/guard.mjs, outside the repository (through script/outer.sh)',
    'Job legacy runs script/inner.sh, outside the repository (through script/outer.sh)',
    guard('fixtures/guard.mjs'),
    inner,
  ]);
  // Installing runs lifecycle scripts unless they are disabled.
  assert.deepEqual(check('npm --prefix .. ci'), [guard('fixtures/guard.mjs')]);
  assert.deepEqual(check('npm --prefix .. ci --ignore-scripts'), []);
});

test('the shell lexer separates commands from quoting, patterns and here-documents', () => {
  const commands = text => {
    const found = [];
    const walk = tokens => {
      let words = [];
      for (const token of [...tokens, { type: 'op', value: ';' }]) {
        if (token.type === 'word') { words.push(token.value); token.subs.forEach(walk); }
        else if (token.type === 'op') { if (words.length) found.push(words.join(' ')); words = []; }
        else if (token.type === 'heredoc') words.push('<<' + token.doc.delimiter);
        else token.subs?.forEach(walk);
      }
    };
    walk(lexShell(text));
    return found;
  };
  assert.deepEqual(commands('a "b; c" \'d|e\' && f $(g "h)") 2>&1 >/dev/null | i'), ['a b; c d|e', 'g h)', 'f ', 'i']);
  assert.deepEqual(commands('[[ $x =~ ^(a|b)$ ]] || cargo test -p "$(echo x)"'), ['[[', 'echo x', 'cargo test -p ']);
  assert.deepEqual(commands('a\fb\vc'), ['a b c']);
  // CRLF line endings, as a Windows checkout writes them, keep continuations.
  assert.deepEqual(commands('curl -o x \\\r\n  "https://host/$asset"\r\nnext'), ['curl -o x https://host/', 'next']);
  assert.deepEqual(commands('node <<\'JS\'\nrequire("child_process");\nJS\nnext'), ['node <<JS', 'next']);
  const shell = (text, scopes = { paths: { t: [] }, cargo: {}, jobs: { j: ['t'] } }) => commandScopeIssues({ j: [text] }, { scopes, tracked: [], read: () => '' });
  // Case patterns, function headers, arithmetic and lookups run nothing.
  assert.deepEqual(shell('case "$1" in\n  --x|"$y") z ;;\n  *) w ;;\nesac\nf() { :; }\n(( n++ ))\ncommand -v "$tool"'), []);
  // A here-document fed to Node is read as its code.
  assert.deepEqual(shell("node <<'JS'\nrequire('child_process').execSync('cargo test');\nJS"),
    ['Job j uses a form of loading child_process, which the scope check cannot read',
      'Job j runs workspace-wide `cargo test` but no area covers every workspace member it reads']);
  assert.deepEqual(shell('node <<JS\nconsole.log("$HOME")\nJS'), ['Job j runs Node code the scope check cannot read']);
  assert.deepEqual(shell('if cargo test; then :; fi'), ['Job j runs workspace-wide `cargo test` but no area covers every workspace member it reads']);
});

test('child_process calls are found by binding, not by name', () => {
  const names = text => processCalls(text).calls.map(call => call.name);
  assert.deepEqual(names("const m = /x/.exec(s); obj.spawn('git'); const o = { exec: 1 };"), []);
  assert.deepEqual(names("import { spawn as start, type ChildProcess } from 'node:child_process';\nstart('a', []);"), ['spawn']);
  assert.equal(processCalls("import * as cp from 'child_process'; cp.spawn('cargo', ['x']);").calls.length, 1);
  assert.deepEqual(processCalls("export { spawn } from 'node:child_process';").unreadable, ['a re-export of child_process']);
  assert.deepEqual(processCalls("const cp = await import('node:child_process'); run(cp);").unreadable, ['child_process as cp']);
  assert.deepEqual(processCalls("// spawn('cargo', ['test'])\nconst s = 'cargo build';").strings.map(token => token.value), ['cargo build']);
});
