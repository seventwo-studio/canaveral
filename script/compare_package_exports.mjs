#!/usr/bin/env node
/** Compare two built checkouts offline: node script/compare_package_exports.mjs BASE HEAD [--allow-additions] */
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
  return { name: manifest.name, targets: manifest.exports, exports: JSON.parse(result) };
}

const [base, head, mode] = process.argv.slice(2);
assert.ok(base && head, 'Provide paths to the built base and head checkouts.');
assert.ok(mode === undefined || mode === '--allow-additions', 'Unknown comparison mode.');
for (const packagePath of ['.', 'coordination']) {
  const previous = snapshot(resolve(base, packagePath));
  const current = snapshot(resolve(head, packagePath));
  assert.equal(current.name, previous.name);
  const baseline = Object.keys(previous.exports);
  if (!mode) assert.deepEqual(Object.keys(current.exports).sort(), baseline.sort());
  for (const key of baseline) {
    if (mode) assert.deepEqual(current.targets[key], previous.targets[key], `${current.name} ${key}: export targets changed`);
    assert.deepEqual(current.exports[key], previous.exports[key], `${current.name} ${key}: runtime exports changed`);
  }
  console.log(`${current.name}: ${baseline.length} existing subpaths match by export names and typeof, ${Object.keys(current.exports).length - baseline.length} added.`);
}
