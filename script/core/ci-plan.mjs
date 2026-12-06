import { execFileSync } from 'node:child_process';
import { appendFileSync, readFileSync, realpathSync } from 'node:fs';
import { dirname, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parse } from 'yaml';

export const config = JSON.parse(readFileSync(new URL('./ci-areas.json', import.meta.url), 'utf8'));
export const coreJobsInput = "${{ toJSON(fromJSON(needs.detect.outputs.plan).core) }}";
export const coreResultsOutput = '${{ toJSON(jobs) }}';
export const condition = id => id.startsWith('core/')
  ? `fromJSON(inputs.jobs)['${id.slice(5)}'] == true`
  : `fromJSON(needs.detect.outputs.plan).validate['${id}'] == true`;

const root = fileURLToPath(new URL('../../', import.meta.url));
const run = (cwd, cmd, args) => execFileSync(cmd, args, { cwd, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024, timeout: 120_000 });
const matches = (path, entry) => entry.endsWith('/') ? path.startsWith(entry) : path === entry;

export function rustAreas(metadata, cwd, selectors = config.cargo) {
  const members = new Set(metadata.workspace_members);
  const nodes = new Map(metadata.resolve.nodes.map(node => [node.id, node.dependencies]));
  const paths = new Map(metadata.packages.filter(pkg => pkg.source === null)
    .map(pkg => [pkg.id, relative(cwd, dirname(pkg.manifest_path)).replaceAll('\\', '/') + '/']));
  const areas = new Map([...paths.values()].map(path => [path, new Set()]));
  for (const [area, selector] of Object.entries(selectors)) {
    const roots = metadata.packages.filter(pkg => members.has(pkg.id) &&
      (!selector.binsOnly || pkg.targets.some(target => target.kind.includes('bin'))) &&
      (selector.workspaceExcept ? !selector.workspaceExcept.includes(pkg.name)
        : selector.packages.includes(pkg.name) || selector.prefixes?.some(prefix => pkg.name.startsWith(prefix))));
    for (const name of selector.optional ? [] : selector.packages ?? []) {
      if (!roots.some(pkg => pkg.name === name)) throw Error(`Missing Cargo root ${name} for ${area}`);
    }
    const pending = roots.map(pkg => pkg.id);
    const visited = new Set();
    while (pending.length) {
      const id = pending.pop();
      if (visited.has(id)) continue;
      visited.add(id);
      if (paths.has(id)) areas.get(paths.get(id)).add(area);
      if (!nodes.has(id)) throw Error(`Missing dependency node for ${id}`);
      pending.push(...nodes.get(id));
    }
  }
  return areas;
}

const markdown = path => /^docs\/.*\.md$/i.test(path) || /(^|\/)README(?:\.[^/]+)?$/i.test(path);

const globalPath = path => path.startsWith('.github/') ||
  path.startsWith('script/core/') && !config.paths.foundation.includes(path) ||
  /^(?:Cargo\.(?:toml|lock)|package(?:-lock)?\.json|rust-toolchain(?:\.toml)?|\.cargo\/.*|\.nvmrc|\.node-version)$/.test(path);

export function classify(paths, cargo, docInputs = new Map()) {
  const areas = Object.fromEntries(Object.keys(config.paths).map(area => [area, false]));
  const full = reason => ({ areas: Object.fromEntries(Object.keys(areas).map(area => [area, true])), full: true, reason });
  if (!paths) return full('full event or unavailable diff');
  function areasFor(path) {
    const found = Object.entries(config.paths).filter(([, entries]) => entries.some(entry => matches(path, entry))).map(([area]) => area);
    for (const [prefix, rust] of cargo) if (path.startsWith(prefix)) found.push(...rust);
    if (found.length && /^crates\/(?:canaveral-[^/]+|canaverald)\//.test(path)) found.push('core');
    // cargo-deny checks licenses and advisories for the workspace graph.
    if (found.length && /^crates\/[^/]+\/Cargo\.toml$/.test(path)) found.push('foundation');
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
  const selected = id => !config.jobs[id] || config.jobs[id].some(area => scope.areas[area]);
  const nested = Object.fromEntries(Object.keys(core.jobs).map(id => [id, selected(`core/${id}`)]));
  const top = Object.fromEntries(Object.keys(validate.jobs).filter(id => !['detect', 'ci-required'].includes(id))
    .map(id => [id, selected(id)]));
  top.core = Object.values(nested).some(Boolean);
  top['browser-vm-image'] ||= browser;
  top['remote-tls-acceptance'] = tls;
  return { ...scope, validate: top, core: nested };
}

export function diffPaths(cwd, base, head) {
  if (!/^[\da-f]{40}$/i.test(base ?? '') || !/^[\da-f]{40}$/i.test(head ?? '')) throw Error('Expected base and head commit IDs');
  const mergeBase = run(cwd, 'git', ['merge-base', base, head]).trim();
  return run(cwd, 'git', ['diff', '--no-renames', '--name-only', '-z', mergeBase, head, '--']).split('\0').filter(Boolean);
}

export function classifyCheckout(cwd, base, head, graphRoot = cwd) {
  try {
    const graphDirectory = realpathSync(graphRoot);
    const paths = diffPaths(cwd, base, head);
    const global = paths.find(globalPath);
    if (global) return classify([global], new Map());
    const docs = paths.filter(markdown);
    const inputDocs = new Map(docs.map(path => {
      const isReadme = /(^|\/)README(?:\.[^/]+)?$/i.test(path);
      // A crate can embed its own README by relative path, as canaveral-store does.
      const needle = isReadme ? path.split('/').at(-1) : path;
      const search = isReadme && path.startsWith('crates/') ? [dirname(path)]
        : ['coordination/test', 'crates', 'fixtures', ':(glob)script/*.mjs', 'tests', 'tools'];
      try {
        const readers = run(cwd, 'git', ['grep', '-n', '-F', '-e', needle, '--', ...search])
          .split('\n').flatMap(line => {
            const match = /^([^:]+):[0-9]+:(.*)$/.exec(line);
            return match && !/^\s*(?:\/\/|#\s|\*)/.test(match[2]) ? [match[1]] : [];
          });
        return [path, readers];
      } catch (error) {
        if (error.status === 1) return [path, []];
        throw error;
      }
    }));
    const inputs = paths.flatMap(path => markdown(path) ? inputDocs.get(path) : [path]);
    const cargo = inputs.some(path => path.startsWith('crates/'))
      ? rustAreas(JSON.parse(run(graphDirectory, 'cargo', ['metadata', '--locked', '--all-features', '--format-version', '1'])), graphDirectory) : new Map();
    return classify(paths, cargo, inputDocs);
  } catch (error) {
    console.error(`Scope unavailable, running the full required suite: ${error.message}`);
    return classify(null, new Map());
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const readWorkflow = name => parse(readFileSync(resolve(root, '.github/workflows', name), 'utf8'));
  const [base, head] = process.argv.slice(2);
  const event = process.env.GITHUB_EVENT_PATH ? JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH, 'utf8')) : {};
  const pr = event.pull_request;
  const scope = base || head || (process.env.GITHUB_EVENT_NAME === 'pull_request' && !pr?.labels?.some(label => label.name === 'ci:full'))
    ? classifyCheckout(root, base ?? pr?.base?.sha, head ?? pr?.head?.sha)
    : classify(null, new Map());
  const plan = planJobs(scope, readWorkflow('validate.yaml'), readWorkflow('core.yaml'), {
    browser: process.env.BROWSER_REQUESTED === 'true',
    tls: process.env.TLS_REQUESTED === 'true',
  });
  const result = JSON.stringify(plan);
  if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, `plan=${result}\n`);
  console.log(result);
}
