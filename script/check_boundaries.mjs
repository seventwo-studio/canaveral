#!/usr/bin/env node
// Enforces the component boundaries in docs/component-boundaries.md.
// Host, controller and SDK code may share code only through coordination/src/protocol.
// Existing crossings are listed in script/boundary-allowlist.json; the list may only shrink.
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
const HOST_FILES = new Set(['host.ts', 'canaverald.ts']);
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
export function crossings(sourceRoot = SOURCE) {
  const found = new Set();
  for (const file of sources(sourceRoot)) {
    const from = posix(relative(sourceRoot, file)), fromZone = zoneOf(from);
    if (!fromZone) continue;
    for (const specifier of importsOf(readFileSync(file, 'utf8'))) {
      const to = posix(relative(sourceRoot, resolve(dirname(file), specifier))).replace(/\.js$/, '.ts');
      const toZone = zoneOf(to);
      if (toZone && FORBIDDEN[fromZone].includes(toZone)) found.add(`${from} -> ${to}`);
    }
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

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) {
  const found = crossings();
  if (process.argv.includes('--write')) {
    const { writeFileSync } = await import('node:fs');
    writeFileSync(ALLOWLIST, `${JSON.stringify(found, null, 2)}\n`);
    console.log(`Wrote ${found.length} allowed crossings.`);
    process.exit(0);
  }
  const { added, stale } = check(found, JSON.parse(readFileSync(ALLOWLIST, 'utf8')));
  for (const edge of added) console.error(`New boundary crossing: ${edge}`);
  for (const edge of stale) console.error(`Resolved crossing still allowlisted; remove it: ${edge}`);
  if (added.length || stale.length) {
    console.error('Move shared code into coordination/src/protocol. See docs/component-boundaries.md.');
    process.exit(1);
  }
  console.log(`Boundaries hold (${found.length} allowlisted crossings remain).`);
}
