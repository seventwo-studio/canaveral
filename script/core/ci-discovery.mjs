import { execFileSync } from 'node:child_process';
import { lstatSync, readFileSync } from 'node:fs';
import { posix, resolve } from 'node:path';

const rustReaders = [
  /(?:include(?:_str|_bytes)?!\s*\(\s*|#\s*\[\s*path\s*=\s*)"([^"\n]+)"/g,
  /"cargo(?:::|:)rerun-if-changed=([^"{}\n]+)"/g,
  /\.join\(\s*"(\.\.\/[^"\n]+)"\s*\)/g,
];
const literalPath = /(?:^|[\s"'=([{])((?:\.\.?\/)*[\w.-][\w./-]*\/[\w.-][\w./-]*)(?=$|[\s"')\]},:;])/gm;
// Every tracked Rust, JavaScript, TypeScript, shell and Swift source, every
// workflow, Dockerfile and npm manifest is scanned, wherever it lives. The
// planner's own directory is policy and selects the full set by itself; the
// committed dashboard bundle is generated from dashboard/ and checked there.
const sourceFile = /(?:\.(?:rs|mjs|cjs|js|jsx|ts|tsx|mts|cts|sh|swift)$|^\.github\/workflows\/.*\.ya?ml$|(?:^|\/)(?:Dockerfile|package\.json)$)/;
const readsInputs = path => sourceFile.test(path) && !path.startsWith('script/core/') && !path.startsWith('canaveral/web/');

function packageRoot(path) {
  return /^crates\/[^/]+\//.exec(path)?.[0];
}

export function discoverInputs(files) {
  const edges = new Map();
  for (const [source, body] of files) {
    if (!readsInputs(source)) continue;
    const rust = source.endsWith('.rs');
    const references = rust ? rustReaders.flatMap(pattern => [...body.matchAll(pattern)].map(match => match[1]))
      : [...body.matchAll(literalPath)].map(match => match[1]);
    for (const path of references) {
      const relative = posix.normalize(posix.join(posix.dirname(source), path));
      const target = rust ? relative : files.has(posix.normalize(path)) ? posix.normalize(path) : relative;
      if (target === source || !files.has(target)) continue;
      const sameArea = packageRoot(source)
        ? packageRoot(source) === packageRoot(target)
        : !source.startsWith('.github/') && source.split('/')[0] === target.split('/')[0];
      if (sameArea) continue;
      if (!edges.has(target)) edges.set(target, new Set());
      edges.get(target).add(source);
    }
  }
  return edges;
}

export function repositoryInputs(cwd) {
  const tracked = execFileSync('git', ['ls-files', '--cached', '--others', '--exclude-standard', '-z'], { cwd, encoding: 'utf8' }).split('\0').filter(Boolean);
  return discoverInputs(new Map(tracked.map(path => {
    if (!readsInputs(path)) return [path, ''];
    const source = resolve(cwd, path);
    if (!lstatSync(source).isFile()) throw Error('Cannot inspect input reader ' + path);
    return [path, readFileSync(source, 'utf8')];
  })));
}

export function undeclaredInputs(edges, declared) {
  return [...edges].flatMap(([target, sources]) => [...sources]
    .filter(source => !declared.includes(target))
    .map(source => source + ' reads undeclared input ' + target)).sort();
}

export function mergeInputReaders(...graphs) {
  const edges = new Map();
  for (const graph of graphs) for (const [target, sources] of graph) {
    if (!edges.has(target)) edges.set(target, new Set());
    for (const source of sources) edges.get(target).add(source);
  }
  return edges;
}

export function treeInputs(cwd, tree) {
  const git = (args, options = {}) => execFileSync('git', args, { cwd, maxBuffer: 128 * 1024 * 1024, ...options });
  if (!/^[\da-f]{40}$/i.test(tree)) throw Error('Expected an input tree or commit SHA');
  const files = new Map(), blobs = new Map();
  const lines = git(['ls-tree', '-r', '-z', tree], { encoding: 'utf8' }).split('\0').filter(Boolean);
  for (const line of lines) {
    const tab = line.indexOf('\t');
    const path = line.slice(tab + 1);
    files.set(path, '');
    if (!readsInputs(path)) continue;
    const match = /^100(?:644|755) blob ([a-f0-9]{40})$/.exec(line.slice(0, tab));
    if (!match) throw Error('Cannot inspect input reader ' + path);
    if (!blobs.has(match[1])) blobs.set(match[1], []);
    blobs.get(match[1]).push(path);
  }
  if (!blobs.size) return new Map();
  const batch = git(['cat-file', '--batch'], { input: [...blobs.keys()].join('\n') + '\n' });
  let offset = 0;
  for (const [hash, paths] of blobs) {
    const end = batch.indexOf(10, offset);
    const [oid, type, length] = batch.subarray(offset, end).toString().split(' ');
    const size = Number(length);
    if (end < 0 || oid !== hash || type !== 'blob' || !Number.isSafeInteger(size) || size < 0) throw Error('Invalid input blob inventory');
    const content = batch.subarray(end + 1, end + 1 + size).toString();
    for (const path of paths) files.set(path, content);
    offset = end + 2 + size;
  }
  return discoverInputs(files);
}
