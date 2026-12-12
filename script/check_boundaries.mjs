#!/usr/bin/env node
// Enforces the component boundaries in docs/component-boundaries.md.
// Host, controller and SDK code may share code only through coordination/src/protocol.
// Existing crossings are listed in script/boundary-allowlist.json; the list may only shrink.
import { execFileSync } from 'node:child_process';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { dirname, join, relative, resolve, sep } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const SOURCE = join(ROOT, 'coordination', 'src');
const ALLOWLIST = join(ROOT, 'script', 'boundary-allowlist.json');

const SDK_SHIMS = new Set([
  'sdk.ts', 'consumer-client.ts', 'terminal-sdk.ts', 'visual-sdk.ts', 'accessibility-sdk.ts',
  'browser-sdk.ts', 'video-sdk.ts', 'tunnel-sdk.ts', 'linux-transfer-sdk.ts',
  'app-artifact-client.ts',
]);
// canaverald.ts is an entry point (a wrapper around cli.ts), like cli.ts and main.ts: composition roots are not classified.
const HOST_FILES = new Set(['host.ts']);
const HOST_DIRECTORIES = ['host', 'providers', 'host-runtimes', 'guest', 'cold-storage', 'updates'];

/** Which boundary a source path (relative to coordination/src, `/`-separated) belongs to, if any. */
export function zoneOf(path) {
  const [first] = path.split('/');
  if (first === 'protocol') return 'protocol';
  if (first === 'control') return 'controller';
  if (HOST_FILES.has(path) || HOST_DIRECTORIES.includes(first)) return 'host';
  if (first === 'sdk' || SDK_SHIMS.has(path)) return 'sdk';
  return undefined;
}

/** Zones each zone must not import. Unclassified top-level modules are not checked yet. */
export const FORBIDDEN = {
  protocol: ['controller', 'host', 'sdk'],
  controller: ['host', 'sdk'],
  host: ['controller', 'sdk'],
  sdk: ['controller', 'host'],
};

const IMPORT = /(?:\bfrom\s*|\bimport\s*\(\s*|\bimport\s+)(['"])(\.{1,2}\/[^'"]+)\1/g;

/** Relative import specifiers in a TypeScript source text. */
export function importsOf(text) {
  return [...text.matchAll(IMPORT)].map(match => match[2]);
}

function sources(directory) {
  return readdirSync(directory).flatMap(name => {
    const path = join(directory, name);
    if (statSync(path).isDirectory()) return sources(path);
    return /\.tsx?$/.test(name) && !/\.test\.tsx?$/.test(name) ? [path] : [];
  });
}

const posix = path => path.split(sep).join('/');

/** Every import that crosses a forbidden boundary, as `from -> to` source paths. */
/** Every import that crosses a forbidden boundary, as `from -> to` source paths.
 * Imports through unclassified modules are followed, so a zone cannot reach a forbidden zone indirectly;
 * `paths` (when given) receives the module chain for each crossing. */
export function crossings(sourceRoot = SOURCE, paths = new Map()) {
  const graph = new Map();
  for (const file of sources(sourceRoot)) {
    const from = posix(relative(sourceRoot, file));
    graph.set(from, importsOf(readFileSync(file, 'utf8')).map(specifier =>
      posix(relative(sourceRoot, resolve(dirname(file), specifier))).replace(/\.js$/, '.ts')));
  }
  const found = new Set();
  for (const [from, targets] of graph) {
    const fromZone = zoneOf(from);
    if (!fromZone) continue;
    const seen = new Set();
    const visit = (to, chain) => {
      if (seen.has(to)) return;
      seen.add(to);
      const toZone = zoneOf(to);
      if (toZone) {
        if (FORBIDDEN[fromZone].includes(toZone)) {
          const edge = `${from} -> ${to}`;
          found.add(edge);
          if (!paths.has(edge)) paths.set(edge, chain);
        }
        return;
      }
      for (const next of graph.get(to) ?? []) visit(next, [...chain, to]);
    };
    for (const to of targets) visit(to, []);
  }
  return [...found].sort();
}

export function check(found, allowed) {
  const allowedSet = new Set(allowed), foundSet = new Set(found);
  return {
    added: found.filter(edge => !allowedSet.has(edge)),
    stale: allowed.filter(edge => !foundSet.has(edge)),
  };
}

const daemon = 'canaverald';
const client = 'canaveral-cli';
const clientWorkspaceDependencies = new Set(['canaveral-domain']);
const isClient = pkg => pkg.metadata?.canaveral?.component === 'client'
  || /(?:^|[-_])(?:cli|client|mcp|dashboard)(?:$|[-_])/.test(pkg.name);
const httpClients = new Set(['reqwest', 'ureq', 'isahc', 'curl', 'awc', 'tokio-tungstenite']);
const staticAssetCrates = new Set([
  'include_dir', 'rust-embed', 'axum-embed', 'memory-serve',
  'static-files', 'static_files', 'actix-web-static-files',
]);
const localCommands = new Set([
  'Serve', 'Join', 'ControlRequest', 'Install', 'Uninstall', 'SetupCredential',
  'MeshWorker', 'HostExecutor', 'HostExecutorClearNamespace', 'Installer', 'MeshRotateLocal', 'Status',
]);

export function coreDependencyViolations(metadata, sources = []) {
  const members = new Set(metadata.workspace_members);
  const packages = new Map(metadata.packages.map(pkg => [pkg.id, pkg]));
  const graph = new Map(metadata.resolve.nodes.map(node => [node.id, node.deps]));
  const violations = new Set();
  for (const name of [daemon, client]) {
    const pkg = metadata.packages.find(pkg => pkg.name === name && members.has(pkg.id));
    if (!pkg) throw new Error(`Missing core package ${name}`);
    const seen = new Set();
    function visit(id) {
      if (seen.has(id)) return;
      seen.add(id);
      if (id !== pkg.id && members.has(id)) {
        const dependency = packages.get(id);
        const allowed = name === client ? clientWorkspaceDependencies.has(dependency.name) : !isClient(dependency);
        if (!allowed) violations.add(`${name} depends on ${dependency.name}`);
      }
      for (const dependency of graph.get(id)) {
        // Cargo does not include transitive development dependencies in a build.
        if (id === pkg.id || dependency.dep_kinds.some(({ kind }) => kind !== 'dev')) visit(dependency.pkg);
      }
    }
    visit(pkg.id);
    // Inspect direct non-dev declarations. Workspace metadata unifies resolved
    // features across roots and dev targets. It cannot attribute transitive
    // HTTP clients or additive features to API calls versus OCI registry I/O.
    if (name === daemon) {
      for (const dependency of pkg.dependencies) {
        if (dependency.kind === 'dev') continue;
        // Hostname issuance needs an ACME transport. Confine the Hyper client
        // to that adapter and its fixture, keeping API clients out of the daemon.
        if (dependency.name === 'hyper-util' && dependency.features.includes('client-legacy')
          && dependency.features.every(feature => ['client-legacy', 'service', 'tokio'].includes(feature))
          && sources.some(([path]) => path === 'crates/canaverald/src/acme/transport.rs')) {
          for (const [path, source] of sources) {
            if (!/^crates\/canaverald\/src\/acme\/(?:transport|tests)\.rs$/.test(path)
              && /\b(?:hyper_rustls|HttpsConnectorBuilder|client\s*::\s*legacy)\b/.test(source)) {
              violations.add(path + ' uses the ACME HTTP client outside its adapter');
            }
          }
          continue;
        }
        if (httpClients.has(dependency.name)
          || (['hyper', 'hyper-util'].includes(dependency.name)
            && dependency.features.some(feature => feature === 'full' || feature.startsWith('client')))) {
          violations.add(`${daemon} has an HTTP client dependency on ${dependency.name}`);
        }
      }
    }
  }
  return [...violations].sort();
}

export function daemonCommandViolations(source) {
  const operation = /^enum Operation \{\n([\s\S]*?)^\}/m.exec(source);
  if (!operation) throw new Error('Canaverald command declaration is missing');
  const variants = [...operation[1].matchAll(/^    ([A-Z]\w*)[\s(,]/gm)].map(match => match[1]);
  return variants.filter(variant => !localCommands.has(variant))
    .map(variant => `${daemon} declares non-local command ${variant}`);
}

export function daemonAssetViolations(pkg, sourceFiles) {
  const violations = [];
  if (Object.keys(pkg.features).some(feature => /dashboard/i.test(feature))) {
    violations.push(`${daemon} declares a dashboard feature`);
  }
  for (const dep of pkg.dependencies) {
    if (dep.kind !== 'dev' && (staticAssetCrates.has(dep.name)
      || (dep.name === 'tower-http' && dep.features.some(feature => ['fs', 'full'].includes(feature))))) {
      violations.push(`${daemon} depends on ${dep.name} for static assets`);
    }
  }
  const assetPath = /\.(?:html?|js|css)$|(?:^|\/)dashboard(?:\.rs|\/)/i;
  const staticServing = /\b(?:ServeDir|ServeFile|Html|include_dir|CANAVERAL_DASHBOARD_DIST|embedded_digest)\b|text\/html|dashboard\/(?:foundation\/)?dist/;
  const embedsBytes = /\binclude_bytes\s*!/;
  const embedsText = /\binclude_str\s*!\s*\([^;]*?(?:\bOUT_DIR\b|\.(?:html?|js|css|zip|tar|gz|tgz|bz2|xz|zst|br|7z|pak|bundle)")/;
  for (const [file, source] of sourceFiles) {
    if (assetPath.test(file) || staticServing.test(source) || embedsBytes.test(source) || embedsText.test(source)) {
      violations.push(`${file} embeds or serves static assets`);
    }
  }
  return violations;
}

function assetSources(directory) {
  return readdirSync(directory, { withFileTypes: true }).flatMap(entry => {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) return assetSources(path);
    return /\.(?:rs|html?|js|css)$/.test(entry.name) ? [path] : [];
  });
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) {
  const chains = new Map();
  const found = crossings(SOURCE, chains);
  if (process.argv.includes('--write')) {
    const { writeFileSync } = await import('node:fs');
    writeFileSync(ALLOWLIST, `${JSON.stringify(found, null, 2)}\n`);
    console.log(`Wrote ${found.length} allowed crossings.`);
    process.exit(0);
  }
  const { added, stale } = check(found, JSON.parse(readFileSync(ALLOWLIST, 'utf8')));
  for (const edge of added) {
    const via = chains.get(edge) ?? [];
    console.error(`New boundary crossing: ${edge}${via.length ? ` (via ${via.join(' > ')})` : ''}`);
  }
  for (const edge of stale) console.error(`Resolved crossing still allowlisted; remove it: ${edge}`);
  if (added.length || stale.length) {
    console.error('Move shared code into coordination/src/protocol. See docs/component-boundaries.md.');
    process.exit(1);
  }
  let metadata;
  try {
    metadata = JSON.parse(execFileSync('cargo', ['metadata', '--locked', '--format-version', '1'], {
      cwd: ROOT, encoding: 'utf8', maxBuffer: 32 * 1024 * 1024,
    }));
  } catch (error) {
    console.error(error.code === 'ENOENT'
      ? 'Cargo is required to check the core boundary. Add cargo to PATH and rerun.'
      : `Could not read Cargo metadata for the core boundary: ${error.message}`);
    process.exit(1);
  }
  const daemonPackage = metadata.packages.find(pkg => pkg.name === daemon
    && metadata.workspace_members.includes(pkg.id));
  if (!daemonPackage) throw new Error(`Missing core package ${daemon}`);
  const daemonSources = [
    ...assetSources(join(dirname(daemonPackage.manifest_path), 'src')),
    ...daemonPackage.targets.filter(target => target.kind.includes('custom-build'))
      .map(target => target.src_path),
  ].map(path => [posix(relative(ROOT, path)), readFileSync(path, 'utf8')]);
  const core = [
    ...daemonAssetViolations(daemonPackage, daemonSources),
    ...coreDependencyViolations(metadata, daemonSources),
    ...daemonCommandViolations(readFileSync(join(ROOT, 'crates/canaverald/src/local_cli.rs'), 'utf8')),
  ];
  for (const violation of core) console.error(`Core boundary crossing: ${violation}`);
  if (core.length) process.exit(1);
  console.log(`Boundaries hold (${found.length} allowlisted crossings remain).`);
}
