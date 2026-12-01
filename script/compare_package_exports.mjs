#!/usr/bin/env node
/** Compare two built checkouts offline: node script/compare_package_exports.mjs BASE HEAD */
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

function snapshot(directory) {
  const manifest = JSON.parse(readFileSync(join(directory, 'package.json'), 'utf8'));
  const exports = Object.entries(manifest.exports).map(([key, targets]) => {
    readFileSync(join(directory, targets.types));
    return [key, manifest.name + key.slice(1)];
  });
  const result = execFileSync(process.execPath, ['--input-type=module', '--eval', `
    const exports = JSON.parse(process.argv[1]);
    const entries = await Promise.all(exports.map(async ([key, specifier]) => {
      const module = await import(specifier);
      return [key, Object.keys(module).map(name => [name, typeof module[name]])];
    }));
    console.log(JSON.stringify(Object.fromEntries(entries)));
  `, JSON.stringify(exports)], { cwd: directory, encoding: 'utf8' });
  return { name: manifest.name, exports: JSON.parse(result) };
}

const [base, head] = process.argv.slice(2);
assert.ok(base && head, 'Provide paths to the built base and head checkouts.');
for (const packagePath of ['.', 'coordination']) {
  const previous = snapshot(resolve(base, packagePath));
  const current = snapshot(resolve(head, packagePath));
  assert.deepEqual(current, previous);
  console.log(`${current.name}: ${Object.keys(current.exports).length} subpaths match by export names and typeof.`);
}
