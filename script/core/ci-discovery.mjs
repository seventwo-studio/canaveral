import { execFileSync } from 'node:child_process';
import { lstatSync, readFileSync } from 'node:fs';
import { posix, resolve } from 'node:path';

const rustReaders = [
  /(?:include(?:_str|_bytes)?!\s*\(\s*|#\s*\[\s*path\s*=\s*)"([^"\n]+)"/g,
  /"cargo(?:::|:)rerun-if-changed=([^"{}\n]+)"/g,
  /\.join\(\s*"(\.\.\/[^"\n]+)"\s*\)/g,
];
const literalPath = /(?:^|[\s"'=([{])((?:\.\.?\/)*[\w.-][\w./-]*\/[\w.-][\w./-]*)(?=$|[\s"')\]},:;])/gm;
const sourceFile = /(?:\.rs$|^(?:script|fixtures|tools|coordination|dashboard|tests)\/.*\.(?:mjs|cjs|js|ts|sh)$|^\.github\/workflows\/.*\.ya?ml$)/;

function packageRoot(path) {
  return /^crates\/[^/]+\//.exec(path)?.[0];
}

export function discoverInputs(files) {
  const edges = new Map();
  for (const [source, body] of files) {
    if (!sourceFile.test(source) || source.startsWith('script/core/')) continue;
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
    if (!sourceFile.test(path) || path.startsWith('script/core/')) return [path, ''];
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
