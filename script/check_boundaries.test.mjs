import { spawnSync } from 'node:child_process';
import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';
import { test } from 'node:test';
import { check, coreDependencyViolations, crossings, daemonAssetViolations, daemonCommandViolations, importsOf, zoneOf } from './check_boundaries.mjs';

test('classifies source paths into boundaries', () => {
  assert.equal(zoneOf('protocol/transfers.ts'), 'protocol');
  assert.equal(zoneOf('control/leases.ts'), 'controller');
  assert.equal(zoneOf('host.ts'), 'host');
  assert.equal(zoneOf('canaverald.ts'), undefined);
  assert.equal(zoneOf('host/runner-sessions.ts'), 'host');
  assert.equal(zoneOf('providers/android.ts'), 'host');
  assert.equal(zoneOf('guest/windows/files.ts'), 'host');
  assert.equal(zoneOf('sdk/visual.ts'), 'sdk');
  assert.equal(zoneOf('sdk/nested/client.ts'), 'sdk');
  assert.equal(zoneOf('visual-sdk.ts'), 'sdk');
  assert.equal(zoneOf('app-artifact-client.ts'), 'sdk');
  assert.equal(zoneOf('browser-runtime.ts'), undefined);
  assert.equal(zoneOf('errors.ts'), undefined);
});

test('finds static, type and dynamic relative imports', () => {
  const text = [
    'import { a } from "./a.ts";',
    "import type { B } from '../b.ts';",
    'export { c } from "./c.ts";',
    'const d = await import("./d.ts");',
    'import "./e.ts";',
    'import { f } from "node:fs";',
  ].join('\n');
  assert.deepEqual(importsOf(text), ['./a.ts', '../b.ts', './c.ts', './d.ts', './e.ts']);
});

test('reports forbidden crossings and ignores allowed directions', () => {
  const root = mkdtempSync(join(tmpdir(), 'boundaries-'));
  const write = (path, text) => { mkdirSync(dirname(join(root, path)), { recursive: true }); writeFileSync(join(root, path), text); };
  try {
    write('protocol/wire.ts', 'export const x = 1;');
    write('control/leases.ts', 'import { x } from "../protocol/wire.ts";\nimport { h } from "../host.ts";');
    write('host.ts', 'import { x } from "./protocol/wire.ts";\nimport { l } from "./control/leases.ts";\nexport const h = 1;');
    write('providers/apple.ts', 'import { e } from "../errors.ts";');
    write('sdk.ts', 'export * from "./sdk/index.ts";');
    write('sdk/index.ts', 'import type { L } from "../control/leases.ts";');
    write('providers/bad.ts', 'import { sdk } from "../sdk.ts";');
    write('protocol/bad.ts', 'import { h } from "../host.ts";');
    write('host.test.ts', 'import { l } from "./control/leases.ts";');
    assert.deepEqual(crossings(root), [
      'control/leases.ts -> host.ts',
      'host.ts -> control/leases.ts',
      'protocol/bad.ts -> host.ts',
      'providers/bad.ts -> sdk.ts',
      'sdk/index.ts -> control/leases.ts',
    ]);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('follows imports through unclassified modules', () => {
  const root = mkdtempSync(join(tmpdir(), 'boundaries-'));
  const write = (path, text) => { mkdirSync(dirname(join(root, path)), { recursive: true }); writeFileSync(join(root, path), text); };
  try {
    write('protocol/wire.ts', 'import { a } from "../shared.ts";');
    write('shared.ts', 'import { b } from "./deeper.ts";');
    write('deeper.ts', 'import { c } from "./control/leases.ts";');
    write('control/leases.ts', 'export const c = 1;');
    write('sdk/index.ts', 'import { a } from "../shared-ok.ts";');
    write('shared-ok.ts', 'import { x } from "./protocol/wire.ts";');
    const chains = new Map();
    assert.deepEqual(crossings(root, chains), ['protocol/wire.ts -> control/leases.ts']);
    assert.deepEqual(chains.get('protocol/wire.ts -> control/leases.ts'), ['shared.ts', 'deeper.ts']);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('flags new crossings and allowlist entries that are no longer needed', () => {
  assert.deepEqual(check(['a -> b', 'c -> d'], ['a -> b', 'e -> f']), { added: ['c -> d'], stale: ['e -> f'] });
});

test('the repository matches its allowlist exactly', () => {
  const allowed = JSON.parse(readFileSync(new URL('./boundary-allowlist.json', import.meta.url), 'utf8'));
  assert.deepEqual(check(crossings(), allowed), { added: [], stale: [] });
});

test('core boundaries reject indirect internal crates and daemon HTTP clients', () => {
  const dependency = (name, kind = null, features = []) => ({ name, kind, features });
  const edge = (pkg, kind = null) => ({ pkg, dep_kinds: [{ kind }] });
  const packageInfo = (name, dependencies = []) => ({ id: name, name, dependencies });
  const node = (id, deps = []) => ({ id, deps });
  const metadata = {
    workspace_members: ['canaverald', 'canaveral-cli', 'canaveral-domain', 'canaveral-container',
      'canaveral-new-internal', 'canaveral-mcp', 'future-program'],
    packages: [
      packageInfo('canaverald', [dependency('hyper', null, ['server']), dependency('reqwest', 'dev')]),
      packageInfo('canaveral-cli'), packageInfo('canaveral-domain'), packageInfo('canaveral-container'),
      packageInfo('reqwest'), packageInfo('canaveral-new-internal'), packageInfo('canaveral-mcp'),
      { ...packageInfo('future-program'), metadata: { canaveral: { component: 'client' } } },
    ],
    resolve: { nodes: [
      node('canaverald', [edge('canaveral-container'), edge('reqwest', 'dev')]),
      node('canaveral-cli', [edge('canaveral-domain')]),
      node('canaveral-container', [edge('reqwest')]),
      node('canaveral-domain'), node('reqwest'), node('canaveral-new-internal'),
      node('canaveral-mcp'), node('future-program'),
    ] },
  };
  // Workspace-unified client features and OCI requests are outside the
  // direct daemon dependency check.
  metadata.resolve.nodes.push({ ...node('hyper'), features: ['client', 'server'] });
  metadata.resolve.nodes[0].deps.push(edge('hyper'));
  assert.deepEqual(coreDependencyViolations(metadata), []);
  metadata.packages[0].dependencies.push(dependency('hyper-util', null, ['client-legacy']));
  const transport = ['crates/canaverald/src/acme/transport.rs', 'use hyper_util::client::legacy::Client;'];
  assert.deepEqual(coreDependencyViolations(metadata, [transport]), []);
  assert.deepEqual(coreDependencyViolations(metadata, [transport, ['api.rs', transport[1]]]),
    ['api.rs uses the ACME HTTP client outside its adapter']);
  metadata.packages[0].dependencies.pop();
  metadata.packages[0].dependencies.push(dependency('reqwest'), dependency('hyper-util', null, ['client-legacy']), dependency('tokio-tungstenite'));
  metadata.resolve.nodes[0].deps.push(edge('canaveral-cli', 'build'), edge('canaveral-mcp'), edge('future-program'));
  metadata.resolve.nodes[3].deps.push(edge('canaveral-new-internal'));
  assert.deepEqual(coreDependencyViolations(metadata), [
    'canaveral-cli depends on canaveral-new-internal',
    'canaverald depends on canaveral-cli',
    'canaverald depends on canaveral-mcp',
    'canaverald depends on future-program',
    'canaverald has an HTTP client dependency on hyper-util',
    'canaverald has an HTTP client dependency on reqwest',
    'canaverald has an HTTP client dependency on tokio-tungstenite',
  ]);
});

test('daemon boundary rejects API subcommands', () => {
  assert.deepEqual(daemonCommandViolations('enum Operation {\n    Join(Join),\n}'), []);
  assert.deepEqual(daemonCommandViolations('enum Operation {\n    Node {\n        command: Node,\n    },\n    Volume(Volume),\n}'), [
    'canaverald declares non-local command Node',
    'canaverald declares non-local command Volume',
  ]);
});

test('daemon boundary rejects static asset serving and embedding', () => {
  const pkg = { features: { installer: [] }, dependencies: [] };
  assert.deepEqual(daemonAssetViolations(pkg, [['src/api.rs', 'router.nest("/api/v1", api)']]), []);
  pkg.features['embedded-dashboard'] = [];
  pkg.dependencies.push({ name: 'tower-http', kind: null, features: ['fs'] });
  for (const name of ['axum-embed', 'memory-serve', 'static_files']) {
    pkg.dependencies.push({ name, kind: null });
  }
  const sources = [
    ['src/api.rs', 'router.fallback_service(ServeDir::new(dir))'],
    ['src/dashboard.rs', 'fn load() {}'],
    ['src/ui.rs', 'const PAGE: &str = include_str!("index.html");'],
    ['src/generated.rs', 'static DATA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/packed"));'],
    ['src/generated_text.rs', 'static DATA: &str = include_str!(concat!(env!("OUT_DIR"), "/packed"));'],
    ['src/archive.rs', 'static DATA: &str = include_str!("assets.zip");'],
    ['build.rs', 'let dir = env::var("CANAVERAL_DASHBOARD_DIST");'],
  ];
  assert.deepEqual(daemonAssetViolations(pkg, sources), [
    'canaverald declares a dashboard feature',
    'canaverald depends on tower-http for static assets',
    'canaverald depends on axum-embed for static assets',
    'canaverald depends on memory-serve for static assets',
    'canaverald depends on static_files for static assets',
    'src/api.rs embeds or serves static assets',
    'src/dashboard.rs embeds or serves static assets',
    'src/ui.rs embeds or serves static assets',
    'src/generated.rs embeds or serves static assets',
    'src/generated_text.rs embeds or serves static assets',
    'src/archive.rs embeds or serves static assets',
    'build.rs embeds or serves static assets',
  ]);
});

test('boundary runner reports when cargo is missing', () => {
  const result = spawnSync(process.execPath, [fileURLToPath(new URL('./check_boundaries.mjs', import.meta.url))], { env: { ...process.env, PATH: '' }, encoding: 'utf8' });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /Cargo is required to check the core boundary. Add cargo to PATH/);
  assert.doesNotMatch(result.stderr, /ENOENT/);
});
