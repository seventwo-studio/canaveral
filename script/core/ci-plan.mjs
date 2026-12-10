import { execFileSync } from 'node:child_process';
import { appendFileSync, readFileSync, realpathSync, writeFileSync } from 'node:fs';
import { dirname, posix, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parse } from 'yaml';
import { mergeInputReaders, repositoryInputs, treeInputs, undeclaredInputs } from './ci-discovery.mjs';
import { jobCheckpoint } from './ci-gate.mjs';
import { carryJobs, chooseMode, fingerprintJobs, readDraftHistory } from './ci-history.mjs';
import { archivedMetadata, changedCoverageJobs, changedLockPackages, changedMembers, coverageCheckerInput, inventoryJobs, packageKey, workflowJobs } from './ci-inputs.mjs';

export const config = JSON.parse(readFileSync(new URL('./ci-areas.json', import.meta.url), 'utf8'));
export const draftFeedback = "github.event_name == 'pull_request' && github.event.pull_request.draft == true";
export const fullValidation = "github.event_name != 'pull_request' || github.event.pull_request.draft != true";
// On a ready pull request, a label other than `ci:full` or a title or body
// edit changes no validation input. That run must not cancel or repeat the
// full run for the same head and base: it has its own concurrency group, skips
// every job and reports `ci-unchanged`, which cannot satisfy the required
// check. A base change (`changes.base`) is an input change and runs in full.
// Adding `ci:full` asks for a full run: on a ready pull request it restarts
// the full run for the head, and on a draft the planner selects every job.
export const activeEvent = "github.event_name != 'pull_request' || github.event.pull_request.draft == true || (github.event.action != 'labeled' || github.event.label.name == 'ci:full') && (github.event.action != 'edited' || github.event.changes.base)";
export const concurrencyGroup = "validate-${{ github.event_name == 'pull_request' && format('{0}-{1}', github.event.pull_request.number, (" + activeEvent + ") && 'run' || 'unchanged') || github.run_id }}";
export const gateName = "${{ github.event_name == 'pull_request' && github.event.pull_request.draft == true && 'ci-draft' || (" + activeEvent + ") && 'ci-required' || 'ci-unchanged' }}";
export const unchangedInput = '${{ !(' + activeEvent + ') }}';
// Only a ready pull request's run can go stale against a moving base branch.
export const baseCheck = "${{ github.event_name == 'pull_request' && github.event.pull_request.draft != true }}";
export const gateEnv = Object.freeze({
  RESULTS: '${{ toJSON(needs) }}',
  DRAFT_FEEDBACK: '${{ ' + draftFeedback + ' }}',
  UNCHANGED_INPUT: unchangedInput,
  BASE_CHECK: baseCheck,
  PR_NUMBER: '${{ github.event.pull_request.number }}',
  GATE_TOKEN: '${{ github.token }}',
});
export const remoteCondition = "github.event_name == 'workflow_dispatch' && inputs.tls_controller_url != ''";
export const coreJobsInput = "${{ github.event_name == 'pull_request' && github.event.pull_request.draft == true && toJSON(fromJSON(needs.detect.outputs.plan).core) || '' }}";
export const coreResultsOutput = '${{ toJSON(jobs) }}';
export const condition = id => id.startsWith('core/')
  ? `inputs.jobs == '' || fromJSON(inputs.jobs)['${id.slice(5)}'] == true`
  : id === 'remote-tls-acceptance' ? remoteCondition
    : ['validate', 'workflow-lint'].includes(id) ? activeEvent
      : `(${activeEvent}) && (${fullValidation} || fromJSON(needs.detect.outputs.plan).validate['${id}'] == true)`;

const root = fileURLToPath(new URL('../../', import.meta.url));
const run = (cwd, cmd, args) => execFileSync(cmd, args, { cwd, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024, timeout: 120_000 });
const matches = (path, entry) => entry.endsWith('/') ? path.startsWith(entry) : path === entry;

function rustDependencies(metadata, selectors, allowMissing = false) {
  const members = new Set(metadata.workspace_members);
  const nodes = new Map(metadata.resolve.nodes.map(node => [node.id, node.dependencies]));
  const areas = new Map(metadata.packages.map(pkg => [pkg.id, new Set()]));
  for (const [area, selector] of Object.entries(selectors)) {
    const roots = metadata.packages.filter(pkg => members.has(pkg.id) &&
      (!selector.binsOnly || pkg.targets.some(target => target.kind.includes('bin'))) &&
      (selector.workspaceExcept ? !selector.workspaceExcept.includes(pkg.name)
        : selector.packages.includes(pkg.name) || selector.prefixes?.some(prefix => pkg.name.startsWith(prefix))));
    for (const name of allowMissing || selector.optional ? [] : selector.packages ?? []) {
      if (!roots.some(pkg => pkg.name === name)) throw Error(`Missing Cargo root ${name} for ${area}`);
    }
    const pending = roots.map(pkg => pkg.id);
    const visited = new Set();
    while (pending.length) {
      const id = pending.pop();
      if (visited.has(id)) continue;
      visited.add(id);
      if (areas.has(id)) areas.get(id).add(area);
      if (!nodes.has(id)) throw Error(`Missing dependency node for ${id}`);
      pending.push(...nodes.get(id));
    }
  }
  return areas;
}

export function rustAreas(metadata, cwd, selectors = config.cargo, allowMissing = false) {
  const dependencies = rustDependencies(metadata, selectors, allowMissing);
  return new Map(metadata.packages.filter(pkg => pkg.source === null)
    .map(pkg => [relative(cwd, dirname(pkg.manifest_path)).replaceAll('\\', '/') + '/', dependencies.get(pkg.id)]));
}

const cargoOnly = Object.fromEntries(Object.entries(config.cargo).filter(([area]) => area !== 'images'));

export function lockAreas(packages, ...graphs) {
  const areas = new Set();
  for (const metadata of graphs) {
    const dependencies = rustDependencies(metadata, cargoOnly, true);
    for (const pkg of metadata.packages) {
      if (packages.has(packageKey(pkg.name, pkg.version, pkg.source))) for (const area of dependencies.get(pkg.id)) areas.add(area);
    }
  }
  return areas;
}

const harnessPaths = [...config.paths['lease-model'], ...config.paths.lab];
const markdown = path => (/^docs\/.*\.md$/i.test(path) || /(^|\/)README(?:\.[^/]+)?$/i.test(path))
  && !harnessPaths.some(entry => matches(path, entry));

const workflowFile = path => /^\.github\/workflows\/[\w.-]+\.ya?ml$/.test(path);
// A workflow that reads a changed input is a reader, not a change: its jobs
// are selected through readerJobs. A changed workflow is a global path.
const refined = path => ['Cargo.lock', 'Cargo.toml', 'script/core/coverage.yaml'].includes(path) || workflowFile(path);
// Any workflow, the planner, the gate, the area map and the coverage checker
// decide what runs or what passes, so a change to one of them runs the full
// suite. Everything under .github/ counts. Package inventories (*.coverage.mjs)
// and the checker's tests select the jobs that run the inventory instead.
export const globalPath = path => path.startsWith('.github/') || path === 'script/core/check-coverage.mjs' ||
  path.startsWith('script/core/') && !coverageCheckerInput(path) && !Object.values(config.paths).flat().some(entry => matches(path, entry)) ||
  /^(?:package(?:-lock)?\.json|rust-toolchain(?:\.toml)?|\.cargo\/.*|\.nvmrc|\.node-version)$/.test(path);

export function classify(paths, cargo, docInputs = new Map()) {
  const areas = Object.fromEntries(Object.keys(config.paths).map(area => [area, false]));
  const full = reason => ({ areas: Object.fromEntries(Object.keys(areas).map(area => [area, true])), full: true, reason });
  if (!paths) return full('full event or unavailable diff');
  function areasFor(path) {
    const found = Object.entries(config.paths).filter(([, entries]) => entries.some(entry => matches(path, entry))).map(([area]) => area);
    if (coverageCheckerInput(path)) found.push('coverage-checker');
    for (const [prefix, rust] of cargo) if (path.startsWith(prefix)) found.push(...rust);
    if (found.length && /^crates\/(?:canaveral-[^/]+|canaverald)\//.test(path)) found.push('core');
    // cargo-deny checks licenses and advisories for the workspace graph.
    if (found.length && /^crates\/[^/]+\/Cargo\.toml$/.test(path)) found.push(...config.workspaceGraph);
    return found;
  }
  for (const path of paths) {
    if (globalPath(path)) return full(`global input ${path}`);
    const inputs = markdown(path) ? docInputs.get(path) ?? [] : [path];
    for (const input of inputs) {
      const found = areasFor(input);
      if (!found.length) return full(`unknown input ${input}`);
      for (const area of found) areas[area] = true;
    }
  }
  return { areas, full: false, reason: 'classified diff' };
}

export function planJobs(scope, validate, core, { browser = false, tls = false } = {}) {
  const jobs = new Set(scope.jobs);
  if (scope.areas['coverage-checker'] && !scope.full) {
    for (const id of inventoryJobs(validate, core)) jobs.add(id);
  }
  const selected = id => {
    const areas = config.jobs[id] ?? config.optionalJobs[id];
    return jobs.has(id) || !areas || areas.some(area => scope.areas[area]);
  };
  const nested = Object.fromEntries(Object.keys(core.jobs).map(id => [id, selected(`core/${id}`)]));
  const top = Object.fromEntries(Object.keys(validate.jobs).filter(id => !['detect', 'ci-required'].includes(id))
    .map(id => [id, selected(id)]));
  top.core = Object.values(nested).some(Boolean);
  top['browser-vm-image'] ||= browser;
  top['remote-tls-acceptance'] = tls;
  return { ...scope, jobs: [...jobs], validate: top, core: nested };
}

export function diffPaths(cwd, base, head, incremental = false) {
  if (!/^[\da-f]{40}$/i.test(base ?? '') || !/^[\da-f]{40}$/i.test(head ?? '')) throw Error('Expected base and head commit IDs');
  const mergeBase = incremental ? base : run(cwd, 'git', ['merge-base', base, head]).trim();
  return run(cwd, 'git', ['diff', '--no-renames', '--name-only', '-z', mergeBase, head, '--']).split('\0').filter(Boolean);
}

const readMetadata = dir => JSON.parse(run(dir, 'cargo', ['metadata', '--locked', '--all-features', '--format-version', '1']));

function readersOf(path, discovery) {
  const paths = new Set([path]);
  for (const input of paths) for (const reader of discovery.get(input) ?? []) paths.add(reader);
  return [...paths];
}

function readerJobs(path, paths, validate, core) {
  const jobs = new Set();
  for (const reader of paths.filter(workflowFile)) {
    const target = reader === '.github/workflows/validate.yaml' ? validate : reader === '.github/workflows/core.yaml' ? core : undefined;
    if (!target) {
      for (const id of workflowJobs(reader, validate, core)) jobs.add(id);
      continue;
    }
    const prefix = target === core ? 'core/' : '';
    for (const [id, job] of Object.entries(target.jobs)) if (JSON.stringify(job).includes(path)) jobs.add(prefix + id);
  }
  return jobs;
}

export function declaredInputJobs(validate, core, cargo, discovery, documentReaders = new Map()) {
  const all = planJobs(classify(null, cargo), validate, core);
  const selected = plan => [...Object.keys(plan.validate).filter(id => id !== 'core' && plan.validate[id]),
    ...Object.keys(plan.core).filter(id => plan.core[id]).map(id => 'core/' + id)];
  const every = selected(all);
  return path => {
    if (workflowFile(path)) return []; // The entire workflow subtree is hashed separately.
    if (['Cargo.lock', 'Cargo.toml'].includes(path)) {
      const scope = classify([], cargo);
      for (const area of Object.keys(config.cargo)) scope.areas[area] = true;
      return selected(planJobs(scope, validate, core));
    }
    const paths = readersOf(path, discovery);
    const docs = new Map([[path, [...paths.slice(1), ...(documentReaders.get(path) ?? [])]]]);
    const scope = classify(paths.filter(input => !workflowFile(input)), cargo, docs);
    scope.jobs = [...readerJobs(path, paths, validate, core)];
    return scope.full ? every : selected(planJobs(scope, validate, core));
  };
}

export function classifyCheckout(cwd, base, head, graphRoot = cwd, {
  incremental = false, validate, core, oldGraph, newGraph, discovery,
} = {}) {
  try {
    const graphDirectory = newGraph?.directory ?? realpathSync(graphRoot);
    const paths = diffPaths(cwd, base, head, incremental);
    discovery ??= repositoryInputs(cwd);
    const missing = undeclaredInputs(discovery, config.sharedInputs);
    if (missing.length) throw Error(missing.join('\n'));
    const global = paths.find(globalPath);
    if (global) return classify([global], new Map());
    const start = incremental ? base : run(cwd, 'git', ['merge-base', base, head]).trim();
    const readAt = (revision, path) => run(cwd, 'git', ['show', `${revision}:${path}`]);
    const docs = paths.filter(markdown);
    const inputDocs = new Map(docs.map(path => {
      const isReadme = /(^|\/)README(?:\.[^/]+)?$/i.test(path);
      // A crate can embed its own README by relative path, as canaveral-store does.
      const needle = isReadme ? path.split('/').at(-1) : path;
      const search = isReadme && path.startsWith('crates/') ? [dirname(path)]
        : ['coordination/test', 'crates', 'fixtures', ':(glob)script/*.mjs', 'tests', 'tools'];
      try {
        const readers = run(cwd, 'git', ['grep', '-n', '-F', '-e', needle, head, '--', ...search])
          .split('\n').flatMap(line => {
            const match = /^[a-f0-9]{40}:([^:]+):[0-9]+:(.*)$/.exec(line);
            return match && !/^\s*(?:\/\/|#\s|\*)/.test(match[2]) ? [match[1]] : [];
          });
        return [path, readers];
      } catch (error) {
        if (error.status === 1) return [path, []];
        throw error;
      }
    }));
    const inputs = paths.flatMap(path => (markdown(path) ? inputDocs.get(path) : [path]).flatMap(input => readersOf(input, discovery)));
    const cargoSource = inputs.some(path => path.startsWith('crates/'));
    let metadata = newGraph?.metadata;
    const graph = () => metadata ??= readMetadata(graphDirectory);
    const cargo = cargoSource ? rustAreas(graph(), graphDirectory) : new Map();
    const scope = classify(inputs.filter(path => !refined(path)), cargo, inputDocs);
    if (scope.full) return scope;
    const jobs = new Set();
    if (validate && core) for (const path of paths) {
      for (const id of readerJobs(path, readersOf(path, discovery), validate, core)) jobs.add(id);
    }
    if (paths.includes('script/core/coverage.yaml')) {
      for (const job of changedCoverageJobs(readAt(start, 'script/core/coverage.yaml'), readAt(head, 'script/core/coverage.yaml'))) jobs.add(job);
    }
    if (paths.includes('Cargo.lock') || paths.includes('Cargo.toml')) {
      // Jobs that read the whole graph (cargo deny) are due on any change to it.
      for (const area of config.workspaceGraph) scope.areas[area] = true;
      try {
        const previous = () => (oldGraph ??= archivedMetadata(cwd, start, readMetadata));
        if (paths.includes('Cargo.lock')) {
          const before = readAt(start, 'Cargo.lock'), after = readAt(head, 'Cargo.lock');
          const format = text => /^version = (\d+)$/m.exec(text)?.[1];
          const affected = format(before) === format(after)
            ? lockAreas(changedLockPackages(before, after), graph(), previous().metadata)
            : new Set(Object.keys(cargoOnly));
          for (const area of affected) scope.areas[area] = true;
        }
        if (paths.includes('Cargo.toml')) {
          const members = changedMembers(readAt(start, 'Cargo.toml'), readAt(head, 'Cargo.toml'));
          if (!members || [...members].some(member => /[*?\[]/.test(member))) {
            for (const area of Object.keys(cargoOnly)) scope.areas[area] = true;
          } else if (members.size) {
            const old = previous();
            const mappings = [rustAreas(graph(), graphDirectory), rustAreas(old.metadata, old.directory, config.cargo, true)];
            for (const member of members) {
              const key = member.replace(/^\.\//, '').replace(/\/$/, '') + '/';
              if (!mappings.some(mapping => mapping.has(key))) throw Error(`unresolved workspace member ${member}`);
              for (const mapping of mappings) for (const area of mapping.get(key) ?? []) scope.areas[area] = true;
            }
          }
        }
      } catch (error) {
        console.error(`Cargo scope unavailable, selecting all Rust jobs: ${error.message}`);
        for (const area of Object.keys(cargoOnly)) scope.areas[area] = true;
        scope.reason = 'Cargo graph unavailable, all Rust jobs selected';
      }
    }
    return { ...scope, jobs: [...jobs], documentReaders: inputDocs };
  } catch (error) {
    console.error(`Scope unavailable, running the full required suite: ${error.message}`);
    return classify(null, new Map());
  }
}

export function comparisonAncestry(cwd, base) {
  const ancestor = (before, after) => {
    if (![before, after].every(sha => /^[\da-f]{40}$/i.test(sha ?? ''))) return false;
    try {
      run(cwd, 'git', ['merge-base', '--is-ancestor', before, after]);
      return true;
    } catch { return false; }
  };
  const advancedBase = (before, after) => {
    try {
      return run(cwd, 'git', ['merge-base', base, after])
        !== run(cwd, 'git', ['merge-base', base, before]);
    } catch { return true; }
  };
  return { ancestor, advancedBase };
}

export function planDraft(cwd, base, tree, validate, core, options = {}) {
  const { prior, uncertain = false, full = false, oldGraph } = options;
  const all = () => carryJobs(planJobs(classify(null, new Map()), validate, core), undefined, true);
  try {
    const discovery = options.discovery ?? mergeInputReaders(treeInputs(cwd, base), treeInputs(cwd, tree));
    const newGraph = options.newGraph ?? { directory: realpathSync(cwd), metadata: readMetadata(cwd) };
    const cargo = rustAreas(newGraph.metadata, newGraph.directory);
    const scope = full ? classify(null, cargo) : classifyCheckout(cwd, base, tree, cwd, {
      incremental: true, validate, core, oldGraph, newGraph, discovery,
    });
    const selected = planJobs(scope, validate, core);
    selected.always = ['validate', 'workflow-lint', ...Object.entries(core.jobs)
      .filter(([, job]) => !job.if).map(([id]) => 'core/' + id)];
    const inputs = declaredInputJobs(validate, core, cargo, discovery, scope.documentReaders);
    const fingerprints = fingerprintJobs(cwd, base, selected, inputs, tree);
    delete selected.documentReaders;
    return carryJobs(selected, prior, uncertain || scope.full, fingerprints);
  } catch (error) {
    console.error('Draft input proofs unavailable, running every job:', error.message);
    return all();
  }
}

// A job is selected by its areas, so every file its commands read must fall
// in one of them. Commands that read a whole workspace or a glob of files are
// checked here: Cargo commands without a package list, cargo-deny, Cargo
// package lists and `node --test` globs, including root npm scripts and the
// RUN lines of a Dockerfile that a job builds. Jobs that run on every event
// need no area.
//
// A script a job runs can start Cargo itself, as
// fixtures/migration/verify_lease_guard.mjs does for one crate's tests. With
// `read`, the check follows every tracked script a job runs by path (`node
// <file>`, `node --test <files or globs>`, `bash <file>`, `./<file>.sh`),
// resolved against the step's working directory, and checks the Cargo
// commands inside it: shell lines in a shell script (following the scripts
// those run in turn), and in a JavaScript or TypeScript file each
// `name('cargo', [...])` call whose arguments are string literals and each
// string literal that starts with `cargo `. A followed script that calls a
// function with Cargo as its program any other way is reported, because the
// packages it reads cannot be checked. The coverage checker is not followed: the registry check proves that each
// Cargo command its inventory runs is a step of the same job.
const unfollowed = new Set(['script/core/check-coverage.mjs']);
const scriptFile = /\.(?:mjs|cjs|js|ts|mts|sh)$/;
const shellFile = /\.sh$/;

export function commandScopeIssues(commands, { scopes = config, always = [], tracked = [], scripts = {}, read } = {}) {
  const issues = [];
  const files = new Set(tracked);
  const selectors = id => (scopes.jobs?.[id] ?? scopes.optionalJobs?.[id] ?? []).map(area => [area, scopes.cargo?.[area]]);
  const covers = (selector, name) => selector && !selector.binsOnly && (selector.workspaceExcept
    ? !selector.workspaceExcept.includes(name)
    : selector.packages?.includes(name) || selector.prefixes?.some(prefix => name.startsWith(prefix)));
  const glob = pattern => new RegExp('^' + pattern.split('*').map(part => part.replace(/[.+?^${}()|[\]\\]/g, '\\$&')).join('[^/]*') + '$');
  const join = (cwd, path) => cwd === undefined ? undefined : posix.normalize(posix.join(cwd, path.replace(/^\.\//, '')));
  for (const [id, runs] of Object.entries(commands)) {
    if (always.includes(id)) continue;
    const areas = selectors(id);
    const followed = new Set();
    const report = (message, via) => issues.push(via ? `${message} (through ${via})` : message);
    function cargo(tokens, via) {
      const args = tokens.filter(token => !token.startsWith('+'));
      const command = args.find(token => !token.startsWith('-'));
      const values = flag => args.flatMap((token, index) => token === flag ? [args[index + 1]]
        : token.startsWith(flag + '=') ? [token.slice(flag.length + 1)] : []);
      const packages = [...values('-p'), ...values('--package')];
      const excluded = values('--exclude');
      if (command === 'deny') {
        if (!areas.some(([area]) => scopes.workspaceGraph?.includes(area))) {
          report(`Job ${id} runs cargo deny over the workspace graph but has no area in workspaceGraph`, via);
        }
      } else if (args.includes('--workspace') || args.includes('--all') || !packages.length) {
        // Without a package list, Cargo reads every workspace member.
        const wide = areas.some(([, selector]) => selector?.workspaceExcept?.every(name => excluded.includes(name))
          && (!selector.binsOnly || command !== 'fmt' && args.includes('--bins')));
        if (!wide) report(`Job ${id} runs workspace-wide \`cargo ${command}\` but no area covers every workspace member it reads`, via);
      } else {
        for (const name of packages) {
          if (!areas.some(([, selector]) => covers(selector, name))) {
            report(`Job ${id} runs \`cargo ${command}\` on ${name} outside its areas`, via);
          }
        }
      }
    }
    function follow(path) {
      if (!read || unfollowed.has(path) || followed.has(path) || !files.has(path)) return;
      followed.add(path);
      const text = read(path);
      if (shellFile.test(path)) return shell(text.replace(/^\s*#.*$/gm, ''), path);
      const literal = /^\s*(['"])((?:(?!\1)[^\\\n])*)\1\s*$/;
      let readable = 0;
      for (const [, , list] of text.matchAll(/[\w$.]\s*\(\s*(['"`])cargo\1\s*,\s*\[([^\]]*)\]/g)) {
        const args = list.split(',').map(item => item.trim()).filter(Boolean).map(item => literal.exec(item)?.[2]);
        if (args.some(arg => arg === undefined)) continue;
        readable++;
        cargo(args, path);
      }
      for (const [, , line] of text.matchAll(/(['"`])(cargo\s[^'"`$\n]*)\1/g)) shell(line, path);
      if ((text.match(/[\w$.]\s*\(\s*(['"`])cargo\1/g) ?? []).length > readable || /`cargo\s[^`]*\$\{/.test(text)) {
        report(`Job ${id} runs ${path}, which starts Cargo with arguments the scope check cannot read`);
      }
    }
    // The scripts of the npm package in a directory: the root's from `scripts`,
    // another package's from its tracked package.json when files can be read.
    const packageScripts = directory => directory === '.' ? scripts
      : read && files.has(directory + '/package.json') ? JSON.parse(read(directory + '/package.json')).scripts ?? {} : {};
    const expanded = new Set();
    function shell(text, via) {
      let cwd = '.';
      const segments = text.replace(/\$\(|`/g, '\n').split(/\n|&&|\|\||;|\|/).map(part => part.trim().replace(/^RUN\s+/, ''));
      for (const part of segments) {
        const tokens = part.split(/\s+/).filter(Boolean);
        if (tokens[0] === 'cd') {
          // A directory the check cannot read stops it from resolving relative scripts.
          cwd = tokens.length === 2 && /^[\w./-]+$/.test(tokens[1]) ? join(cwd, tokens[1]) : undefined;
          continue;
        }
        const start = tokens.findIndex(token => !/^\w+=/.test(token));
        const program = tokens[start];
        const operands = tokens.slice(start + 1).filter(token => !token.startsWith('-'));
        if (program === 'cargo') {
          cargo(tokens.slice(start + 1), via);
          continue;
        }
        if (program === 'npm') {
          // `npm run <name>` and `npm test` run a script of the package in the
          // working directory, or of the one `--prefix` names wherever it stands.
          const prefix = tokens.flatMap((token, index) => token === '--prefix' ? [tokens[index + 1]]
            : token.startsWith('--prefix=') ? [token.slice(9)] : [])[0];
          const run = tokens.indexOf('run', start);
          const name = run > 0 ? tokens[run + 1] : operands.find(token => token !== prefix) === 'test' ? 'test' : undefined;
          const directory = prefix === undefined ? cwd : join(cwd, prefix);
          if (!name || directory === undefined) continue;
          const body = packageScripts(directory)[name];
          const key = directory + ':' + name;
          if (typeof body !== 'string' || expanded.has(key)) continue;
          expanded.add(key);
          const rest = tokens.slice((run > 0 ? run + 2 : start + 2)).filter((token, index, list) => token !== '--prefix'
            && list[index - 1] !== '--prefix' && !token.startsWith('--prefix=')).join(' ');
          shell(`cd ${directory}\n${body} ${rest}`, via);
          continue;
        }
        const test = program === 'node' && tokens.includes('--test');
        const targets = test ? operands : ['node', 'bash', 'sh'].includes(program) ? operands.slice(0, 1)
          : program?.includes('/') ? [program] : [];
        for (const pattern of targets.filter(token => scriptFile.test(token) && !token.includes('$'))) {
          const path = join(cwd, pattern);
          if (path === undefined) continue;
          const matches = pattern.includes('*') ? [...files].filter(file => glob(path).test(file)) : [path];
          for (const file of matches) {
            if (pattern.includes('*') && test) {
              const scope = classify([file], new Map());
              if (!scope.full && !areas.some(([area]) => scope.areas[area])) {
                report(`Job ${id} runs ${file} through ${pattern} but no area of the job contains it`, via);
              }
            }
            follow(file);
          }
        }
      }
    }
    for (const text of runs) shell(text);
  }
  return issues;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const readWorkflow = name => parse(readFileSync(resolve(root, '.github/workflows', name), 'utf8'));
  const [base, head] = process.argv.slice(2);
  const event = process.env.GITHUB_EVENT_PATH ? JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, 'utf8')) : {};
  const validate = readWorkflow('validate.yaml'), core = readWorkflow('core.yaml');
  const pr = event.pull_request;
  const repository = process.env.GITHUB_REPOSITORY, runId = Number(process.env.GITHUB_RUN_ID), attempt = Number(process.env.GITHUB_RUN_ATTEMPT ?? 1);
  const { prior, uncertain: historyUncertain } = pr?.draft === true && !base && !head
    ? await readDraftHistory({ pr, repository, run: runId, token: process.env.CI_HISTORY_TOKEN, api: process.env.GITHUB_API_URL }, event)
    : { uncertain: false };
  const { ancestor, advancedBase } = comparisonAncestry(root, pr?.base?.sha);
  const selection = base || head ? { mode: 'whole PR', why: 'explicit comparison' }
    : chooseMode(process.env.GITHUB_EVENT_NAME, event, prior, ancestor, attempt, advancedBase);
  const isDraftRun = pr?.draft === true && !base && !head;
  let plan;
  if (isDraftRun) {
    let commit = 'HEAD';
    let matchesEvent = false;
    try {
      const [sha, parentBase, parentHead] = run(root, 'git', ['rev-list', '--parents', '-n', '1', 'HEAD']).trim().split(' ');
      commit = sha;
      matchesEvent = sha === process.env.GITHUB_SHA && parentBase === pr.base.sha && parentHead === pr.head.sha;
    } catch {
      console.error('Cannot verify the draft merge checkout, running every job.');
    }
    const compatible = selection.mode === 'incremental';
    plan = matchesEvent ? planDraft(root, pr.base.sha, commit, validate, core, {
      prior: compatible ? prior : undefined,
      uncertain: historyUncertain || (!!prior && !compatible),
      full: selection.mode === 'full',
    }) : carryJobs(planJobs(classify(null, new Map()), validate, core), undefined, true);
  } else {
    plan = planJobs(selection.mode === 'full' ? classify(null, new Map())
      : classifyCheckout(root, base, head, root, { validate, core }), validate, core, {
      browser: process.env.BROWSER_REQUESTED === 'true', tls: process.env.TLS_REQUESTED === 'true',
    });
  }
  delete plan.documentReaders;
  Object.assign(plan, selection);
  if (isDraftRun) plan.checkpoint = { repository, pr: pr.number, run: runId, attempt, base: pr.base.sha, branch: pr.base.ref, head: pr.head.sha };
  const result = JSON.stringify(plan);
  if (plan.checkpoint) {
    const selected = jobCheckpoint({ detect: { result: 'success', outputs: { plan: result } } });
    writeFileSync('ci-selected.json', JSON.stringify(selected));
  }
  if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, `plan=${result}\n`);
  if (process.env.GITHUB_STEP_SUMMARY) {
    const jobs = (flags, prefix = '') => Object.entries(flags).filter(([, ready]) => ready).map(([id]) => prefix + id);
    const selected = [...jobs(plan.validate).filter(id => id !== 'core'), ...jobs(plan.core, 'core/')];
    const reason = plan.reason.replace(/[\r\n`<>]/g, ' ');
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, [
      '## CI selection', '',
      `- Mode: **${selection.mode}** (${selection.why})`,
      `- Scope: ${plan.full ? 'full suite; ' : ''}${reason}`,
      `- Reused matching job proofs: ${Object.keys(plan.reused ?? {}).length}`,
      `- Changed areas: ${Object.keys(plan.areas).filter(area => plan.areas[area]).join(', ') || 'none'}`,
      `- Workflow or coverage jobs: ${plan.jobs?.join(', ') || 'none'}`,
      `- Selected: detect, ${selected.join(', ')}, ${isDraftRun ? 'ci-draft' : 'ci-required'}`,
      `- Carried forward: ${plan.carried?.join(', ') || 'none'}${historyUncertain ? ' (history could not establish prior results)' : ''}`, '',
    ].join('\n'));
  }
  console.log(result);
}
